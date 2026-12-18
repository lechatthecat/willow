//! Recovery must preserve independent proofs and fail closed on invalid dependencies.
use super::*;
use crate::semantic::TypeChecker;
const TASK_ERROR: &str = "fn invoke(f: fn() -> i64) -> i64 { return f(); } fn broken() { let mut n = 0; let f = || { n = n + 1; return n; }; spawn invoke(f); }";
fn checked(source: &str) -> TypeChecker {
    let (program, errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = TypeChecker::new();
    checker.set_enforce_send_sync(true);
    checker.proofs.configure(Options {
        artifacts: None,
        ..Options::default()
    });
    checker.check_program(&program);
    checker
}
#[test]
fn proof_recovery_unrelated_task_error() {
    // Ten independent proof/effect shapes in each declaration order (20 perspectives).
    for (name, declaration) in [
        (
            "identity",
            "@effects(no_panic) fn safe(x:i64)->i64 {return x;}",
        ),
        ("constant", "@effects(no_panic) fn safe()->i64 {return 1;}"),
        (
            "increment",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return x+1;}",
        ),
        (
            "subtraction",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>0 {return x-1;}",
        ),
        (
            "multiply",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return x*2;}",
        ),
        (
            "division",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>0 {return 100/x;}",
        ),
        (
            "remainder",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>0 {return 100%x;}",
        ),
        (
            "branch",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 {if x<100 {return x+1;} return x;}",
        ),
        (
            "helper",
            "@pure fn helper(x:i64)->i64 {return x+1;} @pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return helper(x);}",
        ),
        (
            "postcondition",
            "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 ensures result==x+1 {return x+1;}",
        ),
    ] {
        for reverse in [false, true] {
            let source = if reverse {
                format!("{declaration} {TASK_ERROR}")
            } else {
                format!("{TASK_ERROR} {declaration}")
            };
            let checker = checked(&source);
            assert!(
                checker.errors.iter().any(|d| d.code == ErrorCode::E2402),
                "{name}: {:?}",
                checker.errors
            );
            assert!(
                checker
                    .errors
                    .iter()
                    .all(|d| d.severity != Severity::Error || d.code == ErrorCode::E2402),
                "{name} {reverse}: {:?}",
                checker.errors
            );
            for report in &checker.proofs.reports().reports {
                assert_eq!(report.status, Status::Proven, "{name}: {report:?}");
            }
        }
    }
}
#[test]
fn proof_recovery_invalid_dependencies_and_independent_violations() {
    for helper in [false, true] {
        let bad = "let bad:i64 = true;";
        let functions = if helper {
            format!(
                "@pure fn leaf(x:i64)->i64 {{{bad} return x;}} @pure fn middle(x:i64)->i64 {{return leaf(x);}} @pure @verified @effects(no_panic) fn broken(x:i64)->i64 requires x>=0 && x<100 {{return middle(x)+1;}}"
            )
        } else {
            format!(
                "@pure @verified @effects(no_panic) fn broken(x:i64)->i64 requires x>=0 && x<100 {{{bad} return x+1;}}"
            )
        };
        let checker = checked(&format!(
            "{functions} @pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {{return x+1;}} @effects(no_panic) fn violation() {{panic(\"real\");}}"
        ));
        let errors = &checker.errors;
        let cascade = errors
            .iter()
            .find(|d| d.code == ErrorCode::E2610 && d.message.contains("`broken`"))
            .unwrap();
        assert!(
            cascade.cause.is_none(),
            "a proof blocker is not an established effect cause: {cascade:?}"
        );
        assert!(errors.iter().any(|d| d.code == ErrorCode::E0201));
        assert!(
            checker
                .proofs
                .reports()
                .reports
                .iter()
                .find(|r| r.function == "broken")
                .unwrap()
                .blocked_by
                .is_some()
        );
        let independent = errors
            .iter()
            .find(|d| d.code == ErrorCode::E2610 && d.message.contains("`violation`"))
            .unwrap();
        assert!(independent.cause.is_none());
        assert!(
            !errors
                .iter()
                .any(|d| d.code == ErrorCode::E2610 && d.message.contains("`safe`")),
            "{errors:?}"
        );
        let reports = &checker.proofs.reports().reports;
        assert_eq!(
            reports
                .iter()
                .find(|r| r.function == "broken")
                .unwrap()
                .status,
            Status::Unknown
        );
        assert_eq!(
            reports
                .iter()
                .find(|r| r.function == "safe")
                .unwrap()
                .status,
            Status::Proven
        );
    }
}
#[test]
fn proof_recovery_real_violations_survive_unrelated_errors() {
    for body in ["return x+1;", "return 100/x;"] {
        let checker = checked(&format!(
            "{TASK_ERROR} @pure @verified @effects(no_panic) fn violation(x:i64)->i64 {{{body}}}"
        ));
        assert!(
            checker.errors.iter().any(|d| d.code == ErrorCode::E2630),
            "{:?}",
            checker.errors
        );
        let effect = checker
            .errors
            .iter()
            .find(|d| d.code == ErrorCode::E2610)
            .unwrap();
        assert!(effect.cause.is_none(), "{effect:?}");
    }
}

