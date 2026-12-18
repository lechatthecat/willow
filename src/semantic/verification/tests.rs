use super::*;
pub(super) fn parse(source: &str) -> Program {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (p, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    p
}
pub(super) fn options() -> Options {
    Options {
        artifacts: None,
        ..Options::default()
    }
}
fn verify_source(source: &str) -> Verification {
    verify(&parse(source), &options(), false)
}
fn status(source: &str, expected: Status) {
    let v = verify_source(source);
    assert_eq!(
        v.reports.last().unwrap().status,
        expected,
        "{}",
        serde_json::to_string_pretty(&v.reports).unwrap()
    );
}
#[test]
fn verification_acceptance_cases() {
    use Status::*;
    for (name, source, want) in [
        (
            "larger",
            "@pure @verified fn f(a:i64,b:i64)->i64 ensures result>=a ensures result>=b ensures result==a || result==b {if a>=b {return a;} return b;}",
            Proven,
        ),
        (
            "wrong post",
            "@pure @verified fn f(x:i64)->i64 ensures result>x {return x;}",
            Counterexample,
        ),
        (
            "negative quotient",
            "@pure @verified fn f()->i64 ensures result == -3 {return -7/2;}",
            Proven,
        ),
        (
            "negative remainder",
            "@pure @verified fn f()->i64 ensures result == -1 {return -7%2;}",
            Proven,
        ),
        (
            "negative divisor",
            "@pure @verified fn f()->i64 ensures result == -3 {return 7/-2;}",
            Proven,
        ),
        (
            "negative divisor rem",
            "@pure @verified fn f()->i64 ensures result == 1 {return 7%-2;}",
            Proven,
        ),
        (
            "min div",
            "@pure @verified fn f()->i64 {return (-9223372036854775807-1)/-1;}",
            Counterexample,
        ),
        (
            "min rem",
            "@pure @verified fn f()->i64 {return (-9223372036854775807-1)%-1;}",
            Counterexample,
        ),
        (
            "price",
            "@pure @verified fn f(price:i64)->i64 ensures result==price*9/10 {return price;}",
            Counterexample,
        ),
        (
            "false pre",
            "@pure @verified fn f()->i64 requires false {return 0;}",
            VacuousPrecondition,
        ),
        (
            "empty interval",
            "@pure @verified fn f(x:i64)->i64 requires x>10 requires x<0 {return x;}",
            VacuousPrecondition,
        ),
        (
            "overflow",
            "@pure @verified fn f(x:i64)->i64 {return x+1;}",
            Counterexample,
        ),
        (
            "zero div",
            "@pure @verified fn f(x:i64)->i64 {return 10/x;}",
            Counterexample,
        ),
        (
            "loop",
            "@pure @verified fn f()->i64 {while false {} return 0;}",
            Unknown,
        ),
        (
            "recursion",
            "@pure @verified fn f(x:i64)->i64 {return f(x);}",
            Unknown,
        ),
        (
            "mutual recursion",
            "@pure fn g(x:i64)->i64 {return f(x);} @pure @verified fn f(x:i64)->i64 {return g(x);}",
            Unknown,
        ),
        (
            "helper",
            "@pure fn g(x:i64)->i64 {return x;} @pure @verified fn f(x:i64)->i64 ensures result==x {return g(x);}",
            Proven,
        ),
        (
            "helper false ensures",
            "@pure fn g(x:i64)->i64 ensures result>x {return x;} @pure @verified fn f(x:i64)->i64 {return g(x);}",
            Counterexample,
        ),
        (
            "missing body",
            "@pure @verified fn f(x:i64)->i64 {return missing(x);}",
            Unknown,
        ),
        (
            "verified alone",
            "@verified fn f()->i64 {return 1;}",
            Proven,
        ),
        (
            "requires safety",
            "@pure @verified fn f(x:i64)->i64 requires 10/x>0 {return 1;}",
            Counterexample,
        ),
        (
            "short circuit and",
            "@pure @verified fn f(x:i64)->i64 requires x!=0 && 10/x>0 {return 1;}",
            Proven,
        ),
        (
            "short circuit or",
            "@pure @verified fn f(x:i64)->i64 requires x==0 || 10/x>0 {return 1;}",
            Proven,
        ),
        (
            "bool",
            "@pure @verified fn f(x:bool)->bool ensures result!=x {return !x;}",
            Proven,
        ),
        (
            "branch assignment",
            "@pure @verified fn f(x:bool)->i64 ensures result==1 || result==2 {let mut y=0; if x {y=1;} else {y=2;} return y;}",
            Proven,
        ),
        (
            "early return",
            "@pure @verified fn f(x:bool)->i64 ensures result==1 || result==2 {if x {return 1;} return 2;}",
            Proven,
        ),
        (
            "unreachable arithmetic",
            "@pure @verified fn f()->i64 ensures result==1 {return 1; let x=1/0;}",
            Proven,
        ),
        (
            "generic",
            "@pure @verified fn f<T>(x:i64)->i64 {return x;}",
            Unknown,
        ),
        (
            "heap",
            "@pure @verified fn f()->i64 {let a=[1];return 1;}",
            Unknown,
        ),
        (
            "closure",
            "@pure @verified fn f()->i64 {let a=|| 1;return 1;}",
            Unknown,
        ),
        (
            "neg overflow",
            "@pure @verified fn f(x:i64)->i64 {return -x;}",
            Counterexample,
        ),
        (
            "mul overflow",
            "@pure @verified fn f(x:i64)->i64 {return x*2;}",
            Counterexample,
        ),
        (
            "sub overflow",
            "@pure @verified fn f(x:i64)->i64 {return x-1;}",
            Counterexample,
        ),
        (
            "ternary",
            "@pure @verified fn f(x:i64)->i64 ensures result>=0 {return x<0 ? 0 : x;}",
            Proven,
        ),
        (
            "constant",
            "const N:i64=4; @pure @verified fn f()->i64 ensures result==4 {return N;}",
            Proven,
        ),
    ] {
        eprintln!("perspective: {name}");
        status(source, want.clone());
        status(
            &source.replace("@pure @verified", "@verified"),
            want.clone(),
        );
        status(&source.replace("@pure", "@effects(pure)"), want);
    }
}
#[test]
fn verification_verified_call_contracts() {
    for (requires, want) in [
        ("requires x<9223372036854775807", Status::Proven),
        ("", Status::Counterexample),
    ] {
        status(
            &format!(
                "@pure @verified fn g(x:i64)->i64 requires x<9223372036854775807 ensures result==x+1 {{return x+1;}} @pure @verified fn f(x:i64)->i64 {requires} ensures result==x+1 {{return g(x);}}"
            ),
            want,
        );
    }
    // A weak callee contract must not expose its body's stronger guarantee.
    status(
        "@pure @verified fn g(x:i64)->i64 ensures result>=x {return x;} @pure @verified fn f(x:i64)->i64 ensures result==x {return g(x);}",
        Status::Counterexample,
    );
}
#[test]
fn verification_determinism_and_replay() {
    let source = "@pure @verified fn f(x:i64)->i64 ensures result==x {return x;}";
    let a = verify_source(source);
    let b = verify_source(source);
    assert_eq!(a.smt, b.smt);
    assert_eq!(
        serde_json::to_string(&a.reports).unwrap(),
        serde_json::to_string(&b.reports).unwrap()
    );
    let mut s = solver::Solver::new(&options().solver, 5000).unwrap();
    assert!(!s.exchange(&a.smt).unwrap().contains("unknown"));
}
#[test]
fn verification_missing_solver_and_prior_error_fail_closed() {
    let p = parse("@pure @verified fn f()->i64 {return 1;}");
    let v = verify(
        &p,
        &Options {
            solver: "/definitely/missing/z3".into(),
            ..options()
        },
        false,
    );
    assert_eq!(v.reports[0].status, Status::Unknown);
    let v = verify(&p, &options(), true);
    assert_eq!(v.reports[0].status, Status::Unknown);
}
#[test]
fn verification_failed_dependency_preserves_each_diagnostic() {
    let v = verify_source(
        "@pure @verified fn leaf()->i64 requires false {return 0;}
         @pure fn helper()->i64 {return leaf();}
         @pure @verified fn caller()->i64 {return helper();}",
    );
    let [leaf, caller] = v.reports.as_slice() else {
        panic!("unexpected reports: {:?}", v.reports)
    };
    assert_eq!(leaf.status, Status::VacuousPrecondition);
    assert_eq!(leaf.failure_kind.unwrap().code(), ErrorCode::E2630);
    assert!(leaf.unknown_reasons.is_empty());
    assert_eq!(caller.status, Status::Unknown);
    assert_eq!(caller.failure_kind.unwrap().code(), ErrorCode::E2631);
    assert_eq!(
        caller.unknown_reasons,
        [
            "dependency `helper` is unverified: dependency `leaf` is unverified: failed requires satisfiability"
        ]
    );
}

#[test]
fn verification_shared_helper_scaling() {
    for n in [8, 16, 32] {
        let mut source = String::from("@pure fn g(x:i64)->i64 {return x;}");
        source.push_str("@pure @verified fn f(x:i64)->i64 ensures result==x {let mut y=x;");
        for _ in 0..n {
            source.push_str("y=g(y);");
        }
        source.push_str("return y;}");
        let v = verify_source(&source);
        assert_eq!(v.reports[0].status, Status::Proven);
        assert_eq!(
            v.smt
                .matches(&format!("(define-fun f{}_value ", symbol_name("g")))
                .count(),
            1
        );
        assert!(v.reports[0].vc_nodes < n * 12 + 20);
        eprintln!(
            "calls={n} nodes={} bytes={}",
            v.reports[0].vc_nodes,
            v.smt.len()
        );
    }
}

#[test]
fn verification_resource_exhaustion_is_unknown() {
    let p = parse(
        "@pure @verified fn f(x:i64)->i64 requires x>=0 requires x<100 ensures result==x*x {return x*x;}",
    );
    let v = verify(
        &p,
        &Options {
            resource_limit: 1,
            ..options()
        },
        false,
    );
    assert_eq!(v.reports[0].status, Status::Unknown, "{:?}", v.reports);
    assert!(!v.reports[0].unknown_reasons.is_empty(), "{:?}", v.reports);
}
#[test]
fn verification_branch_scopes_and_many_exits() {
    status(
        "@pure @verified fn f(b:bool)->i64 ensures result==1 {let mut x=0;if b {x=1;let x=2;} else {x=1;}return x;}",
        Status::Proven,
    );
    for n in [8, 16, 32] {
        let mut source = String::from("@pure @verified fn f(x:i64)->i64 ensures result>=0 {");
        for i in 0..n {
            source += &format!("if x=={i} {{return {i};}}");
        }
        source += "return 0;}";
        let v = verify_source(&source);
        assert_eq!(v.reports[0].status, Status::Proven, "{:?}", v.reports);
        eprintln!(
            "exits={n} nodes={} bytes={}",
            v.reports[0].vc_nodes,
            v.smt.len()
        );
        assert!(v.reports[0].vc_nodes < n * 12 + 20);
    }
}

#[test]
fn verification_shared_chain_and_fanout_scaling() {
    for n in [8, 16, 32] {
        for chain in [true, false] {
            let mut source = String::from("@pure fn g0(x:i64)->i64 {return x;}");
            for i in 1..n {
                source += &format!(
                    "@pure fn g{i}(x:i64)->i64 {{let y=g{}(x);return g{}(y);}}",
                    if chain { i - 1 } else { 0 },
                    if chain { i - 1 } else { 0 }
                );
            }
            source += "@pure @verified fn f(x:i64)->i64 ensures result==x {let mut y=x;";
            if chain {
                source += &format!("y=g{}(y);", n - 1);
            } else {
                for i in 0..n {
                    source += &format!("y=g{i}(y);");
                }
            }
            source += "return y;}";
            let v = verify_source(&source);
            assert_eq!(v.reports[0].status, Status::Proven, "{:?}", v.reports);
            assert_eq!(v.smt.matches("_value (").count(), n + 1);
            assert!(v.smt.len() < n * 9000 + 10000);
            eprintln!(
                "shape={} functions={n} bytes={}",
                if chain { "chain" } else { "fanout" },
                v.smt.len()
            );
        }
    }
}
#[test]
fn verification_unavailable_unsupported_and_scope_boundaries() {
    for source in [
        "@pure fn g(x:i64)->i64 {while false {}return x;} @pure @verified fn f(x:i64)->i64 {return g(x);}",
        "@pure @verified fn f(x:f64)->f64 {return x;}",
        "@pure @verified fn f(x:i64)->i64 {return x**2;}",
        "@pure @verified fn f(x:i64)->i64 {return x<<1;}",
        "@pure @verified fn f(x:i64)->i64 {let g=||x;return g();}",
    ] {
        status(source, Status::Unknown);
    }
    // Arguments that overflow must not be hidden by a callee's contract.
    status(
        "@pure @verified fn g(x:i64)->i64 ensures result==x {return x;} @pure @verified fn f(x:i64)->i64 {return g(x+1);}",
        Status::Counterexample,
    );
}
#[test]
fn verification_artifact_write_failure_is_explicit() {
    let path =
        std::env::temp_dir().join(format!("willow-verification-file-{}", std::process::id()));
    std::fs::write(&path, "not a directory").unwrap();
    let expected = std::fs::create_dir_all(path.join("child"))
        .unwrap_err()
        .to_string();
    let program = parse("@pure @verified fn f()->i64 {return 1;}");
    let options = Options {
        artifacts: Some(path.clone()),
        ..options()
    };
    let (diagnostics, verification) = check(
        &program,
        &[],
        &Default::default(),
        &Default::default(),
        &crate::semantic::field_writes::FieldWrites::from_program(&program),
        &options,
        &mut ProofCache::default(),
    );
    let direct = verify(&program, &options, false);
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        verification.artifact_error.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(direct.artifact_error, verification.artifact_error);
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("expected one artifact diagnostic, got {diagnostics:?}")
    };
    assert_eq!(diagnostic.code, ErrorCode::E2632);
    assert_eq!(
        diagnostic.message,
        format!("UNKNOWN: cannot save verification artifacts: {expected}")
    );
}

