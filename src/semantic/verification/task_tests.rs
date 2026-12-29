//! Ordinary calls complete in the current task; no async/await AST remains.
//! These tests exercise the checked entry point, including implied purity.
use super::*;
use crate::semantic::TypeChecker;

fn checked(source: &str, options: Options) -> (Vec<Diagnostic>, Verification) {
    let program = tests::parse(source);
    let mut checker = TypeChecker::new();
    checker.proofs.configure(options);
    checker.check_module_program(&program);
    let reports = checker.proofs.take_reports();
    (checker.errors, reports)
}

#[test]
fn verified_task_value_and_modular_perspectives() {
    use Status::*;
    for (label, source, expected) in [
        (
            "identity",
            "@verified fn f(x:i64)->i64 ensures result==x {return x;}",
            Proven,
        ),
        (
            "boolean",
            "@verified fn f(x:bool)->bool ensures result==!x {return !x;}",
            Proven,
        ),
        (
            "bounded arithmetic",
            "@verified fn f(x:i64)->i64 requires x>=0 && x<100 ensures result==x+1 {return x+1;}",
            Proven,
        ),
        (
            "branches",
            "@verified fn f(x:i64)->i64 ensures result>=0 {if x>0 {return x;} return 0;}",
            Proven,
        ),
        (
            "wrong postcondition",
            "@verified fn f(x:i64)->i64 ensures result>x {return x;}",
            Counterexample,
        ),
        (
            "overflow",
            "@verified fn f(x:i64)->i64 {return x+1;}",
            Counterexample,
        ),
        (
            "division",
            "@verified fn f(x:i64)->i64 {return 1/x;}",
            Counterexample,
        ),
        (
            "vacuous",
            "@verified fn f()->i64 requires false {return 0;}",
            VacuousPrecondition,
        ),
        (
            "unsupported scalar",
            "@verified fn f(x:f64)->f64 {return x;}",
            Unknown,
        ),
        (
            "recursive",
            "@verified fn f(x:i64)->i64 {return f(x);}",
            Unknown,
        ),
        (
            "missing invariant",
            "@verified fn f()->i64 {while false {} return 0;}",
            Unknown,
        ),
        (
            "loop termination",
            "@verified fn f(n:i64)->i64 requires n>=0 ensures result==0 {let mut i=n; while i>0 invariant i>=0 variant i {i=i-1;} return i;}",
            Proven,
        ),
        (
            "invalid variant",
            "@verified fn f(n:i64)->i64 requires n>0 {let mut i=n; while i>0 invariant i>=0 variant i {i=i;} return i;}",
            Counterexample,
        ),
        (
            "modular value",
            "@verified fn leaf(x:i64)->i64 ensures result==x {return x;} @verified fn f(x:i64)->i64 ensures result==x {return leaf(x);}",
            Proven,
        ),
        (
            "weak summary hides body",
            "@verified fn leaf(x:i64)->i64 ensures result>=x {return x;} @verified fn f(x:i64)->i64 ensures result==x {return leaf(x);}",
            Counterexample,
        ),
        (
            "callee precondition",
            "@verified fn leaf(x:i64)->i64 requires x>0 ensures result==x {return x;} @verified fn f(x:i64)->i64 {return leaf(x);}",
            Counterexample,
        ),
        (
            "guarded callee",
            "@verified fn leaf(x:i64)->i64 requires x>0 ensures result==x {return x;} @verified fn f(x:i64)->i64 requires x>0 ensures result==x {return leaf(x);}",
            Proven,
        ),
        (
            "helper panic safety",
            "@pure fn leaf(x:i64)->i64 {return 1/x;} @verified fn f(x:i64)->i64 {return leaf(x);}",
            Counterexample,
        ),
        (
            "failed dependency",
            "@verified fn leaf(x:i64)->i64 ensures result>x {return x;} @verified fn f(x:i64)->i64 {return leaf(x);}",
            Unknown,
        ),
        (
            "unknown dependency",
            "@verified fn leaf(x:i64)->i64 {return leaf(x);} @verified fn f(x:i64)->i64 {return leaf(x);}",
            Unknown,
        ),
        (
            "immutable input",
            "@verified fn f(xs:FrozenArray<i64>)->i64 requires xs.len()>0 ensures result==xs[0] {return xs[0];}",
            Proven,
        ),
        (
            "contract predicate",
            "@pure fn positive(x:i64)->bool {return x>0;} @verified fn f(x:i64)->i64 requires positive(x) ensures positive(result) {return x;}",
            Proven,
        ),
        (
            "external spawning",
            "@verified fn f(x:i64)->i64 ensures result==x {return x;} fn main(){let t=spawn f(42); println(t.join());}",
            Proven,
        ),
    ] {
        let (errors, verification) = checked(source, tests::options());
        let report = verification
            .reports
            .iter()
            .find(|r| r.function == "f")
            .unwrap();
        assert_eq!(report.status, expected, "{label}: {errors:?}; {report:?}");
        assert_eq!(
            errors.iter().any(|d| d.severity == Severity::Error),
            expected != Proven,
            "{label}: {errors:?}"
        );
        assert!(
            !errors.iter().any(|d| d.code == ErrorCode::E2610),
            "{label}: {errors:?}"
        );
        if label == "wrong postcondition" {
            let json = serde_json::to_value(report).unwrap();
            assert!(
                json.to_string()
                    .contains("willow.verification.presentation.v1")
            );
            assert!(
                report
                    .obligations
                    .iter()
                    .any(|o| o.counterexample_candidate.is_some())
            );
        }
    }
}

