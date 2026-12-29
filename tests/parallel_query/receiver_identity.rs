use super::Fixture;

#[test]
fn mutable_receivers_preserve_object_identity_across_scope_edges() {
    let prefix = "class Pair{pub left:i64;pub right:i64;pub fn touch(&mut self)->bool{self.left=3;return true;}} fn store(x:&mut i64){x=7;}";
    for alias in [false, true] {
        let setup = if alias {
            "let mut original=new Pair(1,2);let mut pair=original;"
        } else {
            "let mut pair=new Pair(1,2);"
        };
        for body in [
            "pair.touch();store(&mut pair.left);store(&mut pair.right);",
            "if pair.touch(){store(&mut pair.left);store(&mut pair.right);}",
            "pair.touch();if flag{store(&mut pair.left);store(&mut pair.right);}",
            "if flag{pair.touch();store(&mut pair.left);store(&mut pair.right);}",
            "if flag{if pair.touch(){store(&mut pair.left);store(&mut pair.right);}}",
            "pair.touch();for value in values{store(&mut pair.left);store(&mut pair.right);}",
            "for value in values{pair.touch();store(&mut pair.left);store(&mut pair.right);}",
            "while flag{pair.touch();store(&mut pair.left);store(&mut pair.right);}",
            "pair.touch();while flag{store(&mut pair.left);store(&mut pair.right);}",
            "pair.touch();pair.touch();if flag{store(&mut pair.left);store(&mut pair.right);}",
        ] {
            let source = format!(
                "{prefix}fn subject(flag:bool,values:FrozenArray<i64>){{{setup}{body}}}fn main(){{}}"
            );
            let query = Fixture::new(&source).query("subject", &["--extended"]);
            let candidates = query["result"]["extended"]["opportunities"]
                .as_array()
                .unwrap();
            let stores: Vec<_> = candidates
                .iter()
                .filter(|candidate| {
                    candidate["spans"].as_array().is_some_and(|spans| {
                        spans.len() == 2
                            && spans.iter().all(|span| {
                                let start = span["start"].as_u64().unwrap() as usize;
                                source[start..].starts_with("store(")
                            })
                    })
                })
                .collect();
            assert_eq!(stores.len(), 1, "alias={alias}, {body}: {query}");
            assert_eq!(stores[0]["independence"], "proven", "{query}");
            assert_eq!(
                stores[0]["rewrite_safety"],
                if body.contains("for ") || body.contains("while ") {
                    "blocked"
                } else {
                    "proven"
                },
                "alias={alias}, {body}: {query}"
            );
        }
    }
}

