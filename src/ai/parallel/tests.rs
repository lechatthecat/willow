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
        assert!(phase_schedule_is_feasible(&report), "{report:#?}");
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

/// Force every proven group's starts before any of its joins using a gate.
/// A topological order then witnesses simultaneous in-flight children, not
/// merely valid endpoints or the absence of a direct completion-to-start edge.
fn phase_schedule_is_feasible(report: &Report) -> bool {
    use std::collections::{HashMap, VecDeque};
    report.segments.iter().all(|segment| {
        let Segment::Region {
            operations,
            event_dependencies,
            groups,
            ..
        } = segment
        else {
            return true;
        };
        let mut nodes = HashMap::new();
        for op in operations {
            nodes.insert(op.id.as_str(), nodes.len());
            if let Some(execution) = &op.execution {
                for id in [&execution.arguments, &execution.start, &execution.join] {
                    nodes.insert(id.as_str(), nodes.len());
                }
            }
        }
        let proven: Vec<_> = groups
            .iter()
            .filter(|g| g.rewrite_safety == Proof::Proven)
            .collect();
        for group in &proven {
            nodes.insert(group.id.as_str(), nodes.len());
        }
        let mut children = vec![Vec::new(); nodes.len()];
        let mut incoming = vec![0; nodes.len()];
        let mut connect = |from: &str, to: &str| {
            children[nodes[from]].push(nodes[to]);
            incoming[nodes[to]] += 1;
        };
        for edge in event_dependencies {
            connect(&edge.from, &edge.to);
        }
        let by_id: HashMap<_, _> = operations.iter().map(|op| (op.id.as_str(), op)).collect();
        for group in proven {
            for id in &group.operations {
                let execution = by_id[id.as_str()]
                    .execution
                    .as_ref()
                    .expect("proven task binding");
                connect(&execution.start, &group.id);
                connect(&group.id, &execution.join);
            }
        }
        let mut ready: VecDeque<_> = incoming
            .iter()
            .enumerate()
            .filter_map(|(i, &n)| (n == 0).then_some(i))
            .collect();
        let mut visited = 0;
        while let Some(node) = ready.pop_front() {
            visited += 1;
            for &child in &children[node] {
                incoming[child] -= 1;
                if incoming[child] == 0 {
                    ready.push_back(child);
                }
            }
        }
        visited == nodes.len()
    })
}

#[test]
fn parallel_query_phase_schedule_allows_overlap_around_dependent_arguments() {
    let r =
        report("let a=(spawn id(1)).join();let b=(spawn id(a)).join();let c=(spawn id(2)).join();");
    assert_eq!(groups(&r)[0].operations, ["o0", "o2"]);
    assert_eq!(groups(&r)[0].rewrite_safety, Proof::Proven);
    let Segment::Region {
        event_dependencies, ..
    } = &r.segments[0]
    else {
        panic!()
    };
    assert!(
        event_dependencies
            .iter()
            .any(|e| e.from == "o0.join" && e.to == "o1.arguments" && e.reason.code == "data.raw")
    );
    assert!(event_dependencies.iter().any(|e| e.from == "o0.arguments"
        && e.to == "o2.arguments"
        && e.reason.code == "evaluation.order"));

    // The checker must detect indirect ordering contradictions, including the
    // former global argument chain. A valid endpoint alone is insufficient.
    let mut invalid = r.clone();
    let Segment::Region {
        event_dependencies, ..
    } = &mut invalid.segments[0]
    else {
        panic!()
    };
    let mut edge = event_dependencies
        .iter()
        .find(|e| e.from == "o0.arguments" && e.to == "o2.arguments")
        .unwrap()
        .clone();
    edge.from = "o1.arguments".into();
    event_dependencies.push(edge);
    assert!(!phase_schedule_is_feasible(&invalid));
}

#[test]
fn parallel_query_phase_schedule_scales_across_interleaved_chains() {
    for count in [8, 32, 128] {
        let mut body = String::new();
        for i in 0..count {
            // A long chain occurs textually before its independent sibling.
            body.push_str(&format!("let a{i}=(spawn id({i})).join();"));
            body.push_str(&format!("let b{i}=(spawn id(a{i})).join();"));
            body.push_str(&format!("let c{i}=(spawn id(b{i})).join();"));
            body.push_str(&format!("let d{i}=(spawn id({i})).join();"));
        }
        let r = report(&body);
        assert_eq!(groups(&r).len(), 3);
        assert!(groups(&r).iter().all(|g| g.rewrite_safety == Proof::Proven));
        // N=4*count, D=2*count, L=3. Two phase edges per binding plus
        // N-L argument edges plus D completion-to-use edges: 3N-L+D.
        assert_eq!(r.budget.work.event_edges, 14 * count - 3);
        println!(
            "phase operations={} levels=3 dependencies={} event_edges={}",
            4 * count,
            2 * count,
            r.budget.work.event_edges
        );
    }
    for body in [
        "let a=id(1);let b=id(a);let c=2&7;let d=id(b);let e=c^3;",
        "let mut a=1;let b=id(a);a=2;let c=id(3);let d=id(a);",
        "let a=id(1);let b=id(a+1);let c=id(2);let d=id(b);",
    ] {
        // Also covers mixed scalar inputs, WAR/WAW and an unsafe intervening
        // expression; the shared report helper checks the entire phase DAG.
        report(body);
    }
}

