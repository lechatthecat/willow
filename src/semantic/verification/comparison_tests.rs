use super::*;
fn parse(s: &str) -> Program {
    let (p, e) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(s).tokenize().unwrap()).parse();
    assert!(e.is_empty(), "{e:?}");
    p
}
fn options() -> Options {
    Options {
        artifacts: None,
        ..Default::default()
    }
}
fn snapshot(s: &str) -> Snapshot {
    capture(parse(s), &options(), &mut ProofCache::default())
}
fn result(a: &str, b: &str) -> Json {
    compare(&snapshot(a), &snapshot(b), &options())
}
fn function(pre: &str, post: &str, body: &str) -> String {
    format!("@pure fn f(x:i64)->i64 {pre} {post} {{return {body};}}")
}
#[test]
fn contract_comparison_implication_perspectives() {
    for (name, ap, aq, bp, bq, want) in [
        (
            "same",
            "",
            "ensures result==x",
            "",
            "ensures result==x",
            "PROVEN",
        ),
        (
            "weaker post",
            "",
            "ensures result==x",
            "",
            "ensures result>=0",
            "NOT_PRESERVED",
        ),
        (
            "stronger pre",
            "requires x>=0",
            "",
            "requires x>=10",
            "",
            "NOT_PRESERVED",
        ),
        (
            "weaker pre",
            "requires x>=10",
            "",
            "requires x>=0",
            "",
            "PROVEN",
        ),
        (
            "stronger post",
            "",
            "ensures result>=0",
            "",
            "ensures result==0",
            "PROVEN",
        ),
        ("remove pre", "requires x>=0", "", "", "", "PROVEN"),
        ("add pre", "", "", "requires x>=0", "", "NOT_PRESERVED"),
        (
            "remove post",
            "",
            "ensures result==x",
            "",
            "",
            "NOT_PRESERVED",
        ),
        ("add post", "", "", "", "ensures result==x", "PROVEN"),
        (
            "old pre constrains post",
            "requires x>=0",
            "ensures result>=0",
            "requires x>=0",
            "ensures result==x",
            "PROVEN",
        ),
        (
            "pre div zero",
            "",
            "",
            "requires 1/x>0",
            "",
            "NOT_PRESERVED",
        ),
        (
            "pre overflow",
            "",
            "",
            "requires x+1>x",
            "",
            "NOT_PRESERVED",
        ),
        (
            "guarded pre division",
            "requires x!=0 && 1/x==0",
            "",
            "requires x!=0 && 1/x==0",
            "",
            "PROVEN",
        ),
        (
            "post domain",
            "",
            "",
            "",
            "ensures 1/result>0",
            "NOT_PRESERVED",
        ),
        (
            "guarded post domain",
            "",
            "ensures result!=0 && 1/result==0",
            "",
            "ensures result!=0 && 1/result==0",
            "PROVEN",
        ),
    ] {
        let r = result(&function(ap, aq, "x"), &function(bp, bq, "x"));
        assert_eq!(r["changes"][0]["contract_preserved"], want, "{name}: {r}");
    }
}
#[test]
fn contract_comparison_identity_purity_and_verification() {
    let base = function("", "ensures result>=0", "0");
    for (name, target, want) in [
        ("pure removal", base.replace("@pure ", ""), "NOT_PRESERVED"),
        ("rename", base.replace("fn f", "fn g"), "NOT_PRESERVED"),
        (
            "parameter rename",
            base.replace("x:i64", "y:i64"),
            "NOT_PRESERVED",
        ),
        (
            "type change",
            "@pure fn f(x:bool)->i64 ensures result>=0 {return 0;}".into(),
            "NOT_PRESERVED",
        ),
        (
            "weak contract body change",
            base.replace("return 0", "return 1"),
            "PROVEN",
        ),
        (
            "verified addition",
            base.replace("@pure", "@pure @verified"),
            "PROVEN",
        ),
    ] {
        let r = result(&base, &target);
        assert_eq!(r["changes"][0]["contract_preserved"], want, "{name}: {r}");
        assert_eq!(r["changes"][0]["behavior_equivalent"], "UNSUPPORTED");
    }
    let r = result(&base, &base.replace("@pure", "@pure @verified"));
    assert_eq!(r["changes"][0]["implementation_verified"], true);
    let r = result(&base.replace("@pure", "@pure @verified"), &base);
    assert_eq!(r["changes"][0]["verification"]["declaration_changed"], true);
    assert_eq!(r["changes"][0]["implementation_verified"], false);
}
#[test]
fn contract_comparison_normalization_dependencies_and_determinism() {
    let a = snapshot(
        "const LIMIT:i64=1; @pure fn f(x:i64)->i64 ensures (result>=LIMIT) {return LIMIT;}",
    );
    let b = snapshot(
        "const LIMIT:i64=2; @pure fn f(x:i64)->i64 ensures (result>=LIMIT) {return LIMIT;}",
    );
    assert_eq!(
        a.lock.functions["f"].contract,
        b.lock.functions["f"].contract
    );
    assert_ne!(
        a.lock.functions["f"].semantics,
        b.lock.functions["f"].semantics
    );
    let source = "@pure fn g(x:i64)->i64 {return x;} @pure fn f(x:i64)->i64 ensures result==x {return g(x);}";
    let a = snapshot(source);
    let b = snapshot(&source.replace("return x;", "return 0;"));
    assert_ne!(
        a.lock.functions["f"].semantics,
        b.lock.functions["f"].semantics
    );
    let spaced = snapshot(&format!("// comment\n\n{source}"));
    assert_eq!(a.lock, spaced.lock);
    assert_eq!(
        compare(&a, &a, &options()),
        compare(&spaced, &spaced, &options())
    );
}
#[test]
fn contract_comparison_unknown_is_not_preserved() {
    let a = snapshot(&function("", "", "x"));
    let r = compare(
        &a,
        &a,
        &Options {
            solver: "/missing/solver".into(),
            ..options()
        },
    );
    assert_eq!(r["changes"][0]["contract_preserved"], "UNKNOWN");
    let bad = snapshot("@pure fn f(x:i64)->i64 {println(x);return x;}");
    assert!(!bad.purity_losses.is_empty());
    assert_ne!(
        compare(&a, &bad, &options())["changes"][0]["contract_preserved"],
        "PROVEN"
    );
}
#[test]
fn contract_comparison_merkle_work_scales() {
    for n in [8, 16, 32] {
        for chain in [true, false] {
            let mut source = String::from("@pure fn g0(x:i64)->i64 {return x;}");
            for i in 1..n {
                source += &format!(
                    "@pure fn g{i}(x:i64)->i64 {{return g{}(x);}}",
                    if chain { i - 1 } else { 0 }
                );
            }
            let a = snapshot(&source);
            let comparison = compare(&a, &a, &options());
            assert_eq!(comparison["work"]["comparison_queries"], 4 * n);
            assert!(comparison["work"]["predicate_bytes"].as_u64().unwrap() < (n * 2000) as u64);
            eprintln!("comparison n={n} work={}", comparison["work"]);
            assert_eq!(a.dependency_edges, n - 1);
            assert!(a.canonical_bytes < n * 2000);
            eprintln!(
                "contract normalization shape={} n={n} edges={} bytes={}",
                if chain { "chain" } else { "fanout" },
                a.dependency_edges,
                a.canonical_bytes
            );
        }
    }
}
#[test]
fn contract_proof_cache_reuse_and_invalidation() {
    let _invocation = crate::semantic::verification::service::Scope::begin();
    let source = "@pure fn g(x:i64)->i64 {return x;} @pure @verified fn f(x:i64)->i64 ensures result==x {return g(x);}";
    let mut cache = ProofCache::default();
    let p = parse(source);
    let a = verify_cached(&p, &options(), false, &mut cache);
    assert_eq!(a.reports[0].status, Status::Proven);
    let b = verify_cached(&p, &options(), false, &mut cache);
    assert_eq!(b.reports[0].status, Status::Proven);
    assert_eq!(cache.hits, 1);
    let c = verify_cached(
        &parse(&source.replace("return x;", "return 0;")),
        &options(),
        false,
        &mut cache,
    );
    assert_eq!(c.reports[0].status, Status::Counterexample);
    assert_eq!(cache.hits, 1);
    let c = verify_cached(
        &p,
        &Options {
            resource_limit: 1,
            ..options()
        },
        false,
        &mut cache,
    );
    assert_eq!(c.reports[0].status, Status::Unknown);
    assert_eq!(cache.hits, 1);
    let c = verify_cached(
        &p,
        &Options {
            solver: "/missing/solver".into(),
            ..options()
        },
        false,
        &mut cache,
    );
    assert_eq!(c.reports[0].status, Status::Unknown);
    assert_eq!(cache.hits, 1);
    let c = verify_cached(&p, &options(), true, &mut cache);
    assert_eq!(c.reports[0].status, Status::Unknown);
    assert_eq!(cache.hits, 1);
    let changed = parse(&source.replace(
        "@pure fn g(x:i64)->i64",
        "@pure fn g(x:i64)->i64 requires x>0",
    ));
    let c = verify_cached(&changed, &options(), false, &mut cache);
    assert_ne!(c.reports[0].status, Status::Proven);
}

