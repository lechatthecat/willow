use super::support::*;

macro_rules! value_case {
    ($name:ident, $source:expr) => {
        #[test]
        fn $name() {
            let (out, ok) = compile_and_run($source);
            assert!(ok, "{out}");
            assert_eq!(out, "ok\n");
        }
    };
}

value_case!(
    future_value_01_direct,
    "fn main() { sleep(1); println(\"ok\"); }"
);
value_case!(
    future_value_02_stored,
    "fn main() { let f = spawn sleep(1); f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_03_alias,
    "fn main() { let f = spawn sleep(1); let g = f; g.join(); f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_04_repeated,
    "fn main() { let f = spawn sleep(1); for i in 0..20 { f.join(); } println(\"ok\"); }"
);
value_case!(
    future_value_05_unused,
    "fn main() { for i in 0..1000 { let f = spawn sleep(60000); } println(\"ok\"); }"
);
value_case!(
    future_value_06_discarded,
    "fn main() { for i in 0..1000 { spawn sleep(60000); spawn yield(); } println(\"ok\"); }"
);
value_case!(
    future_value_07_return,
    "fn make() -> Task<void> { return spawn sleep(1); } fn main() { let f = make(); f.join(); f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_08_argument,
    "fn copy(f: Task<void>) -> Task<void> { return f; } fn main() { let f = spawn sleep(1); copy(f); copy(f); println(\"ok\"); }"
);
value_case!(
    future_value_09_reassign,
    "fn main() { let mut f = spawn sleep(60000); f = spawn sleep(0); f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_10_yield,
    "fn main() { let f = spawn yield(); let g = f; f.join(); g.join(); println(\"ok\"); }"
);
value_case!(
    future_value_11_negative,
    "fn main() { let f = spawn sleep(-10); f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_12_early_return,
    "fn work() { let f = spawn sleep(60000); return; } fn main() { work(); println(\"ok\"); }"
);
value_case!(
    future_value_13_break_continue,
    "fn main() { for i in 0..10 { let f = spawn sleep(60000); if i == 5 { break; } continue; } println(\"ok\"); }"
);
value_case!(
    future_value_14_branch,
    "fn make(b: bool) -> Task<void> { if b { return spawn sleep(0); } return spawn yield(); } fn main() { make(true); make(false); println(\"ok\"); }"
);
value_case!(
    future_value_15_option,
    "fn main() { let f: Option<Task<void>> = Some(spawn yield()); match f { Some(v) => { v.join(); println(\"ok\"); }, None => println(\"bad\"), } }"
);
value_case!(
    future_value_16_array,
    "fn main() { let fs = [spawn sleep(0), spawn yield(), spawn sleep(1)]; for f in fs { f.join(); f.join(); } println(\"ok\"); }"
);
value_case!(
    future_value_17_field,
    "class Holder { pub f: Task<void>; } fn main() { let h = new Holder(spawn sleep(1)); h.f.join(); h.f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_18_async_stored,
    "fn work() { let f = spawn sleep(1); yield(); f.join(); f.join(); } fn main() { work(); println(\"ok\"); }"
);
value_case!(
    future_value_19_recovery,
    "fn main() { let f = spawn sleep(1); if true { let unused = spawn sleep(60000); defer match recover() { Some(_) => {}, None => {} } panic(\"recover\"); } f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_20_closure,
    "fn make() -> Task<void> { let f = spawn sleep(1); let get = || { return f; }; return get(); } fn main() { let f = make(); f.join(); f.join(); println(\"ok\"); }"
);
value_case!(
    future_value_21_cancel,
    "fn blocked() { let gate = Channel<i64>::new(); gate.recv(); } fn work(ready: &mut Channel<i64>) { let f = spawn blocked(); ready.send(1); f.join(); println(\"bad\"); } fn main() { let ready = Channel<i64>::new(); let task = spawn (|| { let mut local_channel0 = ready; work(&mut local_channel0) })(); ready.recv(); task.cancel(); let _ = task.join_result(); if task.is_cancelled() { println(\"ok\"); } }"
);

