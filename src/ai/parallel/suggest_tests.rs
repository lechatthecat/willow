use super::*;
use crate::{CompilerOptions, CompilerSession, diagnostics::HumanEmitter};

#[test]
fn suggestions_reuse_inputs_and_refuse_cross_revision() {
    let path =
        std::env::temp_dir().join(format!("willow-suggestion-cache-{}.wi", std::process::id()));
    let analyze = || {
        CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .suggest_parallel_with_emitter(&mut HumanEmitter)
            .unwrap()
    };
    for n in [8, 32, 128] {
        let body = (0..n)
            .map(|i| format!("let v{i}=leaf({i});"))
            .collect::<String>();
        let source =
            format!("fn leaf(x:i64)->i64{{return x;}} fn subject(){{{body}}} fn main(){{}}");
        std::fs::write(&path, &source).unwrap();
        let (snapshot, mut inputs) = analyze();
        let cold = suggest::query(&snapshot, &mut inputs, None).unwrap();
        let warm = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(
            serde_json::to_value(&cold).unwrap(),
            serde_json::to_value(&warm).unwrap()
        );
        assert_eq!(cold.total, n - 1);
        assert_eq!(cold.eligible, n - 1);
        assert_eq!(cold.work.call_resolutions, n);
        assert_eq!(cold.work.access_visits, 2 * (n - 1));
        eprintln!(
            "suggest statements={n} pairs={} call_resolutions={} access_visits={}",
            cold.total, cold.work.call_resolutions, cold.work.access_visits
        );
        let ids: Vec<_> = cold
            .candidates
            .iter()
            .step_by(2)
            .map(|c| c.id.clone())
            .collect();
        let prepared =
            suggest::prepare_request(&snapshot, &mut inputs, &ids, &snapshot.revision).unwrap();
        assert_eq!(prepared.operations.len(), 1);
        let crate::ai::edit::Operation::ReplaceBody { body, .. } = &prepared.operations[0] else {
            panic!("body replacement expected")
        };
        assert_eq!(body.matches(" = spawn ").count(), n);
        assert_eq!(body.matches(".join()").count(), n);
        eprintln!("suggest operations={n} generated_starts={n} generated_joins={n}");
        std::fs::write(&path, source.replace("return x;", "println(x);return x;")).unwrap();
        let (changed, mut changed_inputs) = analyze();
        assert!(suggest::query(&changed, &mut inputs, None).is_err());
        assert_eq!(
            suggest::query(&changed, &mut changed_inputs, None)
                .unwrap()
                .eligible,
            0
        );
        assert!(
            suggest::prepare_request(
                &changed,
                &mut changed_inputs,
                &[cold.candidates[0].id.clone()],
                &snapshot.revision
            )
            .is_err()
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_scoped_inheritance_stays_linear() {
    let path = std::env::temp_dir().join(format!(
        "willow-suggestion-inheritance-{}.wi",
        std::process::id()
    ));
    for n in [8, 32, 128] {
        let mut source = String::from(
            "fn id(x:i64)->i64{return x;} class Unrelated{pub fn subject(self){let a=id(1);let b=id(2);}} open class Base{pub open fn run(self){}} fn main(){}",
        );
        for i in 0..n {
            source.push_str(&format!(
                "class Child{i} extends Base{{pub override fn run(self){{}}}}"
            ));
        }
        std::fs::write(&path, &source).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let visits = capture::INHERITED_LINK_VISITS.with(std::cell::Cell::get);
        let links = snapshot.semantic.rename_links.len();
        assert!(
            visits >= 3 * n && visits <= 3 * links,
            "n={n} links={links} visits={visits}"
        );
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(report.total, 1);
        assert_eq!(report.eligible, 1);
        eprintln!("unrelated inheritance children={n} links={links} visits={visits} eligible=1");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_conditional_arguments_visit_each_expression_once() {
    let path = std::env::temp_dir().join(format!(
        "willow-suggestion-conditional-{}.wi",
        std::process::id()
    ));
    for shape in ["match", "ternary"] {
        let mut previous = None;
        for n in [8_usize, 32, 64] {
            let argument = if shape == "match" {
                let arms = (0..n).map(|i| format!("{i}=>x,")).collect::<String>();
                format!("match tag {{{arms}_=>y}}")
            } else {
                let mut expression = String::from("y");
                for _ in 0..n {
                    expression = format!("c ? x : ({expression})");
                }
                expression
            };
            let source = format!(
                "fn id(x:i64)->i64{{return x;}} fn subject(c:bool,tag:i64,x:i64,y:i64){{let a=id({argument});let b=id({argument});}} fn main(){{}}"
            );
            std::fs::write(&path, source).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(report.total, 1);
            assert_eq!(report.eligible, 1);
            let visits = report.work.expressions;
            if let Some((last_n, last_visits)) = previous {
                assert_eq!(
                    visits - last_visits,
                    (n - last_n) * if shape == "match" { 2 } else { 6 }
                );
            }
            previous = Some((n, visits));
            let request = suggest::prepare_request(
                &snapshot,
                &mut inputs,
                &[report.candidates[0].id.clone()],
                &snapshot.revision,
            )
            .unwrap();
            let crate::ai::edit::Operation::ReplaceBody { body, .. } = &request.operations[0]
            else {
                panic!("body replacement expected")
            };
            assert_eq!(body.matches(&argument).count(), 2);
            assert_eq!(body.matches(" = spawn ").count(), 2);
            assert_eq!(body.matches(".join()").count(), 2);
            eprintln!(
                "conditional shape={shape} nodes={n} expression_visits={visits} preserved_arguments=2"
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_resolved_function_values_scale_with_targets_and_bodies() {
    let path = std::env::temp_dir().join(format!(
        "willow-suggestion-callable-scale-{}.wi",
        std::process::id()
    ));
    for n in [8, 32, 128] {
        let mut source = String::from("fn leaf(x:i64)->i64{return x;} fn main(){}");
        for i in 0..n {
            let next = if i == 0 {
                String::from("leaf")
            } else {
                format!("wrapper{}", i - 1)
            };
            source.push_str(&format!(
                "fn wrapper{i}(x:i64)->i64{{let f={next};return f(x);}}"
            ));
        }
        source.push_str(&format!(
            "fn subject(){{let f=wrapper{};let a=f(3);let b=f(5);}}",
            n - 1
        ));
        std::fs::write(&path, source).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(report.eligible, 1);
        assert!(
            report.work.summary_edges <= 32 * n + 100,
            "n={n} edges={}",
            report.work.summary_edges
        );
        eprintln!(
            "callable chain={n} summary_edges={} bodies={}",
            report.work.summary_edges, report.work.bodies
        );
    }
    for n in [8_usize, 32, 128] {
        let mut source = String::from("fn main(){} fn subject(){");
        for i in 0..n {
            source.push_str(&format!(
                "let callable{i}=|x:i64| x;let a{i}=callable{i}(3);let b{i}=callable{i}(5);"
            ));
        }
        source.push('}');
        std::fs::write(&path, source).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(report.total, n);
        assert_eq!(report.eligible, n);
        assert!(report.work.expressions <= 8 * n + 2);
        assert!(report.work.summary_edges <= 12 * n + 10);
        eprintln!(
            "callable lambdas={n} expression_visits={} summary_edges={}",
            report.work.expressions, report.work.summary_edges
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_immediate_resolved_function_value_keeps_argument_hazards() {
    let path = std::env::temp_dir().join(format!(
        "willow-suggestion-immediate-callable-{}.wi",
        std::process::id()
    ));
    for (argument, eligible) in [("4", 1), ("n+1", 0)] {
        std::fs::write(&path,format!("fn id(x:i64)->i64{{return x;}} fn other(x:i64)->i64{{return x & 1;}} fn subject(c:bool,n:i64){{let f=c ? id : other;let a=(spawn f({argument})).join();let b=f(7);}} fn main(){{}}")).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(
            report.eligible,
            eligible,
            "{}",
            serde_json::to_string(&report).unwrap()
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_join_evidence_scales_across_arguments_and_wrappers() {
    let path = std::env::temp_dir().join(format!("willow-join-evidence-{}.wi", std::process::id()));
    for shape in ["arguments", "wrappers"] {
        let mut previous = None;
        for n in [8_usize, 32, 128] {
            let mut source = String::from("fn id(x:i64)->i64{return x;} fn main(){}");
            if shape == "arguments" {
                let argument = std::iter::repeat_n("(spawn id(1)).join()", n)
                    .collect::<Vec<_>>()
                    .join(" & ");
                source.push_str(&format!("fn subject(){{id({argument});id({argument});}}"));
            } else {
                source.push_str("fn base(x:i64)->i64{if x>0{return x;}return 0;}");
                for i in 0..n {
                    let child = if i == 0 {
                        "base".into()
                    } else {
                        format!("step{}", i - 1)
                    };
                    source.push_str(&format!(
                        "fn step{i}(x:i64)->i64{{return (spawn {child}(x)).join();}}"
                    ));
                }
                source.push_str(&format!(
                    "fn subject(){{step{}(1);step{}(2);}}",
                    n - 1,
                    n - 1
                ));
            }
            std::fs::write(&path, source).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(report.total, 1);
            assert_eq!(report.eligible, 1);
            let work = report.work.expressions + report.work.summary_edges;
            assert!(work < 40 * n + 100, "{shape}: {n}: {work}");
            if let Some((last_n, last_work)) = previous {
                assert!(
                    (work - last_work) <= 40 * (n - last_n),
                    "{shape}: {n}: {work}"
                );
            }
            previous = Some((n, work));
            let request = suggest::prepare_request(
                &snapshot,
                &mut inputs,
                &[report.candidates[0].id.clone()],
                &snapshot.revision,
            )
            .unwrap();
            let crate::ai::edit::Operation::ReplaceBody { body, .. } = &request.operations[0]
            else {
                panic!("replacement required")
            };
            let joins = if shape == "arguments" { 2 * n + 2 } else { 2 };
            assert_eq!(body.matches(".join()").count(), joins);
            assert_eq!(body.matches("spawn ").count(), joins);
            eprintln!(
                "join evidence shape={shape} size={n} expressions={} summary_edges={} generated_joins={joins}",
                report.work.expressions, report.work.summary_edges
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_callable_capture_reads_and_output_scale_linearly() {
    let path = std::env::temp_dir().join(format!(
        "willow-callable-ownership-{}.wi",
        std::process::id()
    ));
    for n in [8_usize, 32, 128] {
        let statements = (0..n)
            .map(|i| format!("let v{i}=run{}(|x:i64| x & mask,{i});", i / 32))
            .collect::<String>();
        // Keep each resolved target set within the compiler's bounded domain
        // while increasing both callable bodies and environment reads.
        let runners = (0..n.div_ceil(32))
            .map(|i| format!("fn run{i}(f:fn(i64)->i64,x:i64)->i64{{return f(x);}}"))
            .collect::<String>();
        let source = format!("{runners} fn subject(mask:i64){{{statements}}} fn main(){{}}");
        std::fs::write(&path, source).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let function = snapshot
            .functions
            .iter()
            .find(|f| f.name == "subject")
            .unwrap();
        let body = &inputs.bodies[&function.id];
        let reads: usize = body
            .operations
            .iter()
            .map(|op| op.value.footprint.reads.len())
            .sum();
        assert_eq!(
            reads, n,
            "one compiler-resolved environment read per lambda"
        );
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(report.total, n - 1);
        assert_eq!(report.eligible, n - 1);
        assert!(report.work.expressions <= 12 * n + 20);
        assert!(report.work.summary_edges <= 20 * n + 40);
        let ids: Vec<_> = report
            .candidates
            .iter()
            .step_by(2)
            .map(|c| c.id.clone())
            .collect();
        let request =
            suggest::prepare_request(&snapshot, &mut inputs, &ids, &snapshot.revision).unwrap();
        let crate::ai::edit::Operation::ReplaceBody { body, .. } = &request.operations[0] else {
            panic!("replacement required")
        };
        assert_eq!(body.matches("|x:i64| x & mask").count(), n);
        assert_eq!(body.matches("spawn ").count(), n);
        assert_eq!(body.matches(".join()").count(), n);
        eprintln!(
            "callable captures n={n} environment_reads={reads} expressions={} summary_edges={} generated_starts={n}",
            report.work.expressions, report.work.summary_edges
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_callable_target_budget_stays_closed() {
    let path = std::env::temp_dir().join(format!(
        "willow-callable-target-budget-{}.wi",
        std::process::id()
    ));
    let statements = (0..128)
        .map(|i| format!("let v{i}=run(|x:i64| x & mask,{i});"))
        .collect::<String>();
    let source = format!(
        "fn run(f:fn(i64)->i64,x:i64)->i64{{return f(x);}} fn subject(mask:i64){{{statements}}} fn main(){{}}"
    );
    std::fs::write(&path, source).unwrap();
    let (snapshot, mut inputs) =
        CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .suggest_parallel_with_emitter(&mut HumanEmitter)
            .unwrap();
    let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
    assert_eq!(report.total, 127);
    assert_eq!(report.eligible, 0);
    assert!(report.candidates.iter().all(|c| {
        !c.edit_available
            && c.obligations
                .iter()
                .any(|o| o.detail == "dispatch.incomplete")
    }));
    let id = report.candidates[0].id.clone();
    assert!(suggest::prepare_request(&snapshot, &mut inputs, &[id], &snapshot.revision).is_err());
    std::fs::remove_file(path).unwrap();
}
