use super::*;
use crate::ai::direct::{DirectCommand, DirectQueryData, DirectSession, SelectorFilter};
use std::{fs, path::PathBuf};
struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-parallel-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("main.wi"), source).unwrap();
        Self(path)
    }
    fn session(&self) -> DirectSession {
        let path = self.0.join("main.wi");
        let (snapshot, inputs) = crate::CompilerSession::new(
            path.to_str().unwrap(),
            "",
            &crate::CompilerOptions::debug(),
            None,
        )
        .parallel_with_emitter(&mut crate::diagnostics::HumanEmitter)
        .unwrap();
        let mut session = DirectSession::new(snapshot).unwrap();
        session.parallel = Some(inputs);
        session
    }
    fn report(&self, selector: &str) -> Report {
        let mut session = self.session();
        let result = session
            .query_typed(
                DirectCommand::Parallel,
                selector,
                &SelectorFilter::default(),
                true,
            )
            .unwrap();
        let DirectQueryData::Parallel(report) = result.data else {
            panic!("{result:?}")
        };
        *report
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn report(body: &str) -> Report {
    Fixture::new(&format!(
        "fn id(x: i64) -> i64 {{ return x; }} fn test() {{ {body} }} fn main() {{}} "
    ))
    .report("test")
}
fn groups(r: &Report) -> Vec<&Group> {
    r.segments
        .iter()
        .flat_map(|s| match s {
            Segment::Region { groups, .. } => groups.as_slice(),
            _ => &[],
        })
        .collect()
}
fn codes(r: &Report) -> Vec<&str> {
    r.segments
        .iter()
        .flat_map(|s| match s {
            Segment::Region { operations, .. } => {
                operations.iter().flat_map(|o| o.reasons.iter()).collect()
            }
            Segment::Barrier { reasons, .. } => reasons.iter().collect::<Vec<_>>(),
        })
        .map(|r| r.code)
        .collect()
}
#[test]
fn parallel_query_finite_scalar_calls_have_exact_safe_group() {
    let r = report("let a = id(1); let b = id(2); let c = id(a); println(b); println(c);");
    let g = groups(&r);
    assert_eq!(g.len(), 1, "{r:#?}");
    assert_eq!(g[0].operations, ["o0", "o1"]);
    assert_eq!(g[0].independence, Proof::Proven);
    assert_eq!(g[0].rewrite_safety, Proof::Proven);
    assert_eq!(g[0].benefit, "unknown");
    let Segment::Region { dependencies, .. } = &r.segments[0] else {
        panic!()
    };
    assert!(
        dependencies
            .iter()
            .any(|e| e.from == "o0" && e.to == "o2" && e.reason.code == "data.raw")
    );
    assert!(
        dependencies
            .iter()
            .all(|e| e.from_location.start < e.to_location.start)
    );
}
#[test]
fn parallel_query_scalar_levels_and_mixed_call_subgroups() {
    let r = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(a:i64,b:i64){let x=id(a);let y=id(b);let z=a&b;let p=x|z;let q=y^z;} fn main(){}",
    )
    .report("test");
    let g = groups(&r);
    assert_eq!(g.len(), 3, "{r:#?}");
    assert_eq!(g[0].operations, ["o0", "o1"]);
    assert_eq!(g[0].rewrite_safety, Proof::Proven);
    assert_eq!(g[0].transformation, "spawn_join");
    for (group, operations) in [(g[1], vec!["o0", "o1", "o2"]), (g[2], vec!["o3", "o4"])] {
        assert_eq!(group.operations, operations);
        assert_eq!(group.independence, Proof::Proven);
        assert_eq!(group.rewrite_safety, Proof::Unknown);
        assert_eq!(group.transformation, "none");
        assert_eq!(group.recommendation, "sequential");
        assert!(
            group
                .reasons
                .iter()
                .any(|r| r.code == "rewrite.unsupported")
        );
    }
    assert_eq!(g[2].requires, ["o0", "o1", "o2"]);

    // Independent assignments remain visible without suggesting task captures
    // of mutable locals. Same-local read/write dependencies still order them.
    let r = report("let mut x=1;let mut y=2;x=3;y=4;let a=x;let b=y;x=a;");
    let g = groups(&r);
    assert_eq!(g.len(), 3, "{r:#?}");
    for (group, expected) in g.iter().zip([["o0", "o1"], ["o2", "o3"], ["o4", "o5"]]) {
        assert_eq!(group.operations, expected);
        assert_eq!(group.independence, Proof::Proven);
        assert_eq!(group.rewrite_safety, Proof::Unknown);
    }
}