#[test]
fn proof_recovery_method_body_does_not_poison_free_proofs() {
    let source = "fn invoke(f:fn()->i64)->i64 {return f();} class C {pub fn broken(self) {let mut n=0; let f=||{n=n+1; return n;}; spawn invoke(f);}} @pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return x+1;}";
    let checker = checked(source);
    assert!(checker.errors.iter().any(|d| d.code == ErrorCode::E2402));
    assert!(
        !checker.errors.iter().any(|d| d.code == ErrorCode::E2610),
        "{:?}",
        checker.errors
    );
}
#[test]
fn proof_recovery_attribution_bounds_and_fail_closed() {
    use crate::diagnostics::{FileId, Label};
    use prior_errors::{LOOKUPS, PriorErrors};
    for n in [16usize, 64, 256] {
        let source: String = (0..n)
            .map(|i| format!("fn function_{i}()->i64 {{return 1;}} "))
            .collect();
        let (mut program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut diagnostics = Vec::new();
        for item in &program.items {
            let Item::Function(f) = item else {
                unreachable!()
            };
            diagnostics.push(
                Diagnostic::new(Severity::Error, ErrorCode::E2402, "root")
                    .with_label(Label::primary(f.body.span, "")),
            );
        }
        LOOKUPS.with(|work| work.set(0));
        let prior = PriorErrors::new(&program, &diagnostics);
        let work = LOOKUPS.with(|work| work.get());
        assert!(work <= n * (n.ilog2() as usize + 2), "{n}: {work}");
        for i in 0..n {
            assert!(prior.blocks(&format!("function_{i}")));
        }
        assert!(!prior.blocks("independent"));
        eprintln!("recovery attribution: functions={n}, roots={n}, comparisons={work}");
        // Cloned/specialized bodies share source ranges and must all fail closed.
        let Item::Function(mut duplicate) = program.items[0].clone() else {
            unreachable!()
        };
        duplicate.name = "specialized".into();
        program.items.push(Item::Function(duplicate));
        let prior = PriorErrors::new(&program, &diagnostics[..1]);
        assert!(prior.blocks("function_0") && prior.blocks("specialized"));
        assert!(!prior.blocks("function_1"));
        // A different file must not accidentally match an equal byte range.
        let mut global = diagnostics[0].clone();
        global.labels[0].span.file_id = FileId(99);
        assert!(PriorErrors::new(&program, &[global]).blocks("function_1"));
        assert!(
            PriorErrors::new(
                &program,
                &[Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    "unlocated"
                )]
            )
            .blocks("function_1")
        );
        let mut warning = diagnostics[0].clone();
        warning.severity = Severity::Warning;
        assert!(!PriorErrors::new(&program, &[warning]).any());
    }
}

