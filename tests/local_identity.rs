#![allow(
    clippy::unwrap_used,
    reason = "Focused compiler/runtime regression fixtures"
)]
#[allow(dead_code, reason = "Reuse the focused process harness")]
#[path = "integration/support.rs"]
mod support;

#[test]
fn local_identity_semantic_matrix() {
    let cases = [
        (
            "sequential_shadow",
            r#"fn main(){if true {let x=1; println(x);} if true {let x=2; println(x);}}"#,
            "1\n2\n",
        ),
        (
            "nested_shadow",
            r#"fn main(){let x=1;if true{if true {let x=2;println(x);}}println(x);}"#,
            "2\n1\n",
        ),
        (
            "parameter_shadow",
            r#"fn f(x:i64){println(x);if true {let x=3;println(x);}}fn main(){f(2);}"#,
            "2\n3\n",
        ),
        (
            "sibling_loops",
            r#"fn main(){let i=9;for i in 0..2{println(i);}for i in [3,4]{println(i);}println(i);}"#,
            "0\n1\n3\n4\n9\n",
        ),
        (
            "nested_loops",
            r#"fn main(){for i in 0..2{for i in 3..5{println(i);}println(i);}}"#,
            "3\n4\n0\n3\n4\n1\n",
        ),
        (
            "while_assignment",
            r#"fn main(){let mut x=0;while x<2{let x=x+10;println(x);break;}x=x+1;println(x);}"#,
            "10\n1\n",
        ),
        (
            "immutable_capture",
            r#"fn main(){let x=3;let f=||x;if true {let x=4;println(f());println(x);}}"#,
            "3\n4\n",
        ),
        (
            "mutable_capture",
            r#"fn main(){let mut x=3;let f=||{x=x+1;return x;};println(f());if true {let x=9;println(f());println(x);}}"#,
            "4\n5\n9\n",
        ),
        (
            "nested_capture",
            r#"fn main(){let x=3;let make=||{let y=4;return || x+y;};let f=make();if true {let x=9;println(f());println(x);}}"#,
            "7\n9\n",
        ),
        (
            "sibling_lambda_parameters",
            r#"fn main(){let x=9;let a=|x:i64| x+1;let b=|x:i64| x+2;println(a(3));println(b(3));println(x);}"#,
            "4\n5\n9\n",
        ),
        (
            "defer_expression",
            r#"fn main(){let mut x=1;defer println(x);x=2;println(x);}"#,
            "2\n1\n",
        ),
        (
            "defer_block",
            r#"fn main(){let mut x=1;defer{println(x);}x=2;}"#,
            "2\n",
        ),
        (
            "nested_defer",
            r#"fn main(){let x=1;defer{let x=2;defer{println(x);}println(x);}println(x);}"#,
            "1\n2\n2\n",
        ),
        (
            "late_shadow",
            r#"fn main(){let x=1;defer{println(x);}if true {let x=2;println(x);}}"#,
            "2\n1\n",
        ),
        (
            "spawn_value",
            r#"fn work(x:i64)->i64{yield();return x;}fn main(){let x=3;let t=spawn work(x);if true {let x=4;println(t.join());println(x);}}"#,
            "3\n4\n",
        ),
        (
            "spawn_capture",
            r#"fn main(){let x=3;let t=spawn (||{yield();return x;})();if true {let x=4;println(t.join());println(x);}}"#,
            "3\n4\n",
        ),
        (
            "async_gc_liveness",
            r#"fn work()->String{let x="keep:"+3.to_string();yield();gc_collect();if true{let x="inner";println(x);}return x;}fn main(){let t=spawn work();println(t.join());}"#,
            "inner\nkeep:3\n",
        ),
        (
            "select_binding",
            r#"fn main(){let x=9;let c=Channel<i64>::with_capacity(1);c.send(3);select{let x=c.recv()=>{println(x);}}println(x);}"#,
            "3\n9\n",
        ),
        (
            "match_binding",
            r#"fn main(){let x=9;println(match 3{x=>x+1});println(x);}"#,
            "4\n9\n",
        ),
        (
            "enum_payload_and_wildcard",
            r#"enum Pair{Values(i64,i64)}fn main(){let x=9;let p=Pair::Values(3,4);println(match p{Values(_,x)=>x});println(match p{Values(x,_)=>x});println(x);}"#,
            "4\n3\n9\n",
        ),
        (
            "class_downcast",
            r#"interface A{fn n(self)->i64;}class C implements A{pub fn n(self)->i64{return 3;}}fn main(){let x=9;let a:A=new C();println(match a{C(x)=>x.n(),_=>0});println(x);}"#,
            "3\n9\n",
        ),
        (
            "receiver_lambda_defer",
            r#"class C{pub x:i64;pub fn f(self)->i64{let f=||{defer{println(self.x);}return self.x;};return f();}}fn main(){println(new C(3).f());}"#,
            "3\n3\n",
        ),
        (
            "free_local_callable",
            r#"fn work()->i64{return 1;}fn main(){println(work());let work=||2;defer println(work());println(work());}"#,
            "1\n2\n2\n",
        ),
        (
            "generated_like_names",
            r#"fn main(){let __for0_i=7;let async_return_0=8;for __for0_i in 0..1{println(__for0_i);}println(__for0_i);println(async_return_0);}"#,
            "0\n7\n8\n",
        ),
        (
            "nested_type_orders",
            r#"fn main(){let x:Option<Array<i64>>=Some([3]);let f=||match x{Some(x)=>x[0],None=>0};if true {let x:Array<Option<i64>>=[Some(4)];println(f());println(match x[0]{Some(x)=>x,None=>0});}}"#,
            "3\n4\n",
        ),
    ];
    let mut failures = Vec::new();
    for (perspective, source, expected) in cases {
        let (output, ok, timed_out) = support::compile_and_run_with_env_timeout(
            source,
            &[],
            std::time::Duration::from_secs(30),
        );
        if !ok || timed_out || output != expected {
            failures.push(format!("{perspective}: {output}; expected {expected:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn local_identity_example_gc_stress() {
    let (output, ok) =
        support::compile_and_run_gc_stress(include_str!("../example/local_identity.wi"));
    assert!(ok, "{output}");
    assert_eq!(output, "inner\nouter\nouter\nouter\n");
}

#[test]
fn local_identity_rejects_out_of_scope_and_incompatible_bindings() {
    for source in [
        "fn main(){if true{let x=1;}println(x);}",
        "fn main(){let x=1;let x=2;println(x);}",
        "fn main(){let mut x=1;if true{let mut x=true;x=2;}println(x);}",
        "fn main(){let x$1=1;println(x$1);}",
        "fn work()->i64{return 3;}fn main(){let t=spawn work();let joined=spawn join(t);println(joined.join());}",
    ] {
        let project = support::TestProject::new("local_identity_negative", &[("main.wi", source)]);
        let result = project.check("main.wi");
        assert!(
            !result.status.success(),
            "accepted invalid binding: {source}"
        );
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(diagnostic.contains("error["), "{diagnostic}");
        assert!(!diagnostic.contains("panicked at"), "{diagnostic}");
    }
}

#[test]
fn local_identity_optimized_recursive_and_loop_values() {
    let source = r#"
fn sum(n: i64, total: i64) -> i64 { if n == 0 { return total; } return sum(n - 1, total + n); }
fn fib(n: i64) -> i64 { if n < 2 { return n; } return fib(n - 1) + fib(n - 2); }
fn main() { println(sum(100, 0)); println(fib(10)); let mut total = 0; let mut i = 0; while i < 5 { total = total + i; i = i + 1; } println(total); }
"#;
    let (output, ok) = support::compile_and_run_release_unchecked(source);
    assert!(ok, "{output}");
    assert_eq!(output, "5050\n55\n10\n");
}

#[test]
fn local_identity_nested_cleanup_borrows_use_region_storage() {
    for parent_borrow in [false, true] {
        for conditional in [false, true] {
            for nested in [false, true] {
                let parent = if parent_borrow {
                    "bump(&mut unrelated);"
                } else {
                    ""
                };
                let borrow = if nested {
                    "defer { defer { bump(&mut value); println(value); } }"
                } else {
                    "defer { bump(&mut value); println(value); }"
                };
                let source = format!(
                    "fn bump(x: &mut i64) {{ x = x + 1; }}
                     fn run(flag: bool) {{
                         let mut unrelated = 90; {parent}
                         defer {{
                             let mut value = 10;
                             if flag {{ {borrow} }} else {{ println(value); }}
                             println(value);
                         }}
                         println(unrelated);
                     }}
                     fn main() {{ run({conditional}); }}"
                );
                let (output, ok) = support::compile_and_run(&source);
                assert!(
                    ok,
                    "parent_borrow={parent_borrow} conditional={conditional} nested={nested}: {output}"
                );
                let expected = format!(
                    "{}\n{}\n{}\n",
                    if parent_borrow { 91 } else { 90 },
                    if conditional { 11 } else { 10 },
                    if conditional { 11 } else { 10 }
                );
                assert_eq!(output, expected);
            }
        }
    }
}
