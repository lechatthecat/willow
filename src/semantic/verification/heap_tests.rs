use super::*;

fn prove(source: &str) -> Verification {
    verify(&tests::parse(source), &tests::options(), false)
}

fn check_accepted(source: &str) {
    let mut checker = crate::semantic::TypeChecker::new();
    checker.set_enforce_send_sync(true);
    checker.proofs.configure(tests::options());
    checker.check_module_program(&tests::parse(source));
    assert!(
        !checker.errors.iter().any(|e| e.severity == Severity::Error),
        "{source}\n{:?}",
        checker.errors
    );
}

#[test]
fn verified_heap_frames_perspectives() {
    use Status::*;
    let record = "class Cell { pub value:i64; pub keep:i64; }";
    for (name, params, contract, body, expected) in [
        (
            "local write",
            "",
            "ensures result==3",
            "let c=new Cell(0,9); c.value=3; return c.value;",
            Proven,
        ),
        (
            "unchanged field",
            "",
            "ensures result==9",
            "let c=new Cell(0,9); c.value=3; return c.keep;",
            Proven,
        ),
        (
            "alias write",
            "",
            "ensures result==3",
            "let c=new Cell(0,9); let d=c; d.value=3; return c.value;",
            Proven,
        ),
        (
            "alias read",
            "",
            "ensures result==3",
            "let c=new Cell(0,9); let d=c; c.value=3; return d.value;",
            Proven,
        ),
        (
            "disjoint frames",
            "",
            "ensures result==7",
            "let c=new Cell(0,9); let d=new Cell(7,9); c.value=3; return d.value;",
            Proven,
        ),
        (
            "wrong post",
            "",
            "ensures result==8",
            "let c=new Cell(0,9); c.value=3; return c.value;",
            Counterexample,
        ),
        (
            "sending frame",
            "@sending c:Cell",
            "ensures result==3",
            "c.value=3; return c.value;",
            Proven,
        ),
        (
            "borrowed frame",
            "c:Cell",
            "",
            "c.value=3; return c.value;",
            Unknown,
        ),
        (
            "conditional update",
            "b:bool",
            "ensures result==0 || result==3",
            "let c=new Cell(0,9); if b {c.value=3;} return c.value;",
            Proven,
        ),
        (
            "early return",
            "b:bool",
            "ensures result==0 || result==3",
            "let c=new Cell(0,9); if b {return c.value;} c.value=3; return c.value;",
            Proven,
        ),
        (
            "overflow",
            "x:i64",
            "",
            "let c=new Cell(x,9); c.value=c.value+1; return c.value;",
            Counterexample,
        ),
        (
            "bounded arithmetic",
            "x:i64",
            "requires x>=0 && x<10 ensures result==x+1",
            "let c=new Cell(x,9); c.value=c.value+1; return c.value;",
            Proven,
        ),
        (
            "rebind",
            "",
            "",
            "let mut c=new Cell(0,9); c.value=2; c=new Cell(1,9); return c.value;",
            Unknown,
        ),
        (
            "computed alias",
            "b:bool",
            "",
            "let c=new Cell(0,9); c.value=1; let d=b?c:c; return d.value;",
            Unknown,
        ),
        (
            "mutable post heap",
            "@sending c:Cell",
            "ensures c.value==3",
            "c.value=3; return c.value;",
            Unknown,
        ),
        (
            "unreachable write",
            "",
            "ensures result==1",
            "return 1; let c=new Cell(0,9); c.value=2;",
            Proven,
        ),
        (
            "field safety",
            "x:i64",
            "",
            "let c=new Cell(0,9); c.value=10/x; return c.value;",
            Counterexample,
        ),
        (
            "zero-trip loop",
            "",
            "ensures result==1",
            "let c=new Cell(1,9); for i in 0..0 invariant c.value==1 { c.value=1; } return c.value;",
            Proven,
        ),
        (
            "loop frame",
            "",
            "ensures result==3",
            "let c=new Cell(0,9); for i in 0..3 invariant c.value==i { c.value=c.value+1; } return c.value;",
            Proven,
        ),
        (
            "loop alias frame",
            "",
            "ensures result==3",
            "let c=new Cell(0,9); let d=c; for i in 0..3 invariant c.value==i { d.value=d.value+1; } return c.value;",
            Proven,
        ),
        (
            "missing heap invariant",
            "",
            "ensures result==3",
            "let c=new Cell(0,9); for i in 0..3 {c.value=3;} return c.value;",
            Counterexample,
        ),
        (
            "loop inner alias",
            "",
            "",
            "let c=new Cell(0,9); for i in 0..1 {let d=c; d.value=3;} return c.value;",
            Unknown,
        ),
    ] {
        let source = format!("{record} @verified(heap) fn f({params})->i64 {contract} {{{body}}}");
        let v = prove(&source);
        assert_eq!(
            v.reports.last().unwrap().status,
            expected,
            "{name}: {}",
            serde_json::to_string_pretty(&v.reports).unwrap()
        );
        if expected == Proven {
            check_accepted(&source);
        }
    }
}