#[test]
fn verification_nested_branch_variables_scale_without_cross_product() {
    for n in [8, 16, 32] {
        let mut source =
            String::from("@pure @verified fn f(b:bool)->i64 ensures result==0 || result==1 {");
        for i in 0..n {
            source += &format!("let mut x{i}=0;");
        }
        for _ in 0..n {
            source += "if b {";
        }
        for i in 0..n {
            source += &format!("x{i}=1;");
        }
        for _ in 0..n {
            source += "}";
        }
        source += "return x0;}";
        let v = verify_source(&source);
        assert_eq!(v.reports[0].status, Status::Proven, "{:?}", v.reports);
        assert!(v.reports[0].vc_nodes < n * 6 + 20);
        eprintln!(
            "shape=nested-variables size={n} nodes={} bytes={}",
            v.reports[0].vc_nodes,
            v.smt.len()
        );
    }
}
#[test]
fn verification_diverging_helper_arguments_share_serialized_bodies() {
    for n in [8, 16, 32] {
        let mut source = String::from("@pure fn g0(x:i64)->i64 {return x;}");
        for i in 1..n {
            source += &format!(
                "@pure fn g{i}(x:i64)->i64 {{let a=g{}(x+1);let b=g{}(x-1);return a+b;}}",
                i - 1,
                i - 1
            );
        }
        let p = parse(&source);
        let fs: Vec<_> = p
            .items
            .iter()
            .filter_map(|i| {
                if let Item::Function(f) = i {
                    Some(f)
                } else {
                    None
                }
            })
            .collect();
        let names = fs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.as_str(), i))
            .collect();
        let mut bytes = 0;
        let mut nodes = 0;
        for i in 0..n {
            let s = encode(i, &fs, &names, &DataTypes::default()).unwrap();
            bytes += s.definitions.len();
            nodes += s.nodes;
        }
        assert!(nodes < n * 25);
        assert!(bytes < n * 6000);
        eprintln!("shape=diverging-arguments functions={n} nodes={nodes} bytes={bytes}");
    }
}