#[test]
fn parallel_query_phase_schedule_preserves_panic_and_progress_order() {
    for unsafe_body in ["return x+1;", "return risky(x);"] {
        let r = Fixture::new(&format!(
            "fn id(x:i64)->i64{{return x;}}fn risky(x:i64)->i64{{{unsafe_body}}}fn test(){{let p=id(1);let a=id(p);let b=risky(a);let c=risky(2);let d=id(c);}}fn main(){{}}"
        )).report("test");
        // a and d have no memory dependency, but overlapping them would need
        // the second risky call to precede the first. Keep its join ordering.
        let Segment::Region {
            dependencies,
            event_dependencies,
            unordered_pairs,
            ..
        } = &r.segments[0]
        else {
            panic!("{r:#?}")
        };
        assert_eq!(*unordered_pairs, Proof::Proven);
        assert!(
            !dependencies
                .iter()
                .any(|edge| edge.from == "o1" && edge.to == "o4")
        );
        assert!(event_dependencies.iter().any(|edge| edge.from == "o2.join"
            && edge.to == "o3.arguments"
            && edge.reason.code == "evaluation.order"));
        assert!(
            groups(&r)
                .iter()
                .all(|group| group.rewrite_safety != Proof::Proven
                    || !(group.operations.contains(&"o1".into())
                        && group.operations.contains(&"o4".into())))
        );
    }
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
fn parallel_query_immediate_join_has_split_phases_and_join_to_use() {
    let r =
        report("let a=(spawn id(1)).join();let b=(spawn id(2)).join();let c=(spawn id(a)).join();");
    let g = groups(&r);
    assert_eq!(g.len(), 1, "{r:#?}");
    assert_eq!(g[0].operations, ["o0", "o1"]);
    assert_eq!(g[0].rewrite_safety, Proof::Proven, "{r:#?}");
    let Segment::Region {
        operations,
        event_dependencies,
        ..
    } = &r.segments[0]
    else {
        panic!("{r:#?}")
    };
    assert!(
        operations
            .iter()
            .all(|op| op.execution.as_ref().unwrap().model == "immediate_join")
    );
    for (from, to, code) in [
        ("o0.arguments", "o0.start", "task.arguments"),
        ("o0.start", "o0.join", "task.completion"),
        ("o0.arguments", "o1.arguments", "evaluation.order"),
        ("o0.join", "o2.arguments", "data.raw"),
    ] {
        assert!(
            event_dependencies
                .iter()
                .any(|e| e.from == from && e.to == to && e.reason.code == code),
            "{r:#?}"
        );
    }
    assert!(
        !event_dependencies
            .iter()
            .any(|e| e.from == "o0.join" && e.to == "o1.arguments")
    );
}

#[test]
fn parallel_query_immediate_join_preserves_child_and_argument_hazards() {
    for (callee, argument, code) in [
        ("fn job(x:i64)->i64{return x;}", "x+1", "effect.panic"),
        ("fn job(x:i64)->i64{println(x);return x;}", "1", "effect.io"),
        (
            "fn job(x:i64)->i64{sleep(x);return x;}",
            "1",
            "progress.unknown",
        ),
    ] {
        let r = Fixture::new(&format!("{callee} fn test(x:i64){{let a=(spawn job({argument})).join();let b=(spawn job(2)).join();}}fn main(){{}}" )).report("test");
        assert!(codes(&r).contains(&code), "{r:#?}");
        assert!(
            groups(&r).iter().all(|g| g.rewrite_safety != Proof::Proven),
            "{r:#?}"
        );
    }
}

#[test]
fn parallel_query_immediate_phase_expansion_is_linear() {
    for count in [16, 64, 256] {
        let mut source = String::from("fn id(x:i64)->i64{return x;}fn test(){");
        for i in 0..count {
            source.push_str(&format!("let v{i}=(spawn id({i})).join();"));
        }
        source.push_str("}fn main(){}");
        let r = Fixture::new(&source).report("test");
        let Segment::Region {
            event_dependencies,
            operations,
            ..
        } = &r.segments[0]
        else {
            panic!("{r:#?}")
        };
        assert_eq!(operations.len(), count);
        assert_eq!(event_dependencies.len(), 3 * count - 1);
        assert_eq!(groups(&r)[0].rewrite_safety, Proof::Proven);
        println!(
            "immediate operations={count} phase_edges={}",
            event_dependencies.len()
        );
    }
}
#[test]
fn parallel_query_scalar_levels_and_mixed_call_subgroups() {
    let r = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(a:i64,b:i64){let x=id(a);let y=id(b);let z=a&b;let p=x|z;let q=y^z;} fn main(){}",
    )
    .report("test");
    let g = groups(&r);
    assert_eq!(g.len(), 2, "{r:#?}");
    for (group, operations) in [(g[0], vec!["o0", "o1", "o2"]), (g[1], vec!["o3", "o4"])] {
        assert_eq!(group.operations, operations);
        assert_eq!(group.independence, Proof::Proven);
        assert_eq!(group.rewrite_safety, Proof::Proven);
        assert_eq!(group.transformation, "snapshot_spawn_join");
        assert_eq!(group.recommendation, "consider_spawn_join");
        assert!(group.reasons.is_empty());
    }
    assert_eq!(g[1].requires, ["o0", "o1", "o2"]);

    // Independent assignments remain visible without suggesting task captures
    // of mutable locals. Same-local read/write dependencies still order them.
    let r = report("let mut x=1;let mut y=2;x=3;y=4;let a=x;let b=y;x=a;");
    let g = groups(&r);
    assert_eq!(g.len(), 3, "{r:#?}");
    for (index, (group, expected)) in g
        .iter()
        .zip([["o0", "o1"], ["o2", "o3"], ["o4", "o5"]])
        .enumerate()
    {
        assert_eq!(group.operations, expected);
        assert_eq!(group.independence, Proof::Proven);
        assert_eq!(
            group.rewrite_safety,
            if index == 1 {
                Proof::Unknown
            } else {
                Proof::Proven
            }
        );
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
    assert!(
        r.human(false, false)
            .iter()
            .any(|line| line.contains("ELIGIBLE"))
    );
    assert!(
        r.human(false, false)
            .iter()
            .all(|line| !line.contains("unordered_pairs"))
    );
    assert_eq!(
        serde_json::to_value(&r).unwrap()["segments"][0]["unordered_pairs"],
        "proven"
    );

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
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].operations.len(), 2 * size);
        assert_eq!(g[0].independence, Proof::Proven);
        assert_eq!(g[0].rewrite_safety, Proof::Proven);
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
    for (body, unsafe_id) in [
        ("let zero = 0; let a = id(1 / zero); let b = id(2);", "o1"),
        ("let a = id(1 + 2); let b = id(2);", "o0"),
    ] {
        let r = report(body);
        assert!(codes(&r).contains(&"effect.panic"));
        assert!(
            groups(&r).iter().all(|g| g.rewrite_safety != Proof::Proven
                || !g.operations.iter().any(|id| id == unsafe_id))
        );
        if unsafe_id == "o1" {
            assert_eq!(groups(&r)[0].operations, ["o0", "o2"]);
            assert_eq!(groups(&r)[0].rewrite_safety, Proof::Proven);
        }
    }
    let r = Fixture::new(
        "fn bad(x:i64)->i64{return x+1;} fn test(){let a=bad(1);let b=bad(2);} fn main(){}",
    )
    .report("test");
    assert!(groups(&r).iter().all(|g| g.rewrite_safety == Proof::Proven));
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
    let immutable = Fixture::new("class Cell {pub x:i64;} fn read(c:Cell)->i64{return c.x;} fn test(c:Cell,d:Cell){let a=read(c);let b=read(d);} fn main(){}").report("test");
    assert!(immutable.coverage.complete);
    assert!(
        groups(&immutable)
            .iter()
            .any(|group| group.rewrite_safety == Proof::Proven)
    );
    let r = Fixture::new("interface Cell {fn get(self)->i64;} fn read(c:Cell)->i64{return c.get();} fn test(c:Cell,d:Cell){let a=read(c);let b=read(d);} fn main(){}").report("test");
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
            .all(|g| g.independence == Proof::Proven && g.rewrite_safety == Proof::Proven)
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
    // Helper return plus the bounded selected body; the conservative
    // loop-event index has its own scoped budget.
    assert_eq!(
        r.budget.work.statements - r.budget.work.scoped_statements,
        OP_LIMIT + 1
    );
    assert!(r.budget.work.scoped_statements <= OP_LIMIT);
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
fn parallel_query_function_values_use_checked_targets_and_reject_opaque_captures() {
    let r = report("let f=id;let a=f(1);let b=f(2);");
    assert!(groups(&r).iter().any(|g| g.rewrite_safety == Proof::Proven));
    let r =
        Fixture::new("fn test(f:fn(i64)->i64){let a=f(1);let b=f(2);} fn main(){}").report("test");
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
    // The recaptured contract still carries its possible panic, now observed
    // at a source-order join rather than prohibiting this adjacent pair.
    assert!(
        groups(&after)
            .iter()
            .any(|g| g.rewrite_safety == Proof::Proven)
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
                task_body: true,
                immutable_result: false,
                target: format!("missing{i}"),
                arguments: Vec::new(),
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

#[test]
fn extended_batch_revision_resolution_cache_and_bounds() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){if true {let a=id(1);let b=id(2);}} fn other(){let a=id(1);let b=id(2);} fn main(){}",
    );
    let (snapshot, inputs) = crate::CompilerSession::new(
        f.0.join("main.wi").to_str().unwrap(),
        "",
        &crate::CompilerOptions::debug(),
        None,
    )
    .parallel_extended_with_emitter(&mut crate::diagnostics::HumanEmitter)
    .unwrap();
    let revision = snapshot.revision.clone();
    let mut inputs = inputs;
    let ids: HashMap<_, _> = snapshot
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f.id.clone()))
        .collect();
    let functions = vec![
        ids["test"].clone(),
        ids["other"].clone(),
        ids["test"].clone(),
        "missing".into(),
    ];
    let cold = inputs
        .report_batch(&snapshot, &revision, &functions, true)
        .unwrap();
    let warm = inputs
        .report_batch(&snapshot, &revision, &functions, true)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&cold).unwrap(),
        serde_json::to_value(&warm).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&cold[0]).unwrap(),
        serde_json::to_value(&cold[2]).unwrap()
    );
    assert!(cold[3].is_none());
    assert!(
        inputs
            .report_batch(&snapshot, "stale", &functions, true)
            .is_err()
    );
    assert!(
        inputs
            .report_batch(&snapshot, &revision, &[], true)
            .is_err()
    );
    assert!(
        inputs
            .report_batch(&snapshot, &revision, &vec![ids["test"].clone(); 257], true)
            .is_err()
    );
}