#[test]
fn verified_lock_invariant_perspectives() {
    use Status::*;
    for (name, init, body, expected) in [
        (
            "acquire assumption",
            "0",
            "lock m as mut v invariant v>=0 {return v;}",
            Proven,
        ),
        (
            "initialization failure",
            "-1",
            "lock m as mut v invariant v>=0 {return v;}",
            Counterexample,
        ),
        (
            "false invariant",
            "0",
            "lock m as mut v invariant false {return v;}",
            Counterexample,
        ),
        (
            "release",
            "0",
            "lock m as mut v invariant v>=0 {v=2;} return 0;",
            Proven,
        ),
        (
            "bad release",
            "0",
            "lock m as mut v invariant v>=0 {v=-1;} return 0;",
            Counterexample,
        ),
        (
            "early return",
            "0",
            "lock m as mut v invariant v>=0 {v=2; return v;}",
            Proven,
        ),
        (
            "bad early return",
            "0",
            "lock m as mut v invariant v>=0 {v=-1; return 0;}",
            Counterexample,
        ),
        (
            "panic release",
            "0",
            "lock m as mut v invariant v>=0 {v=-1; panic(\"stop\");} return 0;",
            Counterexample,
        ),
        (
            "safe unreachable panic",
            "0",
            "lock m as mut v invariant v>=0 {if v<0 {panic(\"stop\");} return v;}",
            Proven,
        ),
        (
            "reachable panic",
            "0",
            "lock m as mut v invariant v>=0 {panic(\"stop\");} return 0;",
            Counterexample,
        ),
        (
            "cancellation transient",
            "0",
            "lock m as mut v invariant v>=0 {v=-1; v=0;} return 0;",
            Counterexample,
        ),
        (
            "reacquire",
            "0",
            "lock m as mut v invariant v>=0 {v=2;} lock m as v {return v;}",
            Proven,
        ),
        (
            "changed invariant",
            "0",
            "lock m as mut v invariant v>=0 {v=2;} lock m as v invariant v>=1 {return v;}",
            Unknown,
        ),
        ("missing invariant", "0", "lock m as v {return v;}", Unknown),
        (
            "captured invariant",
            "0",
            "let minimum=0; lock m as v invariant v>=minimum {return v;}",
            Unknown,
        ),
        (
            "unsafe invariant",
            "0",
            "lock m as v invariant 1/v>=0 {return v;}",
            Counterexample,
        ),
        (
            "lock alias",
            "0",
            "let n=m; lock n as v invariant v>=0 {return v;}",
            Unknown,
        ),
        (
            "group",
            "0",
            "let n=Mutex::new(1); lock m as mut v,n as mut w invariant v>=0 invariant w>=0 {v=2;w=3;return v;}",
            Proven,
        ),
        (
            "group bad member",
            "0",
            "let n=Mutex::new(1); lock m as mut v,n as mut w invariant v>=0 invariant w>=0 {w=-1;return 0;}",
            Counterexample,
        ),
        (
            "group alias",
            "0",
            "lock m as v,m as w invariant v>=0 invariant w>=0 {return v;}",
            Unknown,
        ),
        (
            "group relation",
            "0",
            "let n=Mutex::new(1); lock m as v,n as w invariant v<=w {return v;}",
            Unknown,
        ),
        (
            "binding shadow",
            "0",
            "lock m as mut v invariant v>=0 {let v=1;return v;}",
            Unknown,
        ),
        (
            "defer",
            "0",
            "lock m as mut v invariant v>=0 {defer {v=-1;} return 0;}",
            Unknown,
        ),
        (
            "loop continue",
            "0",
            "lock m as mut v invariant v>=0 {for i in 0..3 {v=1;continue;} return v;}",
            Proven,
        ),
        (
            "loop break",
            "0",
            "lock m as mut v invariant v>=0 {for i in 0..3 {v=1;break;} return v;}",
            Proven,
        ),
    ] {
        let source = format!(
            "@verified(heap) fn f()->i64 ensures result>=0 {{let m=Mutex::new({init});{body}}}"
        );
        let v = prove(&source);
        assert_eq!(
            v.reports.last().unwrap().status,
            expected,
            "{name}: {}",
            serde_json::to_string_pretty(&v.reports).unwrap()
        );
        if expected == Proven {
            check_accepted(&source);
        }
    }
}