#[test]
fn parallel_query_unordered_relation_includes_cross_level_pairs() {
    let r = report("let a=id(1);let b=id(2);let c=id(a);let d=id(c);let e=id(b);");
    let Segment::Region {
        unordered_pairs,
        dependencies,
        ..
    } = &r.segments[0]
    else {
        panic!("{r:#?}")
    };
    assert_eq!(*unordered_pairs, Proof::Proven);
    let edges: Vec<_> = dependencies
        .iter()
        .map(|d| (d.from.as_str(), d.to.as_str()))
        .collect();
    assert_eq!(edges, [("o0", "o2"), ("o2", "o3"), ("o1", "o4")]);
    // o0/o4 and o1/o3 are independent across levels. o0/o3 are
    // transitively ordered even though there is no direct edge between them.
    assert!(
        !groups(&r)
            .iter()
            .any(|g| g.operations.contains(&"o0".into()) && g.operations.contains(&"o4".into()))
    );
    assert!(r.human(false, false).iter().any(|line| {
        line.contains("unordered_pairs (no dependency path in either direction): proven")
    }));

    let r = report(
        &(0..OP_LIMIT + 1)
            .map(|i| format!("let a{i}=id({i});"))
            .collect::<String>(),
    );
    assert!(r.budget.exhausted);
    assert!(r.segments.iter().all(|s| !matches!(
        s,
        Segment::Region {
            unordered_pairs: Proof::Proven,
            ..
        }
    )));
}

#[test]
fn parallel_query_mixed_levels_have_linear_output_size() {
    for size in [16, 64, 256] {
        let body: String = (0..size)
            .map(|i| format!("let a{i}=id({i});let b{i}={i}&255;"))
            .collect();
        let r = report(&body);
        let g = groups(&r);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].operations.len(), size);
        assert_eq!(g[1].operations.len(), 2 * size);
        assert_eq!(g[1].independence, Proof::Proven);
        assert_eq!(g[1].rewrite_safety, Proof::Unknown);
        assert_eq!(r.budget.work.access_visits, 2 * size);
        assert_eq!(r.budget.work.dependency_edges, 0);
        println!(
            "parallel mixed_operations={} accesses={} group_members={}",
            2 * size,
            r.budget.work.access_visits,
            g.iter().map(|g| g.operations.len()).sum::<usize>()
        );
    }
}