#[test]
fn extended_scoped_capture_and_output_scale_with_statements() {
    for shape in ["fanout", "chain", "root_chain"] {
        for n in [8, 32, 128] {
            let body = if shape == "fanout" {
                "if true{let a=id(1);let b=id(2);}".repeat(n)
            } else if shape == "root_chain" {
                format!(
                    "{}{}store(&mut p0.left);store(&mut p0.right);{}",
                    (0..n)
                        .map(|i| format!("let p{i}=new Pair(1,2);"))
                        .collect::<String>(),
                    "if true{".repeat(n),
                    "}".repeat(n)
                )
            } else {
                format!(
                    "{}let a=id(1);let b=id(2);{}",
                    "if true{".repeat(n),
                    "}".repeat(n)
                )
            };
            let f = Fixture::new(&format!(
                "class Pair{{pub left:i64;pub right:i64;}}fn store(x:&mut i64){{x=7;}}fn id(x:i64)->i64{{return x;}}fn test(){{{body}}}fn main(){{}}"
            ));
            let (snapshot, mut inputs) = crate::CompilerSession::new(
                f.0.join("main.wi").to_str().unwrap(),
                "",
                &crate::CompilerOptions::debug(),
                None,
            )
            .parallel_extended_with_emitter(&mut crate::diagnostics::HumanEmitter)
            .unwrap();
            let id = snapshot
                .functions
                .iter()
                .find(|f| f.name == "test")
                .unwrap()
                .id
                .clone();
            let report = inputs.report(&snapshot, &id, true).unwrap();
            let extended = report.extended.unwrap();
            assert_eq!(extended.scopes.len(), n);
            assert_eq!(
                extended
                    .opportunities
                    .iter()
                    .filter(|c| c.rewrite_safety == Proof::Proven)
                    .count(),
                if shape == "fanout" { n } else { 1 }
            );
            assert!(
                extended.work.statements <= 8 * n + 32,
                "{shape} {n}: {:?}",
                extended.work
            );
            assert!(
                extended.work.expressions <= 16 * n + 32,
                "{shape} {n}: {:?}",
                extended.work
            );
            assert!(extended.work.candidate_pairs <= 4 * n + 16);
            eprintln!(
                "extended {shape} n={n} statements={} expressions={} candidates={}",
                extended.work.statements, extended.work.expressions, extended.work.candidate_pairs
            );
        }
    }
}