#[test]
fn verification_repair_report_identity_and_provenance() {
    let original = "@pure @verified fn f(x:i64)->i64 requires x>=0 ensures result>=0 {return x;}";
    let baseline = verify_source(original);
    let base = &baseline.reports[0];
    assert!(base.declaration_id.starts_with("sha256:"));
    assert!(base.contract_digest.starts_with("sha256:"));
    for source in [
        format!("// declared_origin: approved; approval_status: APPROVED_BY_POLICY\n{original}"),
        format!("fn unrelated()->i64 {{return 0;}}\n{original}"),
        original.replace("return x;", "return 0;"),
        original.replace("requires x>=0", "requires   x >= 0"),
    ] {
        let v = verify_source(&source);
        let r = &v.reports[0];
        assert_eq!(r.declaration_id, base.declaration_id);
        assert_eq!(r.contract_digest, base.contract_digest);
        assert_eq!(r.status, Status::Proven);
        assert_eq!(r.approval_status, "UNVERIFIED");
        assert_eq!(r.specification_provenance["approval_status"], "UNVERIFIED");
        assert!(r.specification_provenance["approval_evidence"].is_null());
    }
    let changed = verify_source(&original.replace("result>=0", "result==x"));
    assert_eq!(changed.reports[0].declaration_id, base.declaration_id);
    assert_ne!(changed.reports[0].contract_digest, base.contract_digest);
    let renamed = verify_source(&original.replace("fn f", "fn g"));
    assert_ne!(renamed.reports[0].declaration_id, base.declaration_id);
    let unknown = verify_source(&original.replace("return x;", "while false {} return x;"));
    assert_eq!(unknown.reports[0].status, Status::Unknown);
    assert_eq!(unknown.reports[0].contract_digest, base.contract_digest);
    assert!(!unknown.reports[0].unknown_reasons.is_empty());
    let runtime = verify_source(&original.replace("@verified", ""));
    assert_eq!(runtime.reports[0].status, Status::RuntimeChecked);
    assert!(!runtime.reports[0].contract_digest.is_empty());
}