#[test]
fn verified_heap_binding_and_lock_induction_regressions() {
    for (source, expected) in [
        (
            "class A {pub x:i64;} class B {pub x:i64;} @verified(heap) fn f(c:A)->i64 ensures result==3 {let c=new B(0);c.x=3;if true {let c=c.x;return c;}return 0;}",
            Status::Proven,
        ),
        (
            "class A {pub x:i64;} class B {pub x:i64;} @verified(heap) fn f(c:A)->i64 ensures result==c.x {let c=new B(0);c.x=3;if true {let c=c.x;return c;}return 0;}",
            Status::Counterexample,
        ),
        (
            "class Cell {pub value:i64;} @verified(heap) fn f()->i64 ensures result==3 {let a=new Cell(0);a.value=0;let b=new Cell(3);return match b {a=>a.value};}",
            Status::Proven,
        ),
        (
            "class Cell {pub value:i64;} @verified(heap) fn f()->i64 ensures result==0 {let a=new Cell(0);a.value=0;let b=new Cell(3);return match b {a=>a.value};}",
            Status::Counterexample,
        ),
        (
            "class Cell {pub value:i64;} @verified(heap) fn f()->i64 ensures result==1 {let a=new Cell(0);a.value=0;if forall(0,2,|a:i64| a>=0) {return 1;}return 0;}",
            Status::Proven,
        ),
        (
            "@verified(heap) fn f()->i64 ensures result==10 {let m=Mutex::new(10);lock m as v invariant v>=10 {for v in 0..1 {return 0;}return 10;}}",
            Status::Unknown,
        ),
        (
            "@verified(heap) fn f()->i64 ensures result>=0 {let m=Mutex::new(-1);if false {lock m as v invariant v>=0 {}}for i in 0..1 {lock m as v {return v;}}return 0;}",
            Status::Counterexample,
        ),
        (
            "@verified(heap) fn f()->i64 ensures result>=0 {let m=RwLock::new(0);lock write m as mut v invariant v>=0 {v=1;}lock read m as v {return v;}}",
            Status::Proven,
        ),
        (
            "@verified(heap) fn f()->i64 ensures result>=0 {let m=Mutex::new(0);lock m as v invariant v>=0 {}for i in 0..2 {lock m as mut v {v=1;continue;}}lock m as v {return v;}}",
            Status::Proven,
        ),
        (
            "@verified(heap) fn f()->i64 {let m:Mutex<u8> = Mutex::new(255);lock m as mut v invariant v>=0 {v=v+1;}return 0;}",
            Status::Counterexample,
        ),
        (
            "@verified(heap) fn f()->i64 {let m=Mutex::new(true);lock m as mut v invariant v {v=false;}return 0;}",
            Status::Counterexample,
        ),
        (
            "class Small {pub v:u8;} @verified(heap) fn f()->i64 {let c=new Small(255);c.v=c.v+1;return 0;}",
            Status::Counterexample,
        ),
    ] {
        let proof = prove(source);
        assert_eq!(
            proof.reports[0].status,
            expected,
            "{source}\n{}",
            serde_json::to_string_pretty(&proof.reports).unwrap()
        );
        if expected == Status::Proven {
            check_accepted(source);
        }
    }
}