#[test]
fn shared_task_loans_exclude_parent_access_but_allow_shared_children() {
    use super::regions::{Footprint as Regions, Root};
    let at = crate::ai::Location {
        path: "test.wi".into(),
        start: 0,
        end: 1,
        display: None,
    };
    for same_owner in [false, true] {
        for projection in [0, 1, 2, 3] {
            for access in [0, 1, 2] {
                let mut left = Regions::default();
                let mut right = Regions::default();
                left.shared_loans
                    .insert(Root::Fresh("a".into(), None), at.clone());
                let owner = Root::Fresh(if same_owner { "a" } else { "b" }.into(), None);
                let root = match projection {
                    0 => owner,
                    1 => owner.field("value"),
                    2 => owner.index(Some(0)),
                    _ => owner.index(None),
                };
                let accesses = match access {
                    0 => &mut right.evaluation_reads,
                    1 => &mut right.evaluation_writes,
                    _ => &mut right.shared_loans,
                };
                accesses.insert(root, at.clone());
                let reasons =
                    regions::reasons(&left, &right, &Default::default(), &mut Work::default());
                assert_eq!(
                    reasons.iter().any(|reason| reason.code == "ownership.loan"),
                    same_owner && access != 2,
                    "owner={same_owner} projection={projection} access={access}"
                );
            }
        }
    }
}

#[test]
fn extended_index_overlap_is_symmetric_and_wildcards_overlap() {
    use super::regions::{Footprint as Regions, Root};
    let at = crate::ai::Location {
        path: "test.wi".into(),
        start: 0,
        end: 1,
        display: None,
    };
    for (left, right, conflict) in [
        (Some(0), Some(1), false),
        (Some(0), Some(0), true),
        (None, Some(1), true),
        (Some(1), None, true),
        (None, None, true),
    ] {
        let mut a = Regions::default();
        let mut b = Regions::default();
        a.writes
            .insert(Root::Fresh("array".into(), None).index(left), at.clone());
        b.reads
            .insert(Root::Fresh("array".into(), None).index(right), at.clone());
        let reasons = regions::reasons(&a, &b, &Default::default(), &mut Work::default());
        assert_eq!(!reasons.is_empty(), conflict, "{left:?} {right:?}");
    }
}

#[test]
fn extended_limits_are_not_safety_evidence() {
    for n in [64, OP_LIMIT + 2] {
        let f = Fixture::new(&format!(
            "fn id(x:i64)->i64{{return x;}}fn test(values:FrozenArray<i64>){{for value in values{{{}}}}}fn main(){{}}",
            "id(1);id(2);".repeat(n)
        ));
        let (snapshot, mut inputs) = crate::CompilerSession::new(
            f.0.join("main.wi").to_str().unwrap(),
            "",
            &crate::CompilerOptions::debug(),
            None,
        )
        .parallel_extended_with_emitter(&mut crate::diagnostics::HumanEmitter)
        .unwrap();
        let id = snapshot
            .functions
            .iter()
            .find(|f| f.name == "test")
            .unwrap()
            .id
            .clone();
        let all = inputs
            .report(&snapshot, &id, true)
            .unwrap()
            .extended
            .unwrap();
        let short = inputs
            .report(&snapshot, &id, false)
            .unwrap()
            .extended
            .unwrap();
        assert!(short.coverage.truncated);
        assert!(short.coverage.shown <= 50);
        assert_eq!(short.coverage.total, all.coverage.total);
        if n > OP_LIMIT {
            assert!(!all.coverage.complete);
            assert!(
                all.opportunities
                    .iter()
                    .all(|c| c.rewrite_safety != Proof::Proven)
            );
        } else {
            assert!(all.coverage.complete);
            assert!(
                short
                    .opportunities
                    .iter()
                    .all(|c| c.rewrite_safety == Proof::Proven)
            );
        }
    }
}

#[test]
fn extended_assignment_receiver_identity_precedes_value_rebinding() {
    for (source, indexed) in [
        (
            "class Cell{pub value:i64;} fn replace(slot:&mut Cell,other:&mut Cell)->i64{slot=other;return 7;} fn subject(){let mut current=new Cell(1);let mut other=new Cell(2);current.value=replace(&mut current,&mut other);}fn main(){}",
            false,
        ),
        (
            "import std::collections::Array; fn replace(slot:&mut Array<i64>,other:&mut Array<i64>)->i64{slot=other;return 7;} fn subject(){let mut current:Array<i64>=[1,2];let mut other:Array<i64>=[3,4];current[0]=replace(&mut current,&mut other);}fn main(){}",
            true,
        ),
    ] {
        let f = Fixture::new(source);
        let (snapshot, inputs) = crate::CompilerSession::new(
            f.0.join("main.wi").to_str().unwrap(),
            "",
            &crate::CompilerOptions::debug(),
            None,
        )
        .suggest_parallel_with_emitter(&mut crate::diagnostics::HumanEmitter)
        .unwrap();
        let id = &snapshot
            .functions
            .iter()
            .find(|f| f.name == "subject")
            .unwrap()
            .id;
        let body = &inputs.bodies[id];
        let root = regions::Root::Fresh(body.operations[0].value.binding.clone().unwrap(), None);
        let expected = if indexed {
            root.index(Some(0))
        } else {
            root.field("value")
        };
        assert!(body.operations[2].regions.writes.contains_key(&expected));
        assert!(
            !body.operations[2]
                .regions
                .writes
                .contains_key(&regions::Root::Unknown)
        );
        if indexed {
            assert!(
                body.operations[2]
                    .value
                    .reasons
                    .iter()
                    .any(|r| r.code == "effect.panic")
            );
        }
    }
}

