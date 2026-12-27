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
        assert_eq!(cold.total, n);
        assert_eq!(cold.eligible, n);
        assert_eq!(cold.work.call_resolutions, 2 * n);
        assert_eq!(cold.work.access_visits, 3 * n - 2);
        eprintln!(
            "suggest statements={n} pairs={} call_resolutions={} access_visits={}",
            cold.total, cold.work.call_resolutions, cold.work.access_visits
        );
        let ids: Vec<_> = cold
            .candidates
            .iter()
            .filter(|c| c.spans.len() == 2)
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
        assert_eq!(report.total, n);
        assert_eq!(report.eligible, n);
        assert!(report.work.expressions <= 12 * n + 20);
        assert!(report.work.summary_edges <= 20 * n + 40);
        let ids: Vec<_> = report
            .candidates
            .iter()
            .filter(|c| c.spans.len() == 2)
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

#[test]
fn suggestions_private_region_scaling_and_cost_order() {
    let path =
        std::env::temp_dir().join(format!("willow-private-regions-{}.wi", std::process::id()));
    let analyze = |source: &str| {
        std::fs::write(&path, source).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        suggest::query(&snapshot, &mut inputs, None).unwrap()
    };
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
            let report = analyze(&source);
            assert_eq!(
                report.eligible,
                if shape == "adjacent" { n - 1 } else { 1 },
                "{shape} n={n}"
            );
            assert!(report.work.candidate_pairs <= 3 * n + 8);
            assert!(report.work.footprint_instantiations <= 12 * n + 24);
            assert!(report.work.region_access_visits <= 16 * n + 24);
            eprintln!(
                "region shape={shape} n={n} pairs={} instantiations={} accesses={} summary_edges={}",
                report.work.candidate_pairs,
                report.work.footprint_instantiations,
                report.work.region_access_visits,
                report.work.summary_edges
            );
        }
    }
    let body = (0..128)
        .map(|i| {
            let input = if i == 0 {
                "x".to_owned()
            } else {
                format!("v{}", i - 1)
            };
            format!("let v{i}={input}*{input};")
        })
        .collect::<String>();
    let report = analyze(&format!(
        "fn small(x:f64)->f64{{return x;}} fn heavy(x:f64)->f64{{{body}return v127;}} fn light(x:f64)->f64{{let a=small(x);let b=small(x+0.5);return a+b;}} fn large(x:f64)->f64{{let a=heavy(x);let b=heavy(x+0.5);return a+b;}} fn main(){{}}"
    ));
    assert_eq!(report.eligible, 2);
    assert!(report.candidates[0].selector.ends_with("large"));
    assert_eq!(report.candidates[0].profitability, "LIKELY_BENEFICIAL");
    assert_eq!(report.candidates[1].profitability, "LIKELY_NOT_BENEFICIAL");
    assert!(report.candidates[0].estimated_work > report.candidates[1].estimated_work);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_branch_and_declared_loan_work_scales() {
    let path = std::env::temp_dir().join(format!(
        "willow-branch-loan-scaling-{}.wi",
        std::process::id()
    ));
    for shape in ["nested", "wide", "loans"] {
        for n in [8_usize, 32, 128] {
            let source = if shape == "loans" {
                let bindings = (0..n)
                    .map(|i| format!("let mut x{i}=0;"))
                    .collect::<String>();
                let calls = (0..n)
                    .map(|i| format!("nop(&mut x{i});"))
                    .collect::<String>();
                format!("fn nop(x:&mut i64){{}} fn subject(){{{bindings}{calls}}} fn main(){{}}")
            } else {
                let branches = if shape == "nested" {
                    format!("{}c=7;{}", "if flag{".repeat(n), "}else{c=8;}".repeat(n))
                } else {
                    "if flag{c=7;}else{c=8;}".repeat(n)
                };
                format!(
                    "fn put(c:&mut i64,flag:bool){{{branches}}} fn subject(){{let mut a=1;let mut b=2;put(&mut a,true);put(&mut b,false);}} fn main(){{}}"
                )
            };
            std::fs::write(&path, source).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(
                report.eligible,
                if shape == "loans" { n - 1 } else { 1 },
                "{shape} n={n}"
            );
            assert!(
                report.work.statements - report.work.scoped_statements <= 3 * n + 8,
                "{shape} n={n}"
            );
            assert!(report.work.scoped_statements <= 3 * n, "{shape} n={n}");
            assert!(
                report.work.expressions - report.work.scoped_expressions <= 8 * n + 16,
                "{shape} n={n}"
            );
            assert!(report.work.scoped_expressions <= 8 * n, "{shape} n={n}");
            assert!(report.work.candidate_pairs <= 2 * n + 4, "{shape} n={n}");
            assert!(
                report.work.region_access_visits <= 12 * n + 24,
                "{shape} n={n}"
            );
            eprintln!(
                "review shape={shape} n={n} statements={} expressions={} pairs={} instantiations={} accesses={}",
                report.work.statements,
                report.work.expressions,
                report.work.candidate_pairs,
                report.work.footprint_instantiations,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_conditional_boundaries_and_budget() {
    let path = std::env::temp_dir().join(format!(
        "willow-conditional-boundaries-{}.wi",
        std::process::id()
    ));
    for (source, eligible, budget) in [
        ("fn id(x:i64)->i64{return x;} fn subject(flag:bool){id(1);if flag{id(2);id(3);}id(4);id(5);} fn main(){}".to_owned(), 2, false),
        (format!("fn put(c:&mut i64,flag:bool){{if flag{{{}}}}} fn subject(){{let mut a=1;let mut b=2;put(&mut a,true);put(&mut b,false);}} fn main(){{}}", "c=7;".repeat(OP_LIMIT+1)), 0, true),
    ] {
        std::fs::write(&path, &source).unwrap();
        let (snapshot, mut inputs) = CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .suggest_parallel_with_emitter(&mut HumanEmitter).unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(report.eligible, eligible);
        assert_eq!(report.total, if budget { 1 } else { 2 });
        let candidate = &report.candidates[0];
        if budget {
            assert!(candidate.obligations.iter().any(|o| o.reason_code == "ANALYSIS_LIMIT"));
            assert!(report.work.statements - report.work.scoped_statements <= OP_LIMIT + 8);
            // Entry capture and loop-event indexing each have an independent cap.
            assert!(report.work.scoped_statements <= 2 * OP_LIMIT);
        } else {
            assert_eq!(&source[candidate.spans[0].start..candidate.spans[0].end], "id(2);");
            let outer = &report.candidates[1];
            assert_eq!(&source[outer.spans[0].start..outer.spans[0].end], "id(4);");
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_argument_access_phase_work_scales() {
    let path =
        std::env::temp_dir().join(format!("willow-argument-phases-{}.wi", std::process::id()));
    for shape in ["arguments", "adjacent"] {
        for n in [8_usize, 32, 128] {
            let definitions = "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;}";
            let body = if shape == "arguments" {
                let declarations = (0..n)
                    .map(|i| format!("let mut x{i}=1;"))
                    .collect::<String>();
                let reads = (0..n)
                    .map(|i| format!("get(&x{i})"))
                    .collect::<Vec<_>>()
                    .join(" & ");
                format!("{declarations}id({reads});set(&mut x0);")
            } else {
                format!("let mut x=1;{}", "id(get(&x));set(&mut x);".repeat(n))
            };
            std::fs::write(
                &path,
                format!("{definitions} fn subject(){{{body}}} fn main(){{}}"),
            )
            .unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(report.eligible, if shape == "arguments" { 1 } else { n });
            assert!(report.work.candidate_pairs <= 2 * n + 4);
            assert!(report.work.expressions <= 8 * n + 16);
            assert!(report.work.footprint_instantiations <= 8 * n + 16);
            assert!(report.work.region_access_visits <= 24 * n + 24);
            eprintln!(
                "phase shape={shape} n={n} expressions={} windows={} instantiations={} accesses={}",
                report.work.expressions,
                report.work.candidate_pairs,
                report.work.footprint_instantiations,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_generic_and_field_work_scales() {
    let path = std::env::temp_dir().join(format!("willow-field-regions-{}.wi", std::process::id()));
    for shape in ["siblings", "wide", "generic"] {
        for n in [8_usize, 32, 128] {
            let source = if shape == "generic" {
                let declarations = (0..n)
                    .map(|i| format!("let x{i}=new Cell<i64>(0);"))
                    .collect::<String>();
                let calls = (0..n).map(|i| format!("x{i}.put();")).collect::<String>();
                format!(
                    "class Cell<T>{{pub value:T;pub fn put(&mut self) where T:i64{{self.value=7;}}}} fn subject(){{{declarations}{calls}}} fn main(){{}}"
                )
            } else {
                let fields = (0..n)
                    .map(|i| format!("pub field{i}:i64;"))
                    .collect::<String>();
                let arguments = vec!["0"; n].join(",");
                if shape == "siblings" {
                    let calls = (0..n)
                        .map(|i| format!("set(&mut x.field{i});"))
                        .collect::<String>();
                    format!(
                        "class Wide{{{fields}}} fn set(x:&mut i64){{x=7;}} fn subject(){{let x=new Wide({arguments});{calls}}} fn main(){{}}"
                    )
                } else {
                    let writes = (0..n)
                        .map(|i| format!("self.field{i}=7;"))
                        .collect::<String>();
                    format!(
                        "class Wide{{{fields}pub fn put(&mut self){{{writes}}}}} fn subject(){{let a=new Wide({arguments});let b=new Wide({arguments});a.put();b.put();}} fn main(){{}}"
                    )
                }
            };
            std::fs::write(&path, source).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(
                report.eligible,
                if shape == "wide" { 1 } else { n - 1 },
                "{shape} n={n}"
            );
            assert!(report.work.candidate_pairs <= 2 * n + 4);
            assert!(report.work.expressions <= 8 * n + 16);
            // Mutable receivers add receiver reads to the field-write footprint.
            assert!(report.work.footprint_instantiations <= 16 * n + 32);
            assert!(report.work.region_access_visits <= 24 * n + 24);
            eprintln!(
                "field shape={shape} n={n} expressions={} windows={} instantiations={} accesses={}",
                report.work.expressions,
                report.work.candidate_pairs,
                report.work.footprint_instantiations,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_storage_slot_and_assignment_work_scales() {
    let path =
        std::env::temp_dir().join(format!("willow-storage-versions-{}.wi", std::process::id()));
    for shape in ["slots", "versions"] {
        for n in [8_usize, 32, 128] {
            let source = if shape == "slots" {
                let declarations = (0..n)
                    .map(|i| format!("let mut x{i}=\"a\";"))
                    .collect::<String>();
                let calls = (0..n)
                    .map(|i| format!("set(&mut x{i});"))
                    .collect::<String>();
                format!(
                    "fn set(x:&mut String){{x=\"ok\";}} fn subject(){{{declarations}{calls}}} fn main(){{}}"
                )
            } else {
                let versions = (0..n)
                    .map(|i| format!("let old{i}=a;a=new Cell(0);old{i}.put();a.put();"))
                    .collect::<String>();
                format!(
                    "class Cell{{pub value:i64;pub fn put(&mut self){{self.value=7;}}}} fn subject(){{let mut a=new Cell(0);{versions}}} fn main(){{}}"
                )
            };
            std::fs::write(&path, source).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(
                report.eligible,
                if shape == "slots" { n - 1 } else { n },
                "{shape} n={n}"
            );
            assert!(report.work.candidate_pairs <= 4 * n + 4);
            assert!(report.work.expressions <= 10 * n + 16);
            // Mutable receivers add receiver reads to the field-write footprint.
            assert!(report.work.footprint_instantiations <= 16 * n + 32);
            assert!(report.work.region_access_visits <= 24 * n + 24);
            eprintln!(
                "storage shape={shape} n={n} expressions={} windows={} instantiations={} accesses={}",
                report.work.expressions,
                report.work.candidate_pairs,
                report.work.footprint_instantiations,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_constructor_work_scales() {
    let path = std::env::temp_dir().join(format!(
        "willow-constructor-regions-{}.wi",
        std::process::id()
    ));
    for shape in ["allocations", "chain", "fanout"] {
        for n in [8_usize, 32, 128] {
            let helpers = if shape == "chain" {
                (0..n)
                    .map(|i| {
                        if i + 1 == n {
                            format!("fn helper{i}(c:&mut i64){{c=2;}}")
                        } else {
                            format!("fn helper{i}(c:&mut i64){{helper{}(&mut c);}}", i + 1)
                        }
                    })
                    .collect::<String>()
            } else {
                "fn helper0(c:&mut i64){c=2;}".to_owned()
            };
            let init = if shape == "fanout" {
                "helper0(&mut self.value);".repeat(n)
            } else {
                "helper0(&mut self.value);".to_owned()
            };
            let count = if shape == "allocations" { n } else { 2 };
            let declarations = (0..count)
                .map(|i| format!("let x{i}=new Cell(0);"))
                .collect::<String>();
            let calls = (0..count)
                .map(|i| format!("x{i}.put();"))
                .collect::<String>();
            let source = format!(
                "class Cell{{pub value:i64;pub fn put(&mut self){{self.value=7;}}pub init(self,n:i64){{self.value=n;{init}}}}} {helpers} fn subject(){{{declarations}{calls}}} fn main(){{}}"
            );
            std::fs::write(&path, source).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let selected = snapshot
                .functions
                .iter()
                .filter(|f| f.name == "subject")
                .map(|f| f.id.clone())
                .collect();
            let report = suggest::query(&snapshot, &mut inputs, Some(&selected)).unwrap();
            assert_eq!(report.eligible, count - 1, "{shape} n={n}");
            assert!(report.work.candidate_pairs <= 4 * n + 16);
            assert!(report.work.expressions <= 16 * n + 48);
            assert!(report.work.footprint_instantiations <= 16 * n + 48);
            assert!(report.work.region_access_visits <= 32 * n + 48);
            eprintln!(
                "constructors shape={shape} n={n} expressions={} windows={} instantiations={} accesses={}",
                report.work.expressions,
                report.work.candidate_pairs,
                report.work.footprint_instantiations,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_argument_snapshot_work_scales() {
    let path =
        std::env::temp_dir().join(format!("willow-argument-values-{}.wi", std::process::id()));
    for shape in ["arguments", "versions", "loans"] {
        for n in [8_usize, 32, 128] {
            let body=match shape {
                "arguments"=>format!("let mut a=new Cell(0);let mut b=new Cell(1);a.early({});b.put();",(0..n).map(|_|"b.replace(&mut a)").collect::<Vec<_>>().join(" & ")),
                "versions"=>(0..n).map(|i|format!("let mut a{i}=new Cell(0);let mut b{i}=new Cell(1);a{i}.early(b{i}.replace(&mut a{i}));b{i}.put();")).collect(),
                _=>(0..n).map(|i|format!("let mut a{i}=new Cell(0);hold(&mut a{i});let v{i}=id(a{i}.value);")).collect(),
            };
            std::fs::write(&path,format!("class Cell{{pub value:i64;pub fn replace(&mut self,x:&mut Cell)->i64{{x=self;return 0;}}pub fn early(&mut self,n:i64){{self.value=8;}}pub fn put(&mut self){{self.value=7;}}}} fn hold(x:&mut Cell){{}} fn id(n:i64)->i64{{return n;}} fn subject(){{{body}}} fn main(){{}}" )).unwrap();
            capture::ARGUMENT_SNAPSHOTS.with(|n| n.set(0));
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            let arguments = capture::ARGUMENT_SNAPSHOTS.with(std::cell::Cell::get);
            assert_eq!(
                report.eligible,
                match shape {
                    "arguments" => 1,
                    "versions" => n,
                    _ => 0,
                }
            );
            assert!(arguments <= 8 * n + 16, "{arguments}");
            assert!(report.work.expressions <= 18 * n + 32);
            assert!(report.work.candidate_pairs <= 4 * n + 4);
            assert!(report.work.region_access_visits <= 36 * n + 32);
            eprintln!(
                "argument shape={shape} n={n} snapshots={arguments} expressions={} windows={} accesses={}",
                report.work.expressions,
                report.work.candidate_pairs,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_sparse_root_invalidation_work_scales() {
    let path = std::env::temp_dir().join(format!("willow-sparse-roots-{}.wi", std::process::id()));
    for shape in ["storage", "capture"] {
        for n in [8_usize, 32, 128] {
            for m in [8_usize, 32, 128] {
                let mut body = String::from(if shape == "storage" {
                    "let values=[[1]];"
                } else {
                    "let uncertain=opaque();"
                });
                for i in 0..n {
                    body.push_str(&format!("let initial{i}=new Cell(0);"));
                }
                body.push_str(if shape == "storage" {
                    "values[0];"
                } else {
                    "let capture_initial=||uncertain.value;"
                });
                for i in 0..m {
                    body.push_str(&format!("let next{i}=new Cell(0);"));
                    if shape == "storage" {
                        body.push_str("values[0];");
                    } else {
                        body.push_str(&format!(
                            "let uncertain{i}=uncertain;let capture{i}=||uncertain{i}.value;"
                        ));
                    }
                }
                body.push_str("let left=new Cell(1);let right=new Cell(2);left.put();right.put();");
                let source = format!(
                    "class Cell{{pub value:i64;pub fn put(&mut self){{self.value=7;}}}} fn opaque()->Cell{{return new Cell(0);}} fn subject(){{{body}}} fn invalidated_alias(){{let values=[[1]];let a=new Cell(1);let alias=a;values[0];a.put();alias.put();}} fn main(){{}}"
                );
                std::fs::write(&path, source).unwrap();
                capture::ROOT_INVALIDATIONS.with(|counts| counts.set((0, 0)));
                let (snapshot, mut inputs) = CompilerSession::new(
                    path.to_str().unwrap(),
                    "",
                    &CompilerOptions::debug(),
                    None,
                )
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
                let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
                let (invalidations, entries) =
                    capture::ROOT_INVALIDATIONS.with(std::cell::Cell::get);
                assert_eq!(report.eligible, 1, "{shape} n={n} m={m}");
                let alias = report
                    .candidates
                    .iter()
                    .find(|c| c.selector.ends_with("invalidated_alias"))
                    .expect("invalidated alias candidate");
                assert_ne!(alias.eligibility, suggest::Eligibility::Eligible);
                assert!(
                    alias
                        .obligations
                        .iter()
                        .any(|o| o.reason_code == "ALIAS_UNKNOWN")
                );
                assert!(report.work.candidate_pairs <= 5 * (n + m) + 32);
                assert!(
                    entries <= 4 * (n + m) + 32,
                    "{shape} n={n} m={m}: entries={entries}"
                );
                eprintln!(
                    "sparse-root shape={shape} n={n} m={m} invalidations={invalidations} entries={entries} windows={}",
                    report.work.candidate_pairs
                );
            }
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_structured_loop_work_scales_without_unrolling() {
    let path = std::env::temp_dir().join(format!("willow-loop-effects-{}.wi", std::process::id()));
    for shape in ["nested", "wide", "branches"] {
        let mut previous = None;
        for n in [8_usize, 32, 128] {
            let body = match shape {
                "nested" => format!("{}c=7;{}", "for i in 0..8{".repeat(n), "}".repeat(n)),
                "wide" => "for i in 0..8{c=i;}".repeat(n),
                _ => format!(
                    "{}c=7;{}",
                    "for i in 0..8{if i>0{".repeat(n),
                    "}else{c=8;}}".repeat(n)
                ),
            };
            std::fs::write(&path, format!("fn put(c:&mut i64){{{body}}} fn subject(){{let mut a=1;let mut b=2;put(&mut a);put(&mut b);}} fn main(){{}}")).unwrap();
            let (snapshot, mut inputs) =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .suggest_parallel_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
            assert_eq!(report.eligible, 1, "{shape} {n}");
            let counts = (report.work.statements, report.work.expressions);
            if let Some((last_n, last_counts)) = previous {
                let (last_s, last_e): (usize, usize) = last_counts;
                assert!(
                    counts.0 - last_s <= 12 * (n - last_n),
                    "{shape}: {counts:?}"
                );
                assert!(
                    counts.1 - last_e <= 40 * (n - last_n),
                    "{shape}: {counts:?}"
                );
            }
            assert!(report.work.footprint_instantiations <= 8 * n + 32);
            assert!(report.work.region_access_visits <= 16 * n + 48);
            previous = Some((n, counts));
            eprintln!(
                "structured shape={shape} size={n} statements={} expressions={} footprints={} accesses={}",
                counts.0,
                counts.1,
                report.work.footprint_instantiations,
                report.work.region_access_visits
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "Keep the named estimator perspective table together"
)]
fn parallel_benefit_estimation_perspectives() {
    let path = std::env::temp_dir().join(format!(
        "willow-benefit-perspectives-{}.wi",
        std::process::id()
    ));
    let cases = [
        (
            "tiny",
            "fn f(n:i64)->i64{return n;}",
            "f(1)",
            "f(2)",
            "LIKELY_NOT_BENEFICIAL",
        ),
        (
            "large_range",
            "fn f(n:i64)->i64{let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(1000000)",
            "f(1000000)",
            "LIKELY_BENEFICIAL",
        ),
        (
            "empty_range",
            "fn f(n:i64)->i64{let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(0)",
            "f(0)",
            "LIKELY_NOT_BENEFICIAL",
        ),
        (
            "reversed_range",
            "fn f(n:i64)->i64{let mut s=0;for i in 5..n{s=s+i;}return s;}",
            "f(2)",
            "f(-1)",
            "LIKELY_NOT_BENEFICIAL",
        ),
        (
            "unknown_range",
            "fn f(n:i64)->i64{let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(x)",
            "f(x)",
            "UNKNOWN",
        ),
        (
            "nested_range",
            "fn f(n:i64)->i64{let mut s=0;for i in 0..n{for j in 0..n{s=s+j;}}return s;}",
            "f(100)",
            "f(100)",
            "LIKELY_BENEFICIAL",
        ),
        (
            "dependent_range",
            "fn f(n:i64)->i64{let mut s=0;for i in 0..n{for j in 0..i{s=s+j;}}return s;}",
            "f(100)",
            "f(100)",
            "UNKNOWN",
        ),
        (
            "fibonacci",
            "fn f(n:i64)->i64{if n<=1{return n;}return f(n-1)+f(n-2);}",
            "f(30)",
            "f(30)",
            "LIKELY_BENEFICIAL",
        ),
        (
            "base_case",
            "fn f(n:i64)->i64{if n<=1{return n;}return f(n-1)+f(n-2);}",
            "f(0)",
            "f(1)",
            "LIKELY_NOT_BENEFICIAL",
        ),
        (
            "unknown_recursion",
            "fn f(n:i64)->i64{if n<=1{return n;}return f(n-1)+f(n-2);}",
            "f(x)",
            "f(x)",
            "UNKNOWN",
        ),
        (
            "cycle",
            "fn f(n:i64)->i64{return f(n);}",
            "f(1)",
            "f(1)",
            "UNKNOWN",
        ),
        (
            "mutual_cycle",
            "fn f(n:i64)->i64{return g(n);}fn g(n:i64)->i64{return f(n);}",
            "f(1)",
            "f(1)",
            "UNKNOWN",
        ),
        (
            "growing_recursion",
            "fn f(n:i64)->i64{return f(n+1);}",
            "f(1)",
            "f(1)",
            "UNKNOWN",
        ),
        (
            "branch_selected",
            "fn f(n:i64)->i64{if n==0{return 0;}let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(1000)",
            "f(1000)",
            "LIKELY_BENEFICIAL",
        ),
        (
            "branch_skipped",
            "fn f(n:i64)->i64{if n==0{return 0;}let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(0)",
            "f(0)",
            "LIKELY_NOT_BENEFICIAL",
        ),
        (
            "unknown_branch",
            "fn f(n:i64)->i64{if n>0{return 0;}return 1;}",
            "f(x)",
            "f(x)",
            "UNKNOWN",
        ),
        (
            "unbalanced",
            "fn f(n:i64)->i64{let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(1000000)",
            "f(0)",
            "UNKNOWN",
        ),
        (
            "argument_work",
            "fn f(n:i64)->i64{return n;}fn expensive(n:i64)->i64{let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(expensive(1000000))",
            "f(expensive(1000000))",
            "LIKELY_NOT_BENEFICIAL",
        ),
        (
            "bounded_helper",
            "fn f(n:i64)->i64{return g(n);}fn g(n:i64)->i64{let mut s=0;for i in 0..n{s=s+i;}return s;}",
            "f(1000)",
            "f(1000)",
            "LIKELY_BENEFICIAL",
        ),
        (
            "early_loop_exit",
            "fn f(n:i64)->i64{for i in 0..n{return i;}return 0;}",
            "f(1000)",
            "f(1000)",
            "UNKNOWN",
        ),
        (
            "break_loop",
            "fn f(n:i64)->i64{for i in 0..n{break;}return 0;}",
            "f(1000)",
            "f(1000)",
            "UNKNOWN",
        ),
        (
            "while_unknown",
            "fn f(n:i64)->i64{let mut i=0;while i<n{i=i+1;}return i;}",
            "f(1000)",
            "f(1000)",
            "UNKNOWN",
        ),
        (
            "immutable_local",
            "fn f(n:i64)->i64{let end=n+1;let mut s=0;for i in 0..end{s=s+i;}return s;}",
            "f(1000)",
            "f(1000)",
            "LIKELY_BENEFICIAL",
        ),
        (
            "mutable_bound",
            "fn f(n:i64)->i64{let mut end=n;end=0;let mut s=0;for i in 0..end{s=s+i;}return s;}",
            "f(1000)",
            "f(1000)",
            "UNKNOWN",
        ),
        (
            "overflow_bound",
            "fn f(n:i64)->i64{let end=n+1;let mut s=0;for i in 0..end{s=s+i;}return s;}",
            "f(9223372036854775807)",
            "f(9223372036854775807)",
            "UNKNOWN",
        ),
        (
            "short_circuit",
            "fn f(n:i64)->bool{return false && g(n);}fn g(n:i64)->bool{let mut s=0;for i in 0..n{s=s+i;}return s>0;}",
            "f(1000000)",
            "f(1000000)",
            "LIKELY_NOT_BENEFICIAL",
        ),
    ];
    for (name, definitions, a, b, expected) in cases {
        std::fs::write(
            &path,
            format!("{definitions} fn subject(x:i64){{let a={a};let b={b};}} fn main(){{}}"),
        )
        .unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        let candidate = report
            .candidates
            .iter()
            .find(|c| c.selector == "subject")
            .unwrap();
        assert_eq!(
            candidate.profitability, expected,
            "{name}: {:?}",
            candidate.estimated_work
        );
        let query = inputs.report(&snapshot, &candidate.function, true).unwrap();
        let opportunity = &query.extended.unwrap().opportunities[0];
        assert_eq!(opportunity.profitability, candidate.profitability, "{name}");
        assert_eq!(
            opportunity.estimated_work, candidate.estimated_work,
            "{name}"
        );
        assert!(report.work.cost_states <= 4096, "{name}");
        eprintln!(
            "{name}: {expected} work={:?} states={} steps={}",
            candidate.estimated_work, report.work.cost_states, report.work.cost_steps
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn parallel_benefit_scaling_reuses_specializations() {
    let path =
        std::env::temp_dir().join(format!("willow-benefit-scaling-{}.wi", std::process::id()));
    for n in [8, 32, 128] {
        let calls = (0..n)
            .map(|i| format!("let v{i}=fib(30);"))
            .collect::<String>();
        std::fs::write(&path,format!("fn fib(n:i64)->i64{{if n<=1{{return n;}}return fib(n-1)+fib(n-2);}} fn subject(){{{calls}}} fn main(){{}}")).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        assert_eq!(report.total, n);
        assert!(
            report
                .candidates
                .iter()
                .all(|c| c.profitability == "LIKELY_BENEFICIAL")
        );
        // 31 integer arguments plus one unknown-argument specialization.
        assert_eq!(report.work.cost_states, 32);
        assert!(report.work.cost_nodes <= 4 * n + 40);
        assert!(report.work.cost_steps <= 4 * n + 1200);
        eprintln!(
            "calls={n} cost_nodes={} cost_states={} cost_steps={}",
            report.work.cost_nodes, report.work.cost_states, report.work.cost_steps
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn parallel_benefit_trip_and_recursion_scaling() {
    let path = std::env::temp_dir().join(format!("willow-benefit-trips-{}.wi", std::process::id()));
    let mut loop_steps = None;
    for (shape, n) in [
        ("loop", 100),
        ("loop", 10000),
        ("loop", 1000000),
        ("recursion", 8),
        ("recursion", 16),
        ("recursion", 30),
    ] {
        let body = if shape == "loop" {
            "let mut s=0;for i in 0..n{s=s+i;}return s;"
        } else {
            "if n<=1{return n;}return f(n-1)+f(n-2);"
        };
        std::fs::write(&path,format!("fn f(n:i64)->i64{{{body}}} fn subject(){{let a=f({n});let b=f({n});}} fn main(){{}}")).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        let candidate = &report.candidates[0];
        assert_eq!(candidate.profitability, "LIKELY_BENEFICIAL");
        let work = candidate.estimated_work.unwrap();
        if shape == "loop" {
            assert_eq!(work, 2 * (4 * n + 4));
            if let Some(steps) = loop_steps {
                assert_eq!(report.work.cost_steps, steps);
            }
            loop_steps = Some(report.work.cost_steps);
            assert_eq!(report.work.cost_states, 1);
        } else {
            assert_eq!(report.work.cost_states, n + 2);
            assert!(report.work.cost_steps <= 16 * n + 32);
        }
        eprintln!(
            "{shape} input={n} estimated_work={work} states={} steps={}",
            report.work.cost_states, report.work.cost_steps
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_human_hidden_unknown_and_mixed_limits() {
    let path = std::env::temp_dir().join(format!("willow-human-flags-{}.wi", std::process::id()));
    std::fs::write(
        &path,
        "fn id(x:i64)->i64{return x;} fn main(){let a=id(1);let b=id(2);}",
    )
    .unwrap();
    let (snapshot, mut inputs) =
        CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .suggest_parallel_with_emitter(&mut HumanEmitter)
            .unwrap();
    let mut report = suggest::query(&snapshot, &mut inputs, None).unwrap();
    let base = report.candidates[0].clone();
    for mixed in [false, true] {
        for all in [false, true] {
            for unknown in [false, true] {
                for explain in [false, true] {
                    report.candidates = (0..60)
                        .map(|i| {
                            let mut c = base.clone();
                            c.eligibility = if mixed && i % 2 == 0 {
                                suggest::Eligibility::Blocked
                            } else {
                                suggest::Eligibility::Unknown
                            };
                            c.edit_available = false;
                            c
                        })
                        .collect();
                    report.total = 60;
                    let flags = report.present(all, unknown, explain);
                    assert!(!all || !flags.contains(&"--all"));
                    assert!(!unknown || !flags.contains(&"--include-unknown"));
                    assert!(!explain || !flags.contains(&"--explain"));
                    assert_eq!(report.truncated, report.shown < 60);
                    assert_eq!(flags.is_empty(), !report.truncated);
                    assert_eq!(flags.contains(&"--explain"), mixed && !explain);
                    assert_eq!(
                        flags.contains(&"--include-unknown"),
                        !mixed && !unknown && !explain
                    );
                    assert_eq!(
                        flags.contains(&"--all"),
                        !all && (explain || !mixed && unknown)
                    );
                }
            }
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_human_reference_evidence_scales_with_accesses() {
    let path = std::env::temp_dir().join(format!(
        "willow-human-reference-scaling-{}.wi",
        std::process::id()
    ));
    for n in [8, 32, 128] {
        let body = (0..n)
            .map(|i| format!("bump(&mut xs);let n{i}=size(xs);"))
            .collect::<String>();
        std::fs::write(&path, format!("import std::collections::Array;fn bump(xs:&mut Array<i64>){{xs.push(1);}}fn size(xs:Array<i64>)->i64{{return xs.len();}}fn main(){{let mut xs=[1];{body}}}")).unwrap();
        let (snapshot, mut inputs) =
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                .suggest_parallel_with_emitter(&mut HumanEmitter)
                .unwrap();
        let report = suggest::query(&snapshot, &mut inputs, None).unwrap();
        let evidence = report
            .candidates
            .iter()
            .filter(|c| {
                c.obligations
                    .iter()
                    .any(|o| o.detail == "data.mutable-reference")
            })
            .count();
        assert_eq!(evidence, n);
        assert!(report.work.candidate_pairs <= 2 * n + 4);
        assert!(report.work.access_visits <= 8 * n + 8);
        let stored = inputs
            .bodies
            .values()
            .flat_map(|body| &body.operations)
            .map(|op| op.reference_writes.len())
            .sum::<usize>();
        assert_eq!(stored, n);
        eprintln!(
            "human reference n={n} evidence={evidence} stored={stored} pairs={} access_visits={}",
            report.work.candidate_pairs, report.work.access_visits
        );
    }
    std::fs::remove_file(path).unwrap();
}