#[test]
fn proof_recovery_cause_survives_cache_coordinate_remapping() {
    use crate::diagnostics::{Label, diagnostic::DiagnosticCause};
    let source = "fn broken()->i64 {let bad:i64=true; return 1;}";
    let before = tests::parse(source);
    let mut after = tests::parse(&format!("\n// relocated\n{source}"));
    let Item::Function(old) = &before.items[0] else {
        unreachable!()
    };
    let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E2610, "blocked proof")
        .with_label(Label::primary(old.span, ""));
    diagnostic.cause = Some(DiagnosticCause {
        code: ErrorCode::E0201,
        span: old.body.stmts[0].span(),
    });
    let wire = serde_json::to_vec(&diagnostic).unwrap();
    let cached: Diagnostic = serde_json::from_slice(&wire).unwrap();
    let mut correspondence = crate::compiler_db::syntax::Correspondence::default();
    correspondence.reconcile(&before, &mut after);
    let remapped: Diagnostic = correspondence.remap(&cached).unwrap();
    let Item::Function(new) = &after.items[0] else {
        unreachable!()
    };
    assert_eq!(remapped.cause.unwrap().span, new.body.stmts[0].span());
    assert_ne!(remapped.cause, diagnostic.cause);
    assert!(
        serde_json::to_value(remapped.public_view())
            .unwrap()
            .get("cause")
            .is_none()
    );
}
#[test]
fn proof_recovery_proof_cache_never_admits_invalid_bodies() {
    let _invocation = crate::semantic::verification::service::Scope::begin();
    let valid = "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return x+1;}";
    let bad = "@pure @verified @effects(no_panic) fn broken(x:i64)->i64 requires x>=0 && x<100 {let bad:i64=true; return x+1;}";
    let mut cache = ProofCache::default();
    for source in [
        format!("{valid} {bad}"),
        format!("{valid} {bad}"),
        format!("{valid} {}", bad.replace("true", "1")),
        format!("{valid} {bad}"),
    ] {
        let program = tests::parse(&source);
        let mut checker = TypeChecker::new();
        checker.proofs.configure(Options {
            artifacts: None,
            ..Options::default()
        });
        checker.proofs.replace_cache(cache);
        checker.check_program(&program);
        let reports = &checker.proofs.reports().reports;
        assert_eq!(
            reports
                .iter()
                .find(|r| r.function == "safe")
                .unwrap()
                .status,
            Status::Proven
        );
        assert_eq!(
            reports
                .iter()
                .find(|r| r.function == "broken")
                .unwrap()
                .status,
            if source.contains("true") {
                Status::Unknown
            } else {
                Status::Proven
            }
        );
        cache = checker.proofs.replace_cache(ProofCache::default());
    }
    assert!(
        cache.hits >= 3,
        "unrelated proof should be reused: {cache:?}"
    );
}

#[test]
fn proof_recovery_dependency_propagation_is_linear() {
    for n in [4usize, 16, 64] {
        for chain in [false, true] {
            let mut source = "@pure fn leaf(x:i64)->i64 {let bad:i64=true; return x;}".to_owned();
            for i in 0..n {
                let target = if chain && i > 0 {
                    format!("caller_{}", i - 1)
                } else {
                    "leaf".into()
                };
                source += &format!(
                    "@pure @verified @effects(no_panic) fn caller_{i}(x:i64)->i64 requires x>=0 && x<100 {{return {target}(x);}}"
                );
            }
            prior_errors::EDGES.with(|work| work.set(0));
            let checker = checked(&source);
            let work = prior_errors::EDGES.with(|work| work.get());
            assert!(work <= n, "{chain} {n}: {work}");
            let reports = &checker.proofs.reports().reports;
            assert_eq!(reports.len(), n);
            assert!(
                reports
                    .iter()
                    .all(|r| r.status == Status::Unknown && r.blocked_by.is_some())
            );
            let root = reports[0].blocked_by;
            assert!(reports.iter().all(|r| r.blocked_by == root));
            eprintln!("recovery dependency: chain={chain}, callers={n}, edge_visits={work}");
        }
    }
}

#[test]
fn proof_recovery_independent_panic_is_not_a_type_error_cascade() {
    for body in [
        "panic(\"real\"); return x;",
        "let y = x+1; panic(\"real\"); return y;",
        "panic(\"real\"); return x+1;",
    ] {
        for invalid in [true, false] {
            let value = if invalid { "true" } else { "1" };
            let checker = checked(&format!(
                "@pure @verified @effects(no_panic) fn bad(x:i64)->i64 {{let bad:i64={value}; {body}}}"
            ));
            assert_eq!(
                checker.errors.iter().any(|d| d.code == ErrorCode::E0201),
                invalid
            );
            let effect = checker
                .errors
                .iter()
                .find(|d| d.code == ErrorCode::E2610)
                .unwrap();
            assert!(effect.cause.is_none(), "{body}: {effect:?}");
        }
    }
}

#[test]
fn proof_recovery_missing_solver_preserves_failure_root() {
    let source = "@pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return x+1;}";
    let mut checker = TypeChecker::new();
    checker.proofs.configure(Options {
        solver: "/definitely/missing/z3".into(),
        artifacts: None,
        ..Options::default()
    });
    checker.check_program(&tests::parse(source));
    let root = checker
        .errors
        .iter()
        .find(|d| d.code == ErrorCode::E2632)
        .unwrap();
    let effect = checker
        .errors
        .iter()
        .find(|d| d.code == ErrorCode::E2610)
        .unwrap();
    let cause = effect
        .cause
        .expect("unavailable solver is the proof failure root");
    assert_eq!(cause.code, root.code);
    assert_eq!(Some(cause.span), root.primary_span());
    assert!(root.cause.is_none());
    assert_eq!(
        checker.proofs.reports().reports[0].purity["status"],
        "PROVEN"
    );
    assert!(
        !checked(source)
            .errors
            .iter()
            .any(|d| d.severity == Severity::Error)
    );
}