#[test]
fn parallel_shared_checked_scaling_and_cache() {
    // Explicit scalar slots preserve the original disjoint-write graph while
    // avoiding unsupported object-reference slot/pointee stability proofs.
    for shape in ["adjacent", "chain", "fanout"] {
        for n in [8usize, 32, 128] {
            let prefix = "fn put(c:&mut i64){c=7;} fn main(){}";
            let source = match shape {
                "adjacent" => {
                    let declarations = (0..n)
                        .map(|i| format!("let mut a{i}=0;"))
                        .collect::<String>();
                    let calls = (0..n)
                        .map(|i| format!("put(&mut a{i});"))
                        .collect::<String>();
                    format!("{prefix} fn subject(){{{declarations}{calls}}}")
                }
                "chain" => {
                    let wrappers = (0..n)
                        .map(|i| {
                            let callee = if i == 0 {
                                "put".to_owned()
                            } else {
                                format!("wrap{}", i - 1)
                            };
                            format!("fn wrap{i}(c:&mut i64){{{callee}(&mut c);}}")
                        })
                        .collect::<String>();
                    format!(
                        "{prefix} {wrappers} fn subject(){{let mut a=0;let mut b=0;wrap{}(&mut a);wrap{}(&mut b);}}",
                        n - 1,
                        n - 1
                    )
                }
                _ => {
                    let calls = "put(&mut c);".repeat(n);
                    format!(
                        "{prefix} fn wide(c:&mut i64){{{calls}}} fn subject(){{let mut a=0;let mut b=0;wide(&mut a);wide(&mut b);}}"
                    )
                }
            };
            let fixture = Fixture::new(&source);
            let mut session = fixture.session();
            let snapshot = session.snapshot().clone();
            let inputs = session.parallel.as_mut().unwrap();
            let function = inputs
                .names
                .iter()
                .find(|(_, name)| name.ends_with("subject"))
                .unwrap()
                .0
                .clone();
            let cold = inputs.report(&snapshot, &function, true).unwrap();
            let warm = inputs.report(&snapshot, &function, true).unwrap();
            assert_eq!(
                serde_json::to_value(&cold).unwrap(),
                serde_json::to_value(&warm).unwrap()
            );
            let extended = cold.extended.as_ref().unwrap();
            assert_eq!(
                extended.opportunities.len(),
                if shape == "adjacent" { n - 1 } else { 1 }
            );
            assert!(
                extended
                    .opportunities
                    .iter()
                    .all(|pair| pair.rewrite_safety == Proof::Proven),
                "{shape} {n}: {cold:#?}"
            );
            let graph = &cold.budget.work;
            let proof = &extended.work;
            let instantiations = graph.footprint_instantiations + proof.footprint_instantiations;
            let resolutions = graph.call_resolutions + proof.call_resolutions;
            let accesses = graph.region_access_visits + proof.region_access_visits;
            assert!(accesses <= 24 * n + 64, "{shape} {n}: {accesses}");
            assert!(
                instantiations <= 32 * n + 64,
                "{shape} {n}: {instantiations}"
            );
            assert!(resolutions <= 4 * n + 8, "{shape} {n}: {resolutions}");
            assert!(proof.candidate_pairs <= 3 * n + 8);
            println!(
                "shared shape={shape} n={n} opportunities={} instantiations={instantiations} resolutions={resolutions} region_accesses={accesses} pair_visits={}",
                extended.opportunities.len(),
                proof.candidate_pairs
            );
        }
    }
}

#[test]
fn parallel_shared_budget_preserves_known_blockers() {
    let tail = (0..OP_LIMIT)
        .map(|i| format!("let v{i}=1;"))
        .collect::<String>();
    // Both calls write the same cell. Panics no longer block a pair because
    // joins keep source order, so the known blocker is a data dependency.
    let source = format!(
        "class Cell{{pub n:i64;}} fn bump(c:&mut Cell)->i64{{c.n=c.n+1;return c.n;}} fn subject(c:&mut Cell){{let a=bump(&mut c);let b=bump(&mut c);{tail}}} fn main(){{}}"
    );
    let report = Fixture::new(&source).report("subject");
    assert!(report.budget.exhausted);
    let pairs = &report.extended.as_ref().unwrap().opportunities;
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].rewrite_safety, Proof::Blocked);
    assert!(
        pairs[0]
            .obligations
            .iter()
            .any(|o| o.reason_code == "ANALYSIS_LIMIT")
    );
    assert!(
        pairs[0]
            .obligations
            .iter()
            .any(|o| o.reason_code == "DATA_DEPENDENCY" && o.status == "FAILED")
    );
    assert!(!groups(&report).iter().any(|group| {
        group.operations.contains(&"o0".to_owned()) && group.operations.contains(&"o1".to_owned())
    }));
}

#[test]
fn parallel_human_output_scaling_and_json_preservation() {
    for n in [8, 16, 32, 64] {
        let source = (0..n)
            .map(|i| format!("let a{i}=id({i});"))
            .collect::<String>();
        let r = report(&source);
        let before = serde_json::to_value(&r).unwrap();
        let lines = r.human(false, false);
        // Adjacent candidates, one prepared group, and one diagnostic graph group.
        assert_eq!(lines.len(), n + 1);
        assert!(lines.iter().all(|line| !line.contains('\n')));
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("ELIGIBLE ["))
                .count(),
            n
        );
        let graph_rows: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("GRAPH GROUP"))
            .collect();
        assert_eq!(graph_rows.len(), 1);
        assert!(graph_rows[0].contains("analysis only; no prepared edit"));
        assert!(!graph_rows[0].contains("ELIGIBLE"));
        let explained = r.human(true, false);
        assert_eq!(explained.len(), n + 1);
        assert!(
            explained
                .iter()
                .all(|line| line.contains("; facts:") && line.contains("; assumptions:"))
        );
        assert_ne!(lines, explained);
        let explained_bytes: usize = explained.iter().map(String::len).sum();
        assert!(explained_bytes < 8192 * n);
        assert_eq!(before, serde_json::to_value(&r).unwrap());
        let identified = r.human(true, true);
        assert_eq!(identified.len(), n + 1);
        assert!(identified.iter().all(|line| line.contains('[')));
        let bytes: usize = lines.iter().map(String::len).sum();
        assert!(bytes < 1024 * n);
        println!(
            "parallel human calls={n} rows={} bytes={bytes}",
            lines.len()
        );
    }
    // Many independent small regions exercise indexing across nested scopes.
    for n in [8, 16, 32] {
        let source = "if true {let a=id(1);let b=id(2);}".repeat(n);
        let r = report(&source);
        let lines = r.human(false, false);
        assert_eq!(lines.len(), 2 * n); // one candidate and one branch barrier per scope
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("ELIGIBLE"))
                .count(),
            n
        );
        println!("parallel human scopes={n} rows={}", lines.len());
    }
}