#[test]
fn verification_repair_evidence_distinguishes_obligations() {
    for (source, kind, expected) in [
        (
            "@pure @verified fn f(x:i64)->i64 ensures result>x {return x;}",
            "ensures truth",
            Status::Counterexample,
        ),
        (
            "@pure @verified fn f(x:i64)->i64 {return x+1;}",
            "body safety and termination",
            Status::Counterexample,
        ),
        (
            "@pure @verified fn f(x:i64)->i64 requires x+1>0 {return x;}",
            "requires safety",
            Status::Counterexample,
        ),
        (
            "@pure @verified fn f(x:i64)->i64 ensures result+1>0 {return x;}",
            "ensures safety",
            Status::Counterexample,
        ),
        (
            "@pure @verified fn f(x:i64)->i64 requires false {return x;}",
            "requires satisfiability",
            Status::VacuousPrecondition,
        ),
    ] {
        let v = verify_source(source);
        let r = &v.reports[0];
        assert_eq!(r.status, expected, "{r:?}");
        let failed = r.obligations.last().unwrap();
        assert_eq!(failed.kind, kind);
        assert_ne!(failed.solver_result, failed.expected_solver_result);
        if expected == Status::Counterexample {
            assert!(
                failed
                    .counterexample_candidate
                    .as_ref()
                    .is_some_and(|s| s.contains(&format!("a{}_0", symbol_name("f"))))
            );
            assert_eq!(r.input_symbols[&format!("a{}_0", symbol_name("f"))], "x");
        } else {
            assert!(failed.counterexample_candidate.is_none());
        }
        assert_eq!(r.approval_status, "UNVERIFIED");
    }
}