#[test]
fn proof_recovery_solver_root_reaches_local_callers() {
    for n in [1usize, 8, 32] {
        let mut source = "@pure @verified @effects(no_panic) fn leaf(x:i64)->i64 requires x>=0 && x<100 ensures result==x+1 {return x+1;}".to_owned();
        for i in 0..n {
            source += &format!(
                "@pure @verified @effects(no_panic) fn caller_{i}(x:i64)->i64 requires x>=0 && x<100 {{return leaf(x);}}"
            );
        }
        let mut checker = TypeChecker::new();
        checker.proofs.configure(Options {
            solver: "/definitely/missing/z3".into(),
            artifacts: None,
            ..Options::default()
        });
        checker.check_program(&tests::parse(&source));
        let roots: Vec<_> = checker
            .errors
            .iter()
            .filter(|d| d.code == ErrorCode::E2632)
            .collect();
        assert_eq!(roots.len(), 1, "{:?}", checker.errors);
        let effects: Vec<_> = checker
            .errors
            .iter()
            .filter(|d| d.code == ErrorCode::E2610)
            .collect();
        assert_eq!(effects.len(), n + 1);
        for effect in effects {
            let cause = effect.cause.unwrap();
            assert_eq!(cause.code, roots[0].code);
            assert_eq!(Some(cause.span), roots[0].primary_span());
        }
        assert!(!checker.errors.iter().any(|d| d.code == ErrorCode::E2631));
        assert!(
            checker
                .proofs
                .reports()
                .reports
                .iter()
                .filter(|r| r.function != "leaf")
                .all(|r| r
                    .unknown_reasons
                    .iter()
                    .any(|reason| reason.contains("infrastructure")))
        );
    }
}

#[test]
fn proof_recovery_arithmetic_violation_does_not_inherit_unrelated_error() {
    // Unconditional faults, data-dependent hazards and proof failures are
    // independent of an unrelated initializer error in the same function.
    for expression in [
        "100/0",
        "100%0",
        "x/0",
        "x%0",
        "100/(2-2)",
        "100%(2-2)",
        "(-9223372036854775807-1)/(-1)",
        "(-9223372036854775807-1)%(-1)",
        "x+1",
        "100/x",
        "x%(-1)",
        "x*2",
    ] {
        for value in ["true", "1"] {
            let checker = checked(&format!(
                "@pure @verified @effects(no_panic) fn bad(x:i64)->i64 {{let bad:i64={value}; return {expression};}}"
            ));
            assert_eq!(
                checker.errors.iter().any(|d| d.code == ErrorCode::E0201),
                value == "true",
                "{:?}",
                checker.errors
            );
            let effect = checker
                .errors
                .iter()
                .find(|d| d.code == ErrorCode::E2610)
                .unwrap();
            assert!(effect.cause.is_none(), "{expression} {value}: {effect:?}");
            if expression.ends_with("/0")
                || expression.ends_with("%0")
                || expression.contains("2-2")
            {
                assert!(
                    checker.errors.iter().any(|d| d.code == ErrorCode::E0202),
                    "{:?}",
                    checker.errors
                );
            }
        }
    }
}

#[test]
fn proof_recovery_arithmetic_in_helper_does_not_inherit_unrelated_error() {
    for expression in ["100/0", "100%0", "x+1", "100/x"] {
        for value in ["true", "1"] {
            for early_error in [false, true] {
                let assignment = format!("let bad:i64={value};");
                let operation = format!("let result={expression};");
                let body = if early_error {
                    format!("{assignment}{operation}")
                } else {
                    format!("{operation}{assignment}")
                };
                let checker = checked(&format!(
                    "@pure fn leaf(x:i64)->i64 {{{body} return result;}} @pure @verified @effects(no_panic) fn bad(x:i64)->i64 {{return leaf(x);}}"
                ));
                let effect = checker
                    .errors
                    .iter()
                    .find(|d| d.code == ErrorCode::E2610)
                    .unwrap();
                assert!(
                    effect.cause.is_none(),
                    "{expression} {value} {early_error}: {effect:?}"
                );
                assert_eq!(
                    checker.errors.iter().any(|d| d.code == ErrorCode::E0201),
                    value == "true"
                );
            }
        }
    }
}