#[test]
fn parallel_query_joined_panics_scale_on_chains_and_pairs() {
    for n in [8, 32, 128] {
        let mut source = String::from("fn step0(x:i64)->i64{return x+1;}");
        for i in 1..n {
            source.push_str(&format!(
                "fn step{i}(x:i64)->i64{{return step{}(x);}}",
                i - 1
            ));
        }
        source.push_str("fn test(){");
        for i in 0..n {
            source.push_str(&format!("let a{i}=step{}({i});", n - 1));
        }
        source.push_str("}fn main(){}");
        let report = Fixture::new(&source).report("test");
        let opportunities = &report.extended.as_ref().unwrap().opportunities;
        assert_eq!(opportunities.len(), n);
        assert!(
            opportunities
                .iter()
                .all(|op| op.rewrite_safety == Proof::Proven)
        );
        assert!(report.budget.work.summary_edges <= 8 * n);
        assert!(report.budget.work.call_resolutions <= 4 * n);
        println!(
            "joined chain and pairs={n} opportunities={} summary_edges={} call_resolutions={}",
            opportunities.len(),
            report.budget.work.summary_edges,
            report.budget.work.call_resolutions
        );
    }
}

#[test]
fn parallel_std_builtin_summary_scaling() {
    for n in [8, 32, 128] {
        let mut source = String::from("fn step0(x:i64)->i64{return x.wrapping_mul(3);}");
        for i in 1..n {
            source.push_str(&format!(
                "fn step{i}(x:i64)->i64{{let a=x.wrapping_add(1);return step{}(a).wrapping_mul(3);}}", i - 1
            ));
        }
        source.push_str("fn test(){");
        for i in 0..n {
            source.push_str(&format!("let a{i}=step{}({i});", n - 1));
        }
        source.push_str("}fn main(){}");
        let report = Fixture::new(&source).report("test");
        let opportunities = &report.extended.as_ref().unwrap().opportunities;
        assert_eq!(opportunities.len(), n);
        assert!(
            opportunities
                .iter()
                .all(|op| op.rewrite_safety == Proof::Proven)
        );
        assert!(report.budget.work.summary_edges <= 8 * n);
        assert!(report.budget.work.call_resolutions <= 4 * n);
        assert!(report.budget.work.expressions <= 32 * n);
        println!(
            "builtin chain and repeated calls={n} opportunities={} summary_edges={} call_resolutions={} expressions={}",
            opportunities.len(),
            report.budget.work.summary_edges,
            report.budget.work.call_resolutions,
            report.budget.work.expressions
        );
    }
}

#[test]
fn parallel_std_builtin_array_footprints_are_parameter_relative() {
    let fixture = Fixture::new(
        "import std::collections::Array; fn read(a:Array<i64>)->i64{return a.len();} fn write(a:&mut Array<i64>){a.push(1);} fn main(){}",
    );
    let session = fixture.session();
    let inputs = session.parallel.as_ref().unwrap();
    for (name, writes) in [("read", false), ("write", true)] {
        let function = session
            .snapshot()
            .functions
            .iter()
            .find(|f| f.name == name)
            .unwrap();
        let summary = &inputs.summaries[&function.id];
        // A read-only array parameter has its own root; `&mut` keeps the
        // ordinary parameter root.
        let root = if writes {
            regions::Root::Parameter(0)
        } else {
            regions::Root::ReadOnlyParameter(0)
        };
        assert!(summary.regions.reads.contains_key(&root), "{name}");
        assert_eq!(summary.regions.writes.contains_key(&root), writes, "{name}");
        assert!(!summary.reasons.contains_key("native.boundary"), "{name}");
        if writes {
            assert!(summary.reasons.contains_key("effect.panic"));
        }
    }
}

#[test]
fn parallel_private_storage_log_repro() {
    let report =
        Fixture::new(include_str!("../../../example/parallel_log_aggregation.wi")).report("report");
    let opportunities = &report.extended.as_ref().unwrap().opportunities;
    assert!(
        opportunities
            .iter()
            .filter(|p| p.rewrite_safety == Proof::Proven)
            .count()
            >= 2,
        "{report:#?}"
    );
}

#[test]
fn parallel_private_storage_depth_and_fanout_retention() {
    for shape in ["depth", "fanout"] {
        for n in [8, 32, 128] {
            let mut source = String::from(
                "import std::collections::Map; fn leaf()->i64{let m=Map<String,i64>::new();m.insert(\"key\",1);return m.len();}",
            );
            let worker = if shape == "depth" {
                for i in 0..n {
                    let callee = if i == 0 {
                        "leaf".to_owned()
                    } else {
                        format!("layer{}", i - 1)
                    };
                    source.push_str(&format!("fn layer{i}()->i64{{return {callee}();}}"));
                }
                format!("layer{}", n - 1)
            } else {
                "leaf".to_owned()
            };
            source.push_str("fn subject(){");
            for i in 0..if shape == "depth" { 3 } else { n } {
                source.push_str(&format!("let v{i}={worker}();"));
            }
            source.push_str("}fn main(){}");
            let fixture = Fixture::new(&source);
            let mut session = fixture.session();
            let snapshot = session.snapshot().clone();
            let inputs = session.parallel.as_mut().unwrap();
            let retained: usize = inputs
                .bodies
                .values()
                .flat_map(|b| &b.operations)
                .map(|op| {
                    op.regions.reads.len()
                        + op.regions.writes.len()
                        + op.calls.iter().map(|c| c.arguments.len()).sum::<usize>()
                })
                .sum();
            let summary_roots: usize = inputs
                .summaries
                .values()
                .map(|s| s.regions.reads.len() + s.regions.writes.len())
                .sum();
            let result = suggest::query(&snapshot, inputs, None).unwrap();
            assert!(result.eligible >= if shape == "depth" { 3 } else { n });
            assert!(
                retained + summary_roots <= 32 * n + 512,
                "{shape} {n}: retained={retained} summary={summary_roots}"
            );
            assert!(result.work.footprint_instantiations <= 64 * n + 512);
            assert!(result.work.region_access_visits <= 64 * n + 512);
            println!(
                "storage shape={shape} n={n} retained_entries={retained} summary_roots={summary_roots} transfers={} visits={} event_edges={}",
                result.work.footprint_instantiations,
                result.work.region_access_visits,
                result.work.event_edges
            );
        }
    }
}