#[test]
fn verified_task_effects_reject_with_purity_diagnostic() {
    for (label, source) in [
        ("sleep", "@verified fn f()->i64 {sleep(0); return 0;}"),
        ("yield", "@verified fn f()->i64 {yield(); return 0;}"),
        (
            "receive",
            "@verified fn f(c:Channel<i64>)->i64 {return c.recv();}",
        ),
        (
            "send",
            "@verified fn f(c:Channel<i64>)->i64 {c.send(1); return 0;}",
        ),
        (
            "select",
            "@verified fn f(c:Channel<i64>)->i64 {select {let v=c.recv()=>{} sleep(1)=>{}} return 0;}",
        ),
        (
            "lock",
            "@verified fn f(m:Mutex<i64>)->i64 {lock m as n {let x=n;} return 0;}",
        ),
        (
            "task parameter",
            "@verified fn f(t:Task<i64>)->i64 {return t.join();}",
        ),
        (
            "cancel",
            "@verified fn f(t:&mut Task<i64>)->i64 {t.cancel(); return 0;}",
        ),
        (
            "spawn",
            "@verified fn leaf()->i64 {return 1;} @verified fn f()->i64 {let t=spawn leaf(); return t.join();}",
        ),
        (
            "transitive wait",
            "fn leaf()->i64 {sleep(0); return 0;} @verified fn f()->i64 {return leaf();}",
        ),
        (
            "transitive task wait",
            "fn leaf(t:Task<i64>)->i64 {return t.join();} @verified fn f(t:Task<i64>)->i64 {return leaf(t);}",
        ),
    ] {
        let (errors, verification) = checked(source, tests::options());
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E2610),
            "{label}: {errors:?}"
        );
        assert!(
            errors.iter().all(|d| d.severity != Severity::Error
                || matches!(
                    d.code,
                    ErrorCode::E2610 | ErrorCode::E2631 | ErrorCode::E2632
                )),
            "{label}: {errors:?}"
        );
        let target = verification
            .reports
            .iter()
            .find(|r| r.function == "f")
            .expect("target report");
        assert_ne!(target.status, Status::Proven, "{label}: {target:?}");
        if label == "spawn" {
            assert!(
                verification
                    .reports
                    .iter()
                    .any(|r| r.function == "leaf" && r.status == Status::Proven)
            );
        }
    }
}

#[test]
fn verified_task_solver_unknown_is_an_error() {
    let mut options = tests::options();
    options.resource_limit = 1;
    let (errors, verification) = checked(
        "@verified fn f(x:i64)->i64 requires x>=0 && x<100 ensures result==x*x {return x*x;}",
        options,
    );
    assert_eq!(verification.reports[0].status, Status::Unknown);
    assert!(
        errors
            .iter()
            .any(|d| d.code == ErrorCode::E2632 && d.severity == Severity::Error)
    );
}