#[test]
fn verified_heap_requires_checked_ownership_and_preserves_effect_contracts() {
    let source = "class C {pub x:i64;} @verified(heap) fn f(@sending c:C)->i64 ensures result==1 {c.x=1;return c.x;}";
    let mut unchecked = crate::semantic::TypeChecker::new();
    unchecked.proofs.configure(tests::options());
    unchecked.check_module_program(&tests::parse(source));
    assert!(
        unchecked
            .errors
            .iter()
            .any(|d| d.code == ErrorCode::E2631 && d.message.contains("transfer/loan"))
    );
    assert!(
        unchecked
            .proofs
            .reports()
            .reports
            .iter()
            .all(|r| r.status != Status::Proven)
    );
    let mut cache = ProofCache::default();
    let good = comparison::capture(tests::parse(source), &tests::options(), &mut cache);
    assert_eq!(good.verification.reports[0].status, Status::Proven);
    let bad = comparison::capture(
        tests::parse(&format!(
            "{source} @verified(heap) fn g()->i64 {{let c=new C(0);let a=c;let n=f(c);return a.x;}}"
        )),
        &tests::options(),
        &mut cache,
    );
    assert!(!bad.errors.is_empty());
    assert!(
        bad.verification
            .reports
            .iter()
            .filter(|r| r.function == "g")
            .all(|r| r.status != Status::Proven)
    );

    assert!(
        bad.verification
            .reports
            .iter()
            .any(|r| r.function == "g" && r.status != Status::Proven)
    );
    assert!(
        bad.verification
            .reports
            .iter()
            .any(|r| r.function == "f" && r.status == Status::Proven)
    );

    for (attribute, accepted) in [
        ("@effects(no_io)", true),
        ("@pure", false),
        ("@effects(no_alloc)", false),
    ] {
        let source = format!(
            "{attribute} @verified(heap) fn f()->i64 {{let m=Mutex::new(0);lock m as v invariant v>=0 {{return v;}}}}"
        );
        let mut checker = crate::semantic::TypeChecker::new();
        checker.set_enforce_send_sync(true);
        checker.proofs.configure(tests::options());
        checker.check_module_program(&tests::parse(&source));
        assert_eq!(
            !checker.errors.iter().any(|d| d.severity == Severity::Error),
            accepted,
            "{attribute}: {:?}",
            checker.errors
        );
    }
}

#[test]
fn verified_heap_spawn_is_not_a_sequential_call() {
    for source in [
        "@pure fn one()->i64 {return 1;} @verified(heap) fn f()->i64 {let task=spawn one();return 0;}",
        "@verified(heap) fn f()->i64 {let task=spawn Mutex::new(0);return 0;}",
    ] {
        let proof = prove(source);
        assert_eq!(proof.reports[0].status, Status::Unknown);
        assert!(proof.reports[0].unknown_reasons[0].contains("spawn"));
    }
}

#[test]
fn verified_lock_counterexample_uses_source_observations_and_cache_is_invalidated() {
    let _invocation = crate::semantic::verification::service::Scope::begin();
    let source = "@verified(heap) fn f()->i64 {let m=Mutex::new(0);lock m as mut v invariant v>=0 {v=v-1;return 0;}}";
    let proof = prove(source);
    assert_eq!(proof.reports[0].status, Status::Counterexample);
    let display = proof.reports[0]
        .obligations
        .last()
        .unwrap()
        .presentation
        .as_ref()
        .unwrap();
    assert_eq!(
        display.obligation.as_deref(),
        Some("lock invariant before panic/cancellation release")
    );
    assert!(display.location.is_some());
    assert!(
        display
            .inputs
            .iter()
            .any(|i| i.name.starts_with("lock@") && i.name.ends_with("::v") && i.value == "0")
    );
    assert_eq!(display.evidence, "CANDIDATE");

    let good = source.replace("v=v-1", "v=1");
    let mut cache = ProofCache::default();
    for _ in 0..2 {
        let p = verify_cached(&tests::parse(&good), &tests::options(), false, &mut cache);
        assert_eq!(p.reports[0].status, Status::Proven);
    }
    assert_eq!(cache.hits, 1);
    let changed = verify_cached(&tests::parse(source), &tests::options(), false, &mut cache);
    assert_eq!(changed.reports[0].status, Status::Counterexample);
    let changed = verify_cached(
        &tests::parse(&good.replace("v>=0", "v>=1")),
        &tests::options(),
        false,
        &mut cache,
    );
    assert_eq!(changed.reports[0].status, Status::Counterexample);
}

fn summary(source: &str) -> encode::Summary {
    let program = tests::parse(source);
    let writes = crate::semantic::field_writes::FieldWrites::from_program(&program);
    let data = DataTypes::new(&program, &writes);
    let functions: Vec<_> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(f) => Some(f),
            _ => None,
        })
        .collect();
    let names = functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    encode::encode(0, &functions, &names, &data).unwrap()
}