#[test]
fn parallel_private_storage_safety_controls() {
    for (label, worker, expected) in [
        (
            "empty",
            "let m=Map<String,i64>::new(); return m.len();",
            true,
        ),
        (
            "insert",
            "let m=Map<String,i64>::new(); m.insert(\"a\",1); return m.len();",
            true,
        ),
        (
            "alias",
            "let m=Map<String,i64>::new(); let a=m; a.insert(\"a\",1); return m.len();",
            true,
        ),
        ("split", "let a=\"a b\".split(\" \"); return a.len();", true),
        (
            "split_index",
            "let a=\"a b\".split(\" \"); return a[0].len();",
            true,
        ),
        ("io", "println(1); return 1;", false),
        ("defer", "defer { println(1); } return 1;", false),
        (
            "map_io",
            "let m=Map<String,i64>::new(); m.insert(\"a\",1); println(m.len()); return 1;",
            false,
        ),
    ] {
        let source = format!(
            "import std::collections::Map; fn worker()->i64{{{worker}}} fn subject(){{let a=worker(); let b=worker(); let c=worker();}} fn main(){{}}"
        );
        let report = Fixture::new(&source).report("subject");
        let pairs: Vec<_> = report
            .extended
            .as_ref()
            .unwrap()
            .opportunities
            .iter()
            .filter(|p| p.spans.len() == 2)
            .collect();
        assert_eq!(pairs.len(), 2, "{label}: {report:#?}");
        assert!(
            pairs
                .iter()
                .all(|p| (p.rewrite_safety == Proof::Proven) == expected),
            "{label}: {report:#?}"
        );
    }
}

#[test]
fn parallel_private_storage_shared_and_escape_controls() {
    for (label, source) in [
        (
            "object_reference_slots",
            "class Cell{pub n:i64;} fn work(c:&mut Cell){c.n=1;} fn subject(){let mut a=new Cell(0);let mut b=new Cell(0);work(&mut a);work(&mut b);}",
        ),
        (
            "shared_map",
            "fn work(m:&mut Map<String,i64>)->i64{m.insert(\"a\",1);return m.len();} fn subject(m:&mut Map<String,i64>){let a=work(&mut m);let b=work(&mut m);let c=work(&mut m);}",
        ),
        (
            "returned_map",
            "fn work()->Map<String,i64>{return Map<String,i64>::new();} fn subject(){let a=work();let b=work();let c=work();}",
        ),
        (
            "shared_array",
            "fn work(a:&mut Array<i64>)->i64{a[0]=1;return a[0];} fn subject(){let mut a:Array<i64>=[0];let x=work(&mut a);let y=work(&mut a);let z=work(&mut a);}",
        ),
        (
            "nested_array",
            "fn work(m:&mut Map<String,Array<i64>>)->i64{m.get(\"a\").unwrap()[0]=1;return m.len();} fn subject(m:&mut Map<String,Array<i64>>){let a=work(&mut m);let b=work(&mut m);let c=work(&mut m);}",
        ),
        (
            "parent_io",
            "fn work(x:i64)->i64{return x+1;} fn subject(){let a=work(1);println(1);let b=work(2);println(2);let c=work(3);}",
        ),
        (
            "argument_panic",
            "fn work(x:i64)->i64{return x;} fn subject(x:i64){let a=work(x+1);let b=work(x+2);let c=work(x+3);}",
        ),
    ] {
        let source = format!(
            "import std::collections::Map; import std::collections::Array; {source} fn main(){{}}"
        );
        let report = Fixture::new(&source).report("subject");
        assert!(
            report
                .extended
                .as_ref()
                .unwrap()
                .opportunities
                .iter()
                .all(|p| p.rewrite_safety != Proof::Proven),
            "{label}: {report:#?}"
        );
        assert!(
            groups(&report)
                .iter()
                .all(|g| g.rewrite_safety != Proof::Proven),
            "{label}: {report:#?}"
        );
    }
}

#[test]
fn parallel_ordered_frozen_group_repro() {
    let report =
        Fixture::new(include_str!("../../../example/parallel_frozen_counts.wi")).report("report");
    assert!(
        groups(&report)
            .iter()
            .any(|g| g.operations.len() == 3 && g.rewrite_safety == Proof::Proven),
        "{report:#?}"
    );
}

#[test]
fn parallel_ordered_group_prepares_source_order_joins() {
    let fixture = Fixture::new(include_str!("../../../example/parallel_frozen_counts.wi"));
    let mut session = fixture.session();
    let snapshot = session.snapshot().clone();
    let inputs = session.parallel.as_mut().unwrap();
    let suggestions = suggest::query(&snapshot, inputs, None).unwrap();
    let candidate = suggestions
        .candidates
        .iter()
        .find(|c| c.kind == "overlap_call_group" && c.spans.len() == 3)
        .expect("three-call edit");
    let request = suggest::prepare_request(
        &snapshot,
        inputs,
        std::slice::from_ref(&candidate.id),
        &snapshot.revision,
    )
    .unwrap();
    assert_eq!(request.operations.len(), 1);
    let crate::ai::edit::Operation::ReplaceBody { body, .. } = &request.operations[0] else {
        panic!("body replacement");
    };
    assert_eq!(body.matches(" = spawn ").count(), 3);
    assert_eq!(body.matches(".join()").count(), 3);
    assert!(body.rfind(" = spawn ").unwrap() < body.find(".join()").unwrap());
    let handles: Vec<_> = body
        .lines()
        .filter_map(|line| {
            let (binding, _) = line.split_once(" = spawn ")?;
            Some(binding.trim().strip_prefix("let ").unwrap().to_owned())
        })
        .collect();
    let join_positions: Vec<_> = handles
        .iter()
        .map(|handle| body.find(&format!("{handle}.join()")).unwrap())
        .collect();
    assert!(
        join_positions.windows(2).all(|pair| pair[0] < pair[1]),
        "{body}"
    );
}