#[test]
fn future_value_gc_stress() {
    let (out, ok) = compile_and_run_gc_stress(
        "fn main() { let f = spawn sleep(1); let fs = [f, f]; println(\"o\" + \"k\"); for v in fs { v.join(); } f.join(); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "ok\n");
}

#[test]
fn future_value_codegen_counts() {
    for n in [1, 16, 64] {
        let mut source = String::from("fn main() {\n");
        for i in 0..n {
            source.push_str(&format!(
                "let f{i} = spawn sleep(0); let alias{i} = f{i}; alias{i}.join(); f{i}.join();\n"
            ));
        }
        source.push('}');
        let relocations = compile_and_collect_relocations_by_function(&source, &[], false);
        let calls: Vec<_> = relocations
            .iter()
            .filter(|(owner, _)| owner == "willow_user_main$poll")
            .map(|(_, name)| name)
            .collect();
        assert!(
            !calls.iter().any(|s| s.starts_with("willow_future_")
                || s.as_str() == "willow_runtime_sleep"
                || s.as_str() == "willow_runtime_yield"),
            "{calls:?}"
        );
        let creates = calls
            .iter()
            .filter(|s| s.starts_with("$spawn_builtin.") && s.ends_with("$spawn"))
            .count();
        let awaits = calls
            .iter()
            .filter(|s| s.as_str() == "willow_frame_await")
            .count();
        assert_eq!(creates, n, "{calls:?}");
        assert_eq!(awaits, 2 * n, "{calls:?}");
        let wrappers = relocations
            .iter()
            .filter(|(owner, target)| {
                owner.starts_with("$spawn_builtin.")
                    && owner.ends_with("$spawn")
                    && target == "willow_frame_spawn"
            })
            .count();
        assert_eq!(
            wrappers, n,
            "one explicit spawn entry per generated builtin callable"
        );
        println!(
            "task-values n={n} constructors={creates} joins={awaits} spawn_entries={wrappers} legacy_calls=0"
        );
    }
}

#[test]
fn future_value_all_producers_avoid_legacy_handles() {
    let calls = compile_and_collect_relocation_targets(
        "fn make() -> Task<void> { return spawn sleep(1); } fn ready() -> Task<void> { return spawn yield(); } fn main() { let f = make(); let g = ready(); f.join(); g.join(); sleep(0); yield(); }",
        &[],
    );
    for expected in [
        "willow_frame_spawn",
        "willow_sched_yield",
        "willow_frame_await",
    ] {
        assert!(
            calls.iter().any(|name| name == expected),
            "missing {expected}: {calls:?}"
        );
    }
    assert!(
        !calls.iter().any(|name| name.starts_with("willow_future_")
            || name == "willow_runtime_sleep"
            || name == "willow_runtime_yield"),
        "{calls:?}"
    );
}

// User functions named `sleep`/`yield` use ordinary call semantics. Explicit
// spawn creates a Task; neither spelling selects the scheduler builtin.
#[test]
fn future_value_user_scheduler_names_await_their_task() {
    // Covers call shapes, arities, return types, await positions, a method
    // named `sleep`, and builtin `sleep`/`yield` beside user functions.
    const USER_SLEEP: &str = "fn sleep(n: i64) { println(\"user sleep\"); }\n";
    let cases: [(&str, String, &str); 25] = [
        ("direct", format!("{USER_SLEEP}fn main() {{ sleep(1); println(\"ok\"); }}\n"), "user sleep\nok\n"),
        ("stored", format!("{USER_SLEEP}fn main() {{ let t = spawn sleep(1); t.join(); println(\"ok\"); }}\n"), "user sleep\nok\n"),
        ("annotated", format!("{USER_SLEEP}fn main() {{ let t: Task<()> = spawn sleep(1); t.join(); println(\"ok\"); }}\n"), "user sleep\nok\n"),
        ("yield", "fn yield() { println(\"user yield\"); }\nfn main() { yield(); println(\"ok\"); }\n".to_string(), "user yield\nok\n"),
        ("value", "fn sleep(n: i64) -> i64 { return n * 2; }\nfn main() { println(sleep(21)); }\n".to_string(), "42\n"),
        ("zero_args", "fn sleep() { println(\"user sleep\"); }\nfn main() { sleep(); println(\"ok\"); }\n".to_string(), "user sleep\nok\n"),
        ("two_args", "fn sleep(a: i64, b: i64) -> i64 { return a + b; }\nfn main() { println(sleep(1, 2)); }\n".to_string(), "3\n"),
        ("yield_arg", "fn yield(n: i64) -> i64 { return n + 1; }\nfn main() { println(yield(4)); }\n".to_string(), "5\n"),
        ("yield_value", "fn yield() -> String { return \"y\"; }\nfn main() { println(yield()); }\n".to_string(), "y\n"),
        ("join_handle", "fn sleep(n: i64) -> i64 { return n; }\nfn main() { let h: JoinHandle<i64> = spawn sleep(7); println(h.join()); }\n".to_string(), "7\n"),
        ("array_element", "import std::collections::Array;\nfn sleep(n: i64) -> i64 { return n; }\nfn main() { let ts: Array<Task<i64>> = [spawn sleep(1), spawn sleep(2)]; println(ts[1].join() + ts[0].join()); }\n".to_string(), "3\n"),
        ("string_param", "fn sleep(s: String) -> String { return s + \"!\"; }\nfn main() { println(sleep(\"hi\")); }\n".to_string(), "hi!\n"),
        ("result", "fn sleep(n: i64) -> i64 { return n; }\nfn main() { match (spawn sleep(9)).join_result() { Ok(v) => println(v), Err(_) => println(\"cancelled\") } }\n".to_string(), "9\n"),
        ("condition", "fn sleep(n: i64) -> bool { return n > 0; }\nfn main() { if (sleep(1)) { println(\"yes\"); } else { println(\"no\"); } }\n".to_string(), "yes\n"),
        ("while", "fn sleep(n: i64) -> i64 { return n; }\nfn main() { let mut x = 0; while (x < 3) { x = x + sleep(1); } println(x); }\n".to_string(), "3\n"),
        ("for", "fn sleep(n: i64) -> i64 { return n; }\nfn main() { let mut x = 0; for i in 0..4 { x = x + sleep(i); } println(x); }\n".to_string(), "6\n"),
        ("match_arm", "fn sleep(n: i64) -> i64 { return n; }\nfn main() { match 1 { 1 => { println(sleep(5)); }, _ => { println(0); } } }\n".to_string(), "5\n"),
        ("binary", "fn sleep(n: i64) -> i64 { return n; }\nfn main() { println(sleep(2) + sleep(3)); }\n".to_string(), "5\n"),
        ("transitive", format!("{USER_SLEEP}fn outer() {{ sleep(1); println(\"outer\"); }}\nfn main() {{ outer(); }}\n"), "user sleep\nouter\n"),
        ("sync_caller", "fn sleep(n: i64) -> i64 { return n; }\nfn run() -> i64 { return sleep(8); }\nfn main() { let _t = spawn run(); }\n".to_string(), ""),
        ("method", "class Svc { pub fn sleep(self, n: i64) -> i64 { return n + 10; } }\nfn main() { let s = new Svc(); println(s.sleep(1)); }\n".to_string(), "11\n"),
        ("builtin_beside_user", "fn nap() { println(\"nap\"); }\nfn main() { sleep(1); nap(); yield(); println(\"ok\"); }\n".to_string(), "nap\nok\n"),
        ("builtin_stored", "fn main() { let t = spawn sleep(1); t.join(); yield(); println(\"ok\"); }\n".to_string(), "ok\n"),
        ("both_user", format!("{USER_SLEEP}fn yield() {{ println(\"user yield\"); }}\nfn main() {{ sleep(1); yield(); sleep(2); println(\"ok\"); }}\n"), "user sleep\nuser yield\nuser sleep\nok\n"),
        ("repeat", format!("{USER_SLEEP}fn main() {{ for i in 0..3 {{ sleep(i); }} println(\"ok\"); }}\n"), "user sleep\nuser sleep\nuser sleep\nok\n"),
    ];
    for (name, source, expected) in &cases {
        let (out, ok) = compile_and_run(source);
        assert!(
            ok,
            "{name}
{source}
{out}"
        );
        assert_eq!(
            &out, expected,
            "{name}
{source}"
        );
    }
}