#[test]
fn verified_lock_exit_obligations_cover_exiting_members() {
    for members in [1, 2] {
        let declarations = if members == 1 {
            "let m=Mutex::new(0);"
        } else {
            "let m=Mutex::new(0);let n=Mutex::new(0);"
        };
        let acquisition = if members == 1 {
            "lock m as mut v invariant v>=0"
        } else {
            "lock m as mut v,n as mut w invariant v>=0 invariant w>=0"
        };
        for (exit, kind, looped) in [
            ("return 0;", "lock invariant on return", false),
            ("panic(\"stop\");", "lock invariant on panic", false),
            ("break;", "lock invariant on loop exit", true),
            ("continue;", "lock invariant on loop exit", true),
        ] {
            let body = format!("{acquisition} {{v=1;{exit}}}");
            let body = if looped {
                format!("{acquisition} {{}}for i in 0..1 {{{body}}}")
            } else {
                body
            };
            let source = format!("@verified(heap) fn f()->i64 {{{declarations}{body}return 0;}}");
            let proof = summary(&source);
            assert_eq!(
                proof.sites.iter().filter(|site| site.kind == kind).count(),
                members,
                "{exit}, {members} members"
            );
            if exit != "panic(\"stop\");" {
                assert_eq!(prove(&source).reports[0].status, Status::Proven);
                check_accepted(&source);
            }
        }
    }
}

#[test]
fn verified_heap_and_lock_vc_growth_is_linear() {
    let mut previous = None;
    for n in [16, 32, 64, 128] {
        let fields = (0..n)
            .map(|i| format!("pub field{i}:i64;"))
            .collect::<String>();
        let args = vec!["0"; n].join(",");
        let writes = "c.field0=1;".repeat(n);
        let record = summary(&format!(
            "class C {{{fields}}} @verified(heap) fn f()->i64 {{let c=new C({args});{writes}return c.field0;}}"
        ));
        assert!((n..=8 * n).contains(&record.definitions.matches("update-field").count()));
        let locks = "lock m as mut v {v=1;}".repeat(n);
        let lock = summary(&format!(
            "@verified(heap) fn f()->i64 {{let m=Mutex::new(0);lock m as v invariant v>=0 {{}}{locks}return 0;}}"
        ));
        assert_eq!(lock.definitions.matches("(define-fun lock_inv_").count(), 1);
        if let Some((record_bytes, lock_bytes, record_nodes, lock_nodes)) = previous {
            assert!(record.definitions.len() < record_bytes * 3);
            assert!(lock.definitions.len() < lock_bytes * 3);
            assert!(record.nodes < record_nodes * 3);
            assert!(lock.nodes < lock_nodes * 3);
        }
        println!(
            "n={n} record_bytes={} record_nodes={} lock_bytes={} lock_nodes={}",
            record.definitions.len(),
            record.nodes,
            lock.definitions.len(),
            lock.nodes
        );
        previous = Some((
            record.definitions.len(),
            lock.definitions.len(),
            record.nodes,
            lock.nodes,
        ));
    }
}

#[test]
fn verified_nested_lock_release_counts_scale_with_actual_exits() {
    let mut previous = None;
    for n in [8, 16, 32, 64] {
        let declarations = (0..n)
            .map(|i| format!("let m{i}=Mutex::new(0);"))
            .collect::<String>();
        let acquisitions = (0..n)
            .map(|i| format!("lock m{i} as v{i} invariant v{i}>=0 {{"))
            .collect::<String>();
        let close = "}".repeat(n);
        let proof = summary(&format!(
            "@verified(heap) fn f()->i64 {{{declarations}{acquisitions}{close}return 0;}}"
        ));
        assert_eq!(
            proof
                .sites
                .iter()
                .filter(|s| s.kind == "lock invariant on release")
                .count(),
            n
        );
        assert_eq!(
            proof.definitions.matches("(define-fun lock_inv_").count(),
            n
        );
        if let Some((bytes, nodes)) = previous {
            assert!(proof.definitions.len() < bytes * 3);
            assert!(proof.nodes < nodes * 3);
        }
        println!(
            "nested={n} bytes={} nodes={}",
            proof.definitions.len(),
            proof.nodes
        );
        previous = Some((proof.definitions.len(), proof.nodes));
    }
}