#[test]
fn parallel_private_storage_late_escape_invalidates_earlier_accesses() {
    for scoped in [false, true] {
        for alias in [false, true] {
            for helper in [false, true] {
                let access = if helper { "read(m)" } else { "m.len()" };
                let escaped = if alias {
                    "let alias=m; let capture=|| alias.len();"
                } else {
                    "let capture=|| m.len();"
                };
                let body = format!(
                    "let m=Map<String,i64>::new();let a={access};let b={access};let c={access};{escaped}"
                );
                let body = if scoped {
                    format!("if true {{{body}}}")
                } else {
                    body
                };
                let source = format!(
                    "import std::collections::Map; fn read(m:Map<String,i64>)->i64{{return m.len();}} fn subject(){{{body}}} fn main(){{}}"
                );
                capture::PRIVATE_ROOT_FINALIZATIONS.with(|v| v.borrow_mut().clear());
                let fixture = Fixture::new(&source);
                let session = fixture.session();
                let inputs = session.parallel.as_ref().unwrap();
                let starts: Vec<_> = ["let a=", "let b=", "let c="]
                    .iter()
                    .map(|text| source.find(text).unwrap())
                    .collect();
                let mut invalidated = std::collections::HashSet::new();
                for op in inputs
                    .bodies
                    .values()
                    .flat_map(|body| &body.operations)
                    .chain(
                        inputs
                            .scopes
                            .values()
                            .flatten()
                            .flat_map(|scope| &scope.body.operations),
                    )
                {
                    if starts.contains(&op.value.location.start) {
                        assert!(
                            op.value
                                .reasons
                                .iter()
                                .any(|r| r.code == "ownership.capture")
                        );
                        if helper {
                            assert!(
                                op.calls
                                    .iter()
                                    .any(|call| call.arguments.contains(&regions::Root::Unknown))
                            );
                        } else {
                            assert!(op.regions.reads.contains_key(&regions::Root::Unknown));
                        }
                        invalidated.insert(op.value.location.start);
                    }
                }
                assert_eq!(
                    invalidated.len(),
                    3,
                    "scoped={scoped} alias={alias} helper={helper}"
                );
                let report = fixture.report("subject");
                assert!(capture::PRIVATE_ROOT_FINALIZATIONS.with(|v| {
                    v.borrow()
                        .iter()
                        .any(|(_, escaped, entries)| *escaped > 0 && *entries >= 3)
                }));
                assert!(
                    report
                        .extended
                        .as_ref()
                        .unwrap()
                        .opportunities
                        .iter()
                        .all(|p| p.rewrite_safety != Proof::Proven),
                    "scoped={scoped} alias={alias} helper={helper}: {report:#?}"
                );
                assert!(
                    groups(&report)
                        .iter()
                        .all(|g| g.rewrite_safety != Proof::Proven)
                );
                for scope in &report.extended.as_ref().unwrap().scopes {
                    for segment in &scope.segments {
                        if let Segment::Region { groups, .. } = segment {
                            assert!(groups.iter().all(|g| g.rewrite_safety != Proof::Proven));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn parallel_private_storage_root_count_boundary() {
    for escape in [false, true] {
        for n in [8, 32, 128, 254, 255, 256, 257] {
            let roots = (0..n)
                .map(|i| format!("let m{i}=Map<String,i64>::new();let v{i}=m{i}.len();"))
                .collect::<String>();
            let captured = if escape {
                format!(
                    "let capture=|| {};",
                    (0..n)
                        .map(|i| format!("m{i}.len()"))
                        .collect::<Vec<_>>()
                        .join("+")
                )
            } else {
                String::new()
            };
            let source = format!(
                "import std::collections::Map; fn subject(){{{roots}let a=m0.len();let b=m0.len();let c=m0.len();{captured}}} fn main(){{}}"
            );
            capture::PRIVATE_ROOT_FINALIZATIONS.with(|v| v.borrow_mut().clear());
            let report = Fixture::new(&source).report("subject");
            let counts = capture::PRIVATE_ROOT_FINALIZATIONS
                .with(|v| *v.borrow().iter().max_by_key(|x| x.0).unwrap());
            assert!(counts.0 >= n && counts.0 <= n + 1, "{counts:?}");
            assert_eq!(counts.1, if escape { n } else { 0 });
            assert!(counts.2 >= n + 3 && counts.2 <= 4 * n + 16, "{counts:?}");
            let expected = !escape && n <= 256;
            assert_eq!(
                report
                    .extended
                    .as_ref()
                    .unwrap()
                    .opportunities
                    .iter()
                    .any(|p| p.rewrite_safety == Proof::Proven),
                expected,
                "n={n} escape={escape}: {report:#?}"
            );
            assert!(report.budget.work.region_access_visits <= 16 * n + 64);
            println!(
                "private roots n={n} escape={escape} retained={} escaped={} entries={} visits={}",
                counts.0, counts.1, counts.2, report.budget.work.region_access_visits
            );
        }
    }
}

#[test]
fn parallel_readonly_collection_loans_use_spawn_eligibility() {
    for (ty, body) in [
        ("Array<i64>", "value.len()"),
        ("Map<String,i64>", "value.len()"),
        ("Map<String,Array<i64>>", "value.len()"),
    ] {
        let source = format!(
            "import std::collections::Array; import std::collections::Map; fn read(value:{ty})->i64{{{body}}} fn subject(value:{ty}){{let a=read(value);let b=read(value);}} fn main(){{}}"
        );
        let fixture = Fixture::new(&source);
        let session = fixture.session();
        let inputs = session.parallel.as_ref().unwrap();
        let function = session
            .snapshot()
            .functions
            .iter()
            .find(|f| f.name == "read")
            .unwrap();
        let summary = &inputs.summaries[&function.id];
        assert!(
            summary
                .regions
                .reads
                .contains_key(&regions::Root::ReadOnlyParameter(0)),
            "{ty}: missing readonly parameter root"
        );
        let report = fixture.report("subject");
        assert!(
            report
                .extended
                .as_ref()
                .unwrap()
                .opportunities
                .iter()
                .any(|p| p.spans.len() == 2 && p.rewrite_safety == Proof::Proven),
            "{ty}: {report:#?}"
        );
    }
}