#[test]
fn mutable_receivers_keep_alias_conflicts_and_argument_rebinding() {
    let prefix = "class Pair{pub left:i64;pub right:i64;pub fn touch_after(&mut self,x:bool)->bool{self.left=3;return x;}}fn store(x:&mut i64){x=7;}fn replace(x:&mut Pair,y:Pair)->bool{x=y;return true;}";
    for (body, proven) in [
        (
            "let mut pair=new Pair(1,2);let alias=pair;if pair.touch_after(true){store(&mut pair.left);store(&mut alias.right);}",
            true,
        ),
        (
            "let mut pair=new Pair(1,2);let alias=pair;if pair.touch_after(true){store(&mut pair.left);store(&mut alias.left);}",
            false,
        ),
        (
            "let mut pair=new Pair(1,2);let other=new Pair(3,4);if pair.touch_after(replace(&mut pair,other)){store(&mut pair.left);store(&mut other.left);}",
            false,
        ),
        (
            "let mut pair=new Pair(1,2);let other=new Pair(3,4);if pair.touch_after(true){store(&mut pair.left);store(&mut other.left);}",
            true,
        ),
    ] {
        let source = format!("{prefix}fn subject(){{{body}}}fn main(){{}}");
        let query = Fixture::new(&source).query("subject", &["--extended"]);
        let candidates = query["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert_eq!(candidates.len(), 1, "{body}: {query}");
        assert_eq!(
            candidates[0]["rewrite_safety"] == "proven",
            proven,
            "{body}: {query}"
        );
    }
}

#[test]
fn loop_loan_origins_match_generated_task_checks() {
    let prefix = "import std::collections::Array;class Pair{pub left:i64;pub right:i64;}fn store(x:&mut i64){x=7;}";
    for indexed in [false, true] {
        for alias in [false, true] {
            for repeated in ["for value in values", "while flag"] {
                for inside in [false, true] {
                    let allocation = if indexed {
                        "let original:Array<i64>=[1,2];"
                    } else {
                        "let original=new Pair(1,2);"
                    };
                    let setup = format!(
                        "{allocation}{}",
                        if alias { "let owner=original;" } else { "" }
                    );
                    let owner = if alias { "owner" } else { "original" };
                    let (left, right) = if indexed {
                        (format!("{owner}[0]"), format!("{owner}[1]"))
                    } else {
                        (format!("{owner}.left"), format!("{owner}.right"))
                    };
                    let calls = format!("store(&mut {left});store(&mut {right});");
                    let body = format!(
                        "{}{repeated}{{{}{calls}}}",
                        if inside { "" } else { &setup },
                        if inside { &setup } else { "" }
                    );
                    let source = format!(
                        "{prefix}fn subject(flag:bool,values:FrozenArray<i64>){{{body}}}fn main(){{}}"
                    );
                    let fixture = Fixture::new(&source);
                    let query = fixture.query("subject", &["--extended"]);
                    let opportunities = query["result"]["extended"]["opportunities"]
                        .as_array()
                        .unwrap();
                    let stores: Vec<_> = opportunities
                        .iter()
                        .filter(|candidate| {
                            candidate["spans"].as_array().is_some_and(|spans| {
                                spans.len() == 2
                                    && spans.iter().all(|span| {
                                        source[span["start"].as_u64().unwrap() as usize..]
                                            .starts_with("store(")
                                    })
                            })
                        })
                        .collect();
                    assert_eq!(stores.len(), 1, "{source}: {query}");
                    assert_eq!(stores[0]["independence"], "proven", "{source}: {query}");
                    assert_eq!(
                        stores[0]["rewrite_safety"],
                        if inside { "proven" } else { "blocked" },
                        "{source}: {query}"
                    );
                    let tasks = format!(
                        "let first=spawn store(&mut {left});let second=spawn store(&mut {right});first.join();second.join();"
                    );
                    let rewritten = Fixture::new(&source.replace(&calls, &tasks));
                    let checked = rewritten.run(&["check", "main.wi"]);
                    assert_eq!(
                        checked.status.success(),
                        inside,
                        "{source}: {}",
                        String::from_utf8_lossy(&checked.stderr)
                    );
                    if !inside {
                        assert!(
                            String::from_utf8_lossy(&checked.stderr)
                                .contains("outside this loop iteration")
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn nested_loop_origins_and_ordinary_callee_loops_stay_distinct() {
    let prefix = "class Pair{pub left:i64;pub right:i64;}fn store(x:&mut i64){x=7;}";
    for (body, eligible) in [
        (
            "for value in values{let pair=new Pair(1,2);for other in values{store(&mut pair.left);store(&mut pair.right);}}",
            false,
        ),
        (
            "for value in values{for other in values{let pair=new Pair(1,2);store(&mut pair.left);store(&mut pair.right);}}",
            true,
        ),
        (
            "let mut left=1;let mut right=2;for value in values{store(&mut left);store(&mut right);}",
            true,
        ),
        (
            "for value in values{let pair=new Pair(1,2);let alias=pair;store(&mut pair.left);store(&mut alias.left);}",
            false,
        ),
    ] {
        let source = format!("{prefix}fn subject(values:FrozenArray<i64>){{{body}}}fn main(){{}}");
        let query = Fixture::new(&source).query("subject", &["--extended"]);
        assert_eq!(
            query["result"]["extended"]["opportunities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["rewrite_safety"] == "proven"),
            eligible,
            "{source}: {query}"
        );
    }
    let source = format!(
        "{prefix}fn read(x:&i64)->i64{{return x;}}fn mutate(pair:Pair,values:FrozenArray<i64>){{for value in values{{read(&pair.left);}}}}fn subject(values:FrozenArray<i64>){{let a=new Pair(1,2);let b=new Pair(3,4);mutate(a,values);mutate(b,values);}}fn main(){{}}"
    );
    let query = Fixture::new(&source).query("subject", &["--extended"]);
    assert!(
        query["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["rewrite_safety"] == "proven"),
        "{query}"
    );
}