#[test]
fn contract_proof_cache_shared_graph_work_scales() {
    let _invocation = crate::semantic::verification::service::Scope::begin();
    for n in [8, 16, 32] {
        let mut source = String::from("@pure fn helper(x:i64)->i64 {return x;}");
        for i in 0..n {
            source += &format!(
                "@pure @verified fn f{i}(x:i64)->i64 ensures result==x {{return helper(x);}}"
            );
        }
        let p = parse(&source);
        let mut cache = ProofCache::default();
        let first = verify_cached(&p, &options(), false, &mut cache);
        assert!(first.reports.iter().all(|r| r.status == Status::Proven));
        assert_eq!(cache.misses, n);
        let second = verify_cached(&p, &options(), false, &mut cache);
        assert!(second.reports.iter().all(|r| r.status == Status::Proven));
        assert_eq!(cache.hits, n);
        assert_eq!(cache.misses, n);
        assert_eq!(
            second
                .smt
                .matches(&format!("(define-fun f{}_value ", symbol_name("helper")))
                .count(),
            1
        );
        eprintln!(
            "cache fanout n={n} misses={} hits={} bytes={}",
            cache.misses,
            cache.hits,
            second.smt.len()
        );
    }
}

#[test]
fn contract_comparison_invalid_budgets_and_impure_calls_fail_closed() {
    let a = snapshot(&function("", "", "x"));
    for o in [
        Options {
            timeout_ms: 0,
            ..options()
        },
        Options {
            resource_limit: 0,
            ..options()
        },
        Options {
            timeout_ms: 60001,
            ..options()
        },
    ] {
        assert_eq!(
            compare(&a, &a, &o)["changes"][0]["contract_preserved"],
            "UNKNOWN"
        );
    }
    let a = snapshot(
        "fn g(x:i64)->i64 {return x;} @pure fn f(x:i64)->i64 ensures result==g(x) {return x;}",
    );
    let c = compare(&a, &a, &options());
    assert_eq!(
        c["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["symbol"] == "f")
            .unwrap()["contract_preserved"],
        "UNKNOWN"
    );
}

#[test]
fn contract_comparison_body_identity_is_separate_from_specification_dependencies() {
    let a = snapshot(&function("", "ensures result>=0", "0"));
    let b = snapshot(&function("", "ensures result>=0", "1"));
    assert_eq!(a.lock, b.lock);
    let c = compare(&a, &b, &options());
    assert_eq!(c["changes"][0]["contract_preserved"], "PROVEN");
    assert_eq!(c["changes"][0]["proof_dependencies_changed"], false);
    assert_eq!(c["changes"][0]["semantic_identity_changed"], true);
}

#[test]
fn contract_comparison_opaque_helpers_share_only_unchanged_semantics() {
    for (helper, contracts) in [
        (
            "@pure @verified fn helper(x:i64)->bool {return x>=0;}",
            "requires helper(x) ensures result==x",
        ),
        (
            "@pure @verified fn helper(x:i64)->i64 ensures result>=0 {return 1;}",
            "requires helper(x)>0 ensures result==x",
        ),
        (
            "@pure @verified fn helper()->bool {return true;}",
            "requires helper() ensures result==x",
        ),
        (
            "@pure @verified fn helper(x:i64,y:i64)->bool {return x>=y;}",
            "requires helper(x,0) ensures result==x",
        ),
        (
            "@pure @verified fn helper(x:i64)->bool {return x>=0;} @pure fn wrapper(x:i64)->bool {return helper(x);}",
            "requires wrapper(x) ensures result==x",
        ),
        (
            "@pure @verified fn helper(x:i64)->bool {return x>=0;}",
            "requires helper(x) ensures helper(result) && result==x",
        ),
    ] {
        let source =
            format!("{helper} @pure @verified fn caller(x:i64)->i64 {contracts} {{return x;}}");
        let a = snapshot(&format!("{source} fn removed()->i64 {{return 0;}}"));
        let b = snapshot(&format!(
            "fn added()->i64 {{return 0;}} {source} fn zadded()->i64 {{return 0;}}"
        ));
        let same = compare_typed(&a, &b, &options());
        assert!(same.uncertainty.is_empty(), "{source}: {same:?}");
        assert!(
            same.changes
                .iter()
                .all(|c| c.contract_preserved == Preservation::Proven),
            "{source}: {same:?}"
        );
    }
    for (helper, changed) in [
        (
            "@pure @verified fn helper(x:i64)->bool {return x>=0;}",
            "@pure @verified fn helper(x:i64)->bool {return x>0;}",
        ),
        (
            "@pure fn leaf(x:i64)->bool {return x>=0;} @pure @verified fn helper(x:i64)->bool {return leaf(x);}",
            "@pure fn leaf(x:i64)->bool {return x>0;} @pure @verified fn helper(x:i64)->bool {return leaf(x);}",
        ),
    ] {
        let caller = "@pure @verified fn caller(x:i64)->i64 requires helper(x) ensures result==x {return x;}";
        let a = snapshot(&format!("{helper} {caller}"));
        let b = snapshot(&format!("{changed} {caller}"));
        let report = compare_typed(&a, &b, &options());
        let caller = report
            .changes
            .iter()
            .find(|c| c.symbol == "caller")
            .unwrap();
        assert_eq!(
            caller.contract_preserved,
            Preservation::NotPreserved,
            "{report:?}"
        );
        assert!(caller.proof_dependencies_changed, "{report:?}");
    }
}

#[test]
fn contract_comparison_undetermined_ignores_diagnostic_wording() {
    for (code, undetermined, expected) in [
        (ErrorCode::E2610, false, false),
        (ErrorCode::E2610, true, true),
        (ErrorCode::E2630, false, false),
        (ErrorCode::E2631, true, false),
        (ErrorCode::E2632, true, false),
        (ErrorCode::E0201, false, true),
    ] {
        for message in ["UNKNOWN", "purity could not be established", "違反", ""] {
            for severity in [Severity::Error, Severity::Warning] {
                let mut diagnostic = Diagnostic::new(severity.clone(), code, message)
                    .with_undetermined(undetermined);
                diagnostic.purity_obligation = code == ErrorCode::E2610;
                assert_eq!(
                    is_input_error(&diagnostic),
                    expected && severity == Severity::Error,
                    "{diagnostic:?}"
                );
            }
        }
    }
}

#[test]
fn contract_comparison_undetermined_snapshot_regression() {
    for name in ["f", "UNKNOWN"] {
        let known = snapshot(&format!("@pure fn {name}(x:&mut i64) {{ x=1; }}"));
        assert!(known.errors.is_empty(), "{:?}", known.errors);
        assert!(known.purity_losses.contains(name));
        let result = compare_typed(&known, &known, &options());
        assert!(result.uncertainty.is_empty(), "{:?}", result.uncertainty);
        assert!(result.contract_violations > 0);
        let unknown = snapshot(&format!(
            "@pure fn {name}(g:fn()->i64)->i64 {{return g();}}"
        ));
        assert!(!unknown.errors.is_empty());
        assert!(
            !compare_typed(&unknown, &unknown, &options())
                .uncertainty
                .is_empty()
        );
    }
}

#[test]
fn contract_proof_cache_cannot_cross_invocations() {
    let program = parse("@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}");
    let mut cache = ProofCache::default();
    for expected in 1..=2 {
        let result = verify_cached(&program, &options(), false, &mut cache);
        assert_eq!(result.reports[0].status, Status::Proven);
        assert_eq!(cache.hits, 0);
        assert_eq!(cache.misses, expected);
        assert!(result.smt.contains("(check-sat)"));
    }
}

#[test]
fn approval_projection_preserves_evidence_and_dependencies() {
    let base = "fn helper(x:i64)->i64 {x} @pure fn f(x:i64)->i64 {helper(x)}";
    let gain =
        "@effects(no_panic,no_io) fn helper(x:i64)->i64 {x} @pure fn f(x:i64)->i64 {helper(x)}";
    let a = snapshot(base);
    let b = snapshot(gain);
    assert!(a.errors.is_empty(), "{:?}", a.errors);
    assert!(b.errors.is_empty(), "{:?}", b.errors);
    assert_eq!(a.approval_lock, b.approval_lock);
    assert_ne!(a.lock, b.lock);
    assert_ne!(a.lock.digest(), b.lock.digest());
    let body = snapshot(&gain.replace("{x}", "{0}"));
    assert_ne!(a.approval_lock, body.approval_lock);
    let proof = snapshot(&gain.replace("@pure fn f", "@pure @verified fn f"));
    assert_ne!(b.approval_lock, proof.approval_lock);
}

#[test]
fn approval_projection_scaling() {
    for n in [16, 32, 64, 128] {
        for shape in ["chain", "star", "diamond", "fanout"] {
            let root_body = if shape == "fanout" {
                (1..n)
                    .map(|i| format!("let y{i} = g{i}(x); "))
                    .collect::<String>()
                    + "x"
            } else {
                "x".into()
            };
            let mut source = format!("@pure fn g0(x:i64)->i64 {{{root_body}}}");
            for i in 1..n {
                let body = match shape {
                    "chain" => format!("g{}(x)", i - 1),
                    "star" => "g0(x)".into(),
                    "fanout" => "x".into(),
                    _ if i > 1 => format!("let y = g{}(x); g0(y)", i - 1),
                    _ => "g0(x)".into(),
                };
                source += &format!("@effects(no_panic) fn g{i}(x:i64)->i64 {{{body}}}");
            }
            let a = snapshot(&source);
            assert!(a.errors.is_empty(), "{:?}", a.errors);
            assert!(a.dependency_edges <= 2 * n);
            assert_eq!(a.approval_nodes_visited, n);
            assert_eq!(a.approval_edges_visited, a.dependency_edges);
            assert!(a.approval_canonical_bytes <= a.canonical_bytes);
            assert!(a.approval_canonical_bytes < 4000 * n);
            assert_eq!(a.semantic_identities.len(), n);
            eprintln!(
                "projection shape={shape} n={n} edges={} bytes={} identities={}",
                a.dependency_edges,
                a.approval_canonical_bytes,
                a.semantic_identities.len()
            );
        }
    }
}

#[test]
fn approval_projection_data_scaling_and_methods() {
    for n in [16, 32, 64, 128] {
        for nested in [false, true] {
            let mut source = String::from("class Leaf {pub value:i64;} ");
            for i in 0..n {
                let ty = if nested && i > 0 {
                    format!("Node{}", i - 1)
                } else {
                    "Leaf".into()
                };
                source += &format!("class Node{i} {{pub child:{ty};}} ");
            }
            source += "@pure fn f(x:i64)->i64 {x}";
            let a = snapshot(&source);
            assert!(a.errors.is_empty(), "{:?}", a.errors);
            assert!(a.approval_canonical_bytes < 4000 * n);
            eprintln!(
                "projection data n={n} nested={nested} bytes={} nodes={} edges={}",
                a.approval_canonical_bytes, a.approval_nodes_visited, a.approval_edges_visited
            );
        }
    }
    let base = "class C {pub x:i64; pub fn len(self)->i64 {self.x}} @pure fn f(x:i64)->i64 {x}";
    let a = snapshot(base);
    let b = snapshot(&base.replace("pub fn len", "@effects(no_panic,no_io) pub fn len"));
    assert!(a.errors.is_empty(), "{:?}", a.errors);
    assert!(b.errors.is_empty(), "{:?}", b.errors);
    assert_eq!(a.approval_lock, b.approval_lock);
    assert_ne!(a.lock, b.lock);
}

#[test]
fn approval_projection_uncertainty_and_mixed_proof_controls() {
    let recursive = snapshot("fn f(x:i64)->i64 {f(x)}");
    assert!(recursive.errors.iter().any(|e| e.contains("recursive")));
    let unresolved = snapshot("@pure fn f(x:i64)->i64 {missing(x)}");
    assert!(!unresolved.errors.is_empty());
    let base = "@pure fn f(x:i64)->i64 requires x>=0 ensures result>=0 {x}";
    let a = snapshot(base);
    for changed in [
        base.replace("x>=0", "x>0"),
        base.replace("result>=0", "result==x"),
        base.replace("@pure ", ""),
        base.replace("x>=0", "0<=x"),
    ] {
        let b = snapshot(&format!("@effects(no_panic,no_io) {changed}"));
        assert_ne!(a.approval_lock, b.approval_lock);
    }
}

#[test]
fn contract_comparison_heap_entry_state() {
    let source = |relation: &str| {
        format!(
            "class Cell {{pub value:i64;}} @verified(heap) fn bump(@sending c:Cell)->() requires c.value>=0 && c.value<100 ensures c.value {relation} old(c.value)+1 {{c.value=c.value+1;}}"
        )
    };
    let a = source("==");
    let b = source(">=");
    let locked = snapshot(&a);
    assert_ne!(
        locked.lock.functions["bump"].contract,
        snapshot(&b).lock.functions["bump"].contract
    );
    assert_eq!(
        locked.lock,
        snapshot(&a.replace("old(c.value)", "old( c.value )")).lock
    );
    let weaker = result(&a, &b);
    assert_eq!(
        weaker["changes"][0]["contract_preserved"], "NOT_PRESERVED",
        "{weaker}"
    );
    let stronger = result(&b, &a);
    assert_eq!(
        stronger["changes"][0]["contract_preserved"], "PROVEN",
        "{stronger}"
    );
}

#[test]
fn contract_heap_entry_cache_invalidation() {
    let _scope = crate::semantic::verification::service::Scope::begin();
    let source = "class C {pub value:i64;} @verified(heap) fn f(@sending c:C)->() requires c.value>=0 && c.value<100 ensures c.value==old(c.value)+1 {c.value=c.value+1;}";
    let mut cache = ProofCache::default();
    let p = parse(source);
    for _ in 0..2 {
        assert_eq!(
            verify_cached(&p, &options(), false, &mut cache).reports[0].status,
            Status::Proven
        );
    }
    assert!(cache.hits >= 1);
    let changed = parse(&source.replace("c.value=c.value+1;", "c.value=c.value+2;"));
    assert_eq!(
        verify_cached(&changed, &options(), false, &mut cache).reports[0].status,
        Status::Counterexample
    );
}