#[test]
fn parallel_query_scalar_war_waw_and_shadowed_bindings() {
    let r = report("let mut x = 1; let a = id(x); x = 2; x = 3; let y = 4; let b = id(y);");
    let Segment::Region {
        dependencies,
        operations,
        ..
    } = &r.segments[0]
    else {
        panic!("{r:#?}")
    };
    assert!(
        dependencies.iter().any(|e| e.reason.code == "data.war"),
        "{r:#?}"
    );
    assert!(dependencies.iter().any(|e| e.reason.code == "data.waw"));
    assert_ne!(operations[0].binding, operations[4].binding);
    assert!(
        dependencies
            .iter()
            .all(|e| !(e.from == "o3" && e.to == "o5"))
    );
}
#[test]
fn parallel_query_empty_and_singleton_have_no_groups() {
    for body in ["", "let a = id(1);", "let a = id(1); let b = id(a);"] {
        assert!(groups(&report(body)).is_empty());
    }
}
#[test]
fn parallel_query_panicking_operands_and_callees_are_not_safe() {
    for body in [
        "let zero = 0; let a = id(1 / zero); let b = id(2);",
        "let a = id(1 + 2); let b = id(2);",
    ] {
        let r = report(body);
        assert!(codes(&r).contains(&"effect.panic"));
        assert!(groups(&r).iter().all(|g| g.rewrite_safety != Proof::Proven));
    }
    let r = Fixture::new(
        "fn bad(x:i64)->i64{return x+1;} fn test(){let a=bad(1);let b=bad(2);} fn main(){}",
    )
    .report("test");
    assert!(
        groups(&r)
            .iter()
            .all(|g| g.rewrite_safety == Proof::Blocked)
    );
    assert!(r.segments.iter().any(|s| matches!(s, Segment::Region { operations, .. } if operations.iter().any(|o| o.reasons.iter().any(|r| r.origin.is_some())))));
}
#[test]
fn parallel_query_control_cleanup_and_tasks_cut_regions() {
    for (body, code) in [
        ("if true { let a = id(3); }", "control.branch"),
        ("while false { let a = id(3); }", "control.loop"),
        ("defer { println(1); }", "cleanup.defer"),
        ("let task = spawn id(3); let x = task.join();", "task.spawn"),
        ("println(1);", "effect.io"),
        ("return;", "control.exit"),
    ] {
        let r = report(&format!("let a = id(1); {body} let b = id(2);"));
        assert!(codes(&r).contains(&code), "{code}: {r:#?}");
        assert!(groups(&r).is_empty(), "{code}: {r:#?}");
    }
}
#[test]
fn parallel_query_unknown_memory_is_never_empty_complete() {
    let r = Fixture::new("class Cell {pub x:i64;} fn read(c:Cell)->i64{return c.x;} fn test(c:Cell,d:Cell){let a=read(c);let b=read(d);} fn main(){}").report("test");
    assert!(!r.coverage.complete, "{r:#?}");
    assert!(groups(&r).is_empty());
    assert!(r.segments.iter().any(|s| matches!(s, Segment::Barrier { operation, .. } if !operation.footprint.complete && operation.footprint.retention == Proof::Unknown)));
}
#[test]
fn parallel_query_recursion_is_bounded_unknown() {
    let r = Fixture::new("fn recur(x:i64)->i64{return recur(x);} fn test(){let a=recur(1);let b=recur(2);} fn main(){}").report("test");
    assert!(
        groups(&r)
            .iter()
            .all(|g| g.independence == Proof::Proven && g.rewrite_safety == Proof::Unknown)
    );
    assert!(codes(&r).contains(&"progress.unknown"));
}
#[test]
fn parallel_query_warm_cold_and_changed_revision() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){let a=id(1);let b=id(2);} @effects(no_suspend) fn caller(){test();} fn main(){}",
    );
    let mut session = f.session();
    let query = |s: &mut DirectSession| {
        serde_json::to_value(
            s.query_typed(
                DirectCommand::Parallel,
                "test",
                &SelectorFilter::default(),
                true,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let cold = query(&mut session);
    assert_eq!(cold, query(&mut session));
    assert_eq!(cold, query(&mut f.session()));
    fs::write(
        f.0.join("main.wi"),
        "fn id(x:i64)->i64{println(x);return x;} fn test(){let a=id(1);let b=id(2);} @effects(no_suspend) fn caller(){test();} fn main(){}",
    )
    .unwrap();
    let mut changed = f.session();
    assert_ne!(session.session.revision(), changed.session.revision());
    assert_ne!(cold, query(&mut changed));
    assert!(
        session
            .parallel
            .as_mut()
            .unwrap()
            .report(changed.snapshot(), "anything", true)
            .is_none()
    );
}
#[test]
fn parallel_query_indexed_dependency_work_scales_with_accesses() {
    for n in [16, 64, 256] {
        let mut body = String::from("let mut x=0;");
        for i in 0..n {
            body.push_str(&format!("let a{i}=id(x);x={i};"));
        }
        let r = report(&body);
        assert_eq!(r.budget.work.access_visits, 1 + n * 3);
        assert!(r.budget.work.dependency_edges <= n * 3);
        println!(
            "parallel operations={} accesses={} edges={}",
            1 + n * 2,
            r.budget.work.access_visits,
            r.budget.work.dependency_edges
        );
    }
}
#[test]
fn parallel_query_display_cap_does_not_change_proofs_or_budget() {
    let body = (0..60)
        .map(|i| format!("let x{i}=id({i});"))
        .collect::<String>();
    let mut r = report(&body);
    let complete = r.coverage.complete;
    assert_eq!(groups(&r).len(), 1);
    r.present(false);
    assert!(r.coverage.truncated);
    assert!(!r.budget.exhausted);
    assert_eq!(r.coverage.complete, complete);
    assert_eq!(r.coverage.total, 60);
}

#[test]
fn parallel_query_budget_is_distinct_from_display_truncation() {
    let body = (0..OP_LIMIT + 2)
        .map(|i| format!("let x{i}=id({i});"))
        .collect::<String>();
    let r = report(&body);
    assert!(r.budget.exhausted);
    assert_eq!(r.budget.total_statements, OP_LIMIT + 2);
    assert_eq!(r.budget.analyzed_statements, OP_LIMIT);
    assert!(!r.coverage.complete);
    assert!(!r.coverage.truncated);
    assert!(codes(&r).contains(&"analysis.budget"));
    assert_eq!(r.budget.work.statements, OP_LIMIT + 1); // helper return plus the bounded selected body
}

#[test]
fn parallel_query_fixed_point_scales_on_deep_and_fanout_calls() {
    for n in [8, 32, 128] {
        let mut source = String::from("fn step0(x:i64)->i64{return x;}");
        for i in 1..n {
            source.push_str(&format!(
                "fn step{i}(x:i64)->i64{{return step{}(x);}}",
                i - 1
            ));
        }
        source.push_str(&format!(
            "fn test(){{let a=step{}(1);let b=step{}(2);}} fn main(){{}}",
            n - 1,
            n - 1
        ));
        let r = Fixture::new(&source).report("test");
        assert_eq!(groups(&r)[0].rewrite_safety, Proof::Proven, "{r:#?}");
        assert!(r.budget.work.summary_edges <= 4 * n, "{:?}", r.budget.work);
        println!(
            "parallel call_chain={n} summary_edges={}",
            r.budget.work.summary_edges
        );
        let mut source = String::from("fn leaf(x:i64)->i64{return x;}");
        for i in 0..n {
            source.push_str(&format!("fn branch{i}(x:i64)->i64{{return leaf(x);}}"));
        }
        source.push_str("fn test(){");
        for i in 0..n {
            source.push_str(&format!("let a{i}=branch{i}({i});"));
        }
        source.push_str("}fn main(){}");
        let wide = Fixture::new(&source).report("test");
        assert_eq!(groups(&wide)[0].operations.len(), n);
        assert_eq!(groups(&wide)[0].rewrite_safety, Proof::Proven);
        assert!(
            wide.budget.work.summary_edges <= 8 * n,
            "{:?}",
            wide.budget.work
        );
        println!(
            "parallel fanout={n} summary_edges={}",
            wide.budget.work.summary_edges
        );
    }
}

#[test]
fn parallel_query_return_never_promotes_unreachable_calls() {
    let r = report("return; let a=id(1);let b=id(2);");
    assert!(groups(&r).is_empty());
    assert!(
        r.segments.iter().skip(1).all(
            |s| matches!(s, Segment::Barrier { operation, .. } if operation.kind=="unreachable")
        )
    );
}
#[test]
fn parallel_query_function_values_read_their_binding_and_keep_capture_unknown() {
    let r = report("let f=id;let a=f(1);let b=f(2);");
    assert!(groups(&r).is_empty());
    assert!(codes(&r).contains(&"ownership.capture"));
    assert!(r.segments.iter().any(|s| matches!(s, Segment::Barrier { operation, .. } if !operation.footprint.reads.is_empty() && !operation.footprint.complete)));
}

#[test]
fn parallel_query_contract_change_invalidates_cached_proofs() {
    let f = Fixture::new(
        "@pure @verified fn id(x:i64)->i64{return x;} fn test(){let a=id(1);let b=id(2);} fn main(){}",
    );
    let before = f.report("test");
    assert_eq!(groups(&before)[0].rewrite_safety, Proof::Proven);
    fs::write(f.0.join("main.wi"), "@pure @verified fn id(x:i64)->i64 requires x>=0 {return x;} fn test(){let a=id(1);let b=id(2);} fn main(){}").unwrap();
    let after = f.report("test");
    assert!(
        groups(&after)
            .iter()
            .all(|g| g.rewrite_safety != Proof::Proven)
    );
    assert!(codes(&after).contains(&"effect.panic"));
}

#[test]
fn parallel_query_groups_keep_prerequisites_and_independent_chain() {
    let r = report(
        "let seed=1;let a=id(seed);let b=id(seed);let c=id(a);let d=id(b);let independent=id(9);",
    );
    let gs = groups(&r);
    assert!(
        gs.iter()
            .any(|g| g.operations == ["o1", "o2"] && g.requires == ["o0"])
    );
    assert!(
        gs.iter()
            .any(|g| g.operations == ["o3", "o4"] && g.requires == ["o1", "o2"])
    );
    assert!(gs.iter().all(|g| g.independence == Proof::Proven));
}

#[test]
fn parallel_query_callee_budget_propagates_to_report() {
    let mut source = String::from("fn huge()->i64{");
    for i in 0..OP_LIMIT + 1 {
        source.push_str(&format!("let a{i}={i};"));
    }
    source.push_str("return 1;} fn test(){let a=huge();let b=huge();} fn main(){}");
    let r = Fixture::new(&source).report("test");
    assert!(r.budget.exhausted);
    assert!(!r.coverage.complete);
    assert!(groups(&r).is_empty());
    assert!(codes(&r).contains(&"analysis.budget"));
}

#[test]
fn parallel_query_repeated_opaque_calls_have_linear_resolution_and_bounded_evidence() {
    for n in [16, 64, 256] {
        let f = Fixture::new(
            "fn id(x:i64)->i64{return x;}fn test(){let a=id(1);let b=id(2);}fn main(){}",
        );
        let mut session = f.session();
        let inputs = session.parallel.as_mut().unwrap();
        let body = inputs
            .bodies
            .values_mut()
            .find(|b| b.operations.len() == 2)
            .unwrap();
        let location = body.operations[0].value.location.clone();
        body.operations[0].calls = (0..n)
            .map(|i| capture::Call {
                target: format!("missing{i}"),
                location: crate::ai::Location {
                    start: location.start + i,
                    end: location.end + i,
                    ..location.clone()
                },
            })
            .collect();
        let report = graph::report(body, &inputs.summaries, Work::default());
        let Segment::Barrier { operation, .. } = &report.segments[0] else {
            panic!()
        };
        assert_eq!(operation.reasons.len(), 1);
        assert!(operation.reasons[0].evidence_truncated);
        assert_eq!(report.budget.work.call_resolutions, n + 1);
        assert!(!operation.footprint.complete);
        println!(
            "parallel opaque_calls={n} call_resolutions={} reasons={}",
            report.budget.work.call_resolutions,
            operation.reasons.len()
        );
    }
}

#[test]
fn parallel_query_contract_propagation_is_shared_across_many_callers() {
    for n in [8, 32, 128] {
        let mut source =
            String::from("fn id(x:i64)->i64{return x;}fn test(){let a=id(1);let b=id(2);}");
        for i in 0..n {
            let target = if i == 0 {
                "test".to_string()
            } else {
                format!("caller{}", i - 1)
            };
            source.push_str(&format!(
                "@effects(no_suspend)fn caller{i}(){{{target}();test();}}"
            ));
        }
        source.push_str("fn main(){}");
        let r = Fixture::new(&source).report("test");
        assert_eq!(groups(&r)[0].independence, Proof::Proven);
        assert_eq!(groups(&r)[0].rewrite_safety, Proof::Blocked);
        assert!(
            r.budget.work.contract_nodes <= 4 * n + 32,
            "{:?}",
            r.budget.work
        );
        assert!(
            r.budget.work.contract_edges <= 8 * n + 32,
            "{:?}",
            r.budget.work
        );
        assert!(groups(&r)[0].reasons.len() <= willow_abi::RuntimeEffects::BIT_COUNT as usize + 2);
        println!(
            "parallel contract_callers={n} nodes={} edges={}",
            r.budget.work.contract_nodes, r.budget.work.contract_edges
        );
    }
}

#[test]
fn parallel_query_lock_scope_capture_scales_with_calls_and_nested_locks() {
    for n in [8, 32, 128] {
        let mut source = String::from(
            "fn id(x:i64)->i64{return x;}fn test(){let a=id(1);let b=id(2);}fn main(){",
        );
        for i in 0..n {
            source.push_str(&format!("let m{i}=Mutex::new(0);lock m{i} as v{i}{{"));
        }
        for _ in 0..n {
            source.push_str("test();");
        }
        source.push_str(&"}".repeat(n + 1));
        let r = Fixture::new(&source).report("test");
        assert_eq!(groups(&r)[0].rewrite_safety, Proof::Blocked);
        assert_eq!(groups(&r)[0].independence, Proof::Proven);
        assert!(
            r.budget.work.contract_scope_events <= 64 * n + 128,
            "{:?}",
            r.budget.work
        );
        assert!(groups(&r)[0].reasons.len() <= willow_abi::RuntimeEffects::BIT_COUNT as usize + 2);
        assert!(
            r.budget.work.contract_edges <= 4 * n + 32,
            "{:?}",
            r.budget.work
        );
        println!(
            "parallel locked_calls={n} scope_events={} nodes={} edges={}",
            r.budget.work.contract_scope_events,
            r.budget.work.contract_nodes,
            r.budget.work.contract_edges
        );
    }
}

#[test]
fn parallel_query_cleanup_contexts_scale_and_invalidate() {
    for n in [8, 32, 128] {
        let mut source =
            String::from("fn id(x:i64)->i64{return x;}fn test(){let a=id(1);let b=id(2);}");
        for i in 0..n {
            let target = if i == 0 {
                "test".into()
            } else {
                format!("caller{}", i - 1)
            };
            source.push_str(&format!("fn caller{i}(){{{target}();test();}}"));
        }
        source.push_str("fn main(){");
        for _ in 0..n {
            source.push_str("defer {");
        }
        source.push_str(&format!("caller{}();", n - 1));
        source.push_str(&"}".repeat(n + 1));
        let fixture = Fixture::new(&source);
        let cold = fixture.report("test");
        assert_eq!(groups(&cold)[0].independence, Proof::Proven);
        assert_eq!(groups(&cold)[0].rewrite_safety, Proof::Unknown);
        assert!(!groups(&cold)[0].complete);
        assert!(
            groups(&cold)[0]
                .reasons
                .iter()
                .any(|r| r.code == "cleanup.unwind" && r.evidence_truncated)
        );
        assert!(
            cold.budget.work.contract_nodes <= 4 * n + 32,
            "{:?}",
            cold.budget.work
        );
        assert!(
            cold.budget.work.contract_edges <= 8 * n + 32,
            "{:?}",
            cold.budget.work
        );
        assert!(
            cold.budget.work.contract_scope_events <= 64 * n + 128,
            "{:?}",
            cold.budget.work
        );
        let mut session = fixture.session();
        for _ in 0..2 {
            let result = session
                .query_typed(
                    DirectCommand::Parallel,
                    "test",
                    &SelectorFilter::default(),
                    true,
                )
                .unwrap();
            let DirectQueryData::Parallel(warm) = result.data else {
                panic!()
            };
            assert_eq!(
                serde_json::to_value(&cold).unwrap(),
                serde_json::to_value(warm).unwrap()
            );
        }
        fs::write(
            fixture.0.join("main.wi"),
            source.replace("defer {", "if true {"),
        )
        .unwrap();
        let changed = fixture.report("test");
        assert_eq!(groups(&changed)[0].rewrite_safety, Proof::Proven);
        println!(
            "parallel cleanup_depth={n} nodes={} edges={} scope_events={}",
            cold.budget.work.contract_nodes,
            cold.budget.work.contract_edges,
            cold.budget.work.contract_scope_events
        );
    }
}