#[test]
fn verification_repair_report_size_is_linear_for_independent_functions() {
    let mut previous = 0;
    for count in [8, 16, 32] {
        let source: String = (0..count)
            .map(|i| {
                format!("@pure @verified fn f{i}(x:i64)->i64 ensures result==x {{return x;}}\n")
            })
            .collect();
        let v = verify_source(&source);
        assert_eq!(v.reports.len(), count);
        assert_eq!(
            v.reports.iter().map(|r| r.obligations.len()).sum::<usize>(),
            5 * count
        );
        let bytes = serde_json::to_vec(&v.reports).unwrap().len();
        if previous > 0 {
            assert!(bytes < previous * 3);
        }
        previous = bytes;
    }
}

#[test]
fn verification_determinism_uses_only_public_proof_inputs() {
    let helper = "@pure fn pass(x:i64)->i64{return x;}";
    let caller = "@pure @verified fn caller(x:i64,y:i64)->i64 ensures result==x{return pass(y);}";
    let base = verify_source(&format!("{helper}{caller}"));
    let mut padded = String::from(
        "class Cell{pub x:i64;} @pure @verified fn noise(x:Cell)->i64 ensures result==1{return 1;}",
    );
    for i in 0..5 {
        padded += &format!("@pure @verified fn id{i}(x:i64)->i64 ensures result==x{{return x;}}");
    }
    let extra = verify_source(&format!("{padded}{helper}{caller}"));
    let model = |v: &Verification| {
        let r = v.reports.iter().find(|r| r.function == "caller").unwrap();
        assert_eq!(r.status, Status::Counterexample);
        r.obligations
            .last()
            .unwrap()
            .counterexample_candidate
            .clone()
            .unwrap()
    };
    assert_eq!(model(&base), model(&extra));
    let scope = extra.smt.rsplit_once("(reset)\n").unwrap().1;
    assert!(!scope.contains("declare-datatypes"));
    assert!(scope.contains(&format!("f{}_value", symbol_name("pass"))));
    assert!(!scope.contains(&format!("f{}_value", symbol_name("id4"))));
    let mut solver = solver::Solver::new(&options().solver, 5000).unwrap();
    assert!(!solver.exchange(&extra.smt).unwrap().contains("unknown"));
}

#[test]
fn verification_solver_charges_cached_obligations_and_single_setup() {
    let _invocation = crate::semantic::verification::service::Scope::begin();
    let mut cache = ProofCache::default();
    let mut sum = 0;
    let mut source = String::new();
    for i in 0..5 {
        let function =
            format!("@pure @verified fn id{i}(x:i64)->i64 ensures result==x {{return x;}}");
        let one = verify_source(&function);
        assert_eq!(one.reports[0].status, Status::Proven);
        let charge = one.reports[0].proof_bytes;
        assert_eq!(solver::session_bytes(charge), one.smt.len());
        sum += charge;
        source += &function;
    }
    let program = parse(&source);
    let full = verify_cached(&program, &options(), false, &mut cache);
    let reused = verify_cached(&program, &options(), false, &mut cache);
    assert_eq!(cache.hits, 5);
    assert!(reused.smt.len() < full.smt.len());
    assert_eq!(solver::session_bytes(sum), full.smt.len());
    for result in [full, reused] {
        assert!(result.reports.iter().all(|r| r.status == Status::Proven));
        assert_eq!(
            result.reports.iter().map(|r| r.proof_bytes).sum::<usize>(),
            sum
        );
    }
}
