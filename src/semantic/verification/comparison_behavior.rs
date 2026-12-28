//! Result comparison reuses the verifier's checked arithmetic and symbolic bodies.
use super::*;

#[derive(Debug, Clone, Serialize)]
pub struct BehaviorResult {
    pub status: BehaviorEquivalence,
    pub contracts_unchanged: bool,
    pub reason: Option<String>,
    /// SMT get-value response from one model, including both named results.
    pub counterexample: Option<String>,
    pub input_symbols: BTreeMap<String, String>,
}
impl Default for BehaviorResult {
    fn default() -> Self {
        Self::unavailable(
            BehaviorEquivalence::Unsupported,
            "requires matching @pure @verified declarations with changed bodies",
        )
    }
}
impl BehaviorResult {
    fn unavailable(status: BehaviorEquivalence, reason: impl Into<String>) -> Self {
        Self {
            contracts_unchanged: false,
            status,
            reason: Some(reason.into()),
            counterexample: None,
            input_symbols: BTreeMap::new(),
        }
    }
}
#[derive(Debug, Default, Clone, Serialize)]
pub struct BehaviorWork {
    pub queries: usize,
    pub encoded_bytes: usize,
    pub cache_hits: usize,
}

struct Revision<'a> {
    model_identity: String,
    functions: Vec<&'a FunctionDecl>,
    names: HashMap<&'a str, usize>,
    data: DataTypes<'a>,
}
impl<'a> Revision<'a> {
    fn new(snapshot: &'a Snapshot, namespace: &'static str) -> Self {
        let functions: Vec<_> = snapshot
            .program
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
        let names = functions
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.as_str(), i))
            .collect();
        let data = DataTypes {
            symbol_namespace: namespace,
            targets: Some(&snapshot.targets),
            models: snapshot.models.models.clone(),
            bindings: snapshot.models.bindings.clone(),
            ..Default::default()
        };
        Self {
            model_identity: digest(&snapshot.models.definitions),
            functions,
            names,
            data,
        }
    }
}

pub fn compare_behavior(
    a: &Snapshot,
    b: &Snapshot,
    options: &Options,
    cache: &mut ProofCache,
) -> (BTreeMap<String, BehaviorResult>, BehaviorWork) {
    let _scope = service::Scope::current()
        .is_none()
        .then(service::Scope::begin);
    let scope = service::Scope::current().expect("behavior comparison scope");
    scope.inherit(&a.service);
    scope.inherit(&b.service);
    let old: BTreeMap<_, _> = a
        .program
        .items
        .iter()
        .filter_map(|i| {
            if let Item::Function(f) = i {
                Some((f.name.as_str(), f))
            } else {
                None
            }
        })
        .collect();
    let new: BTreeMap<_, _> = b
        .program
        .items
        .iter()
        .filter_map(|i| {
            if let Item::Function(f) = i {
                Some((f.name.as_str(), f))
            } else {
                None
            }
        })
        .collect();
    let reports_a: BTreeMap<_, _> = a
        .verification
        .reports
        .iter()
        .map(|r| (r.function.as_str(), &r.status))
        .collect();
    let reports_b: BTreeMap<_, _> = b
        .verification
        .reports
        .iter()
        .map(|r| (r.function.as_str(), &r.status))
        .collect();
    let revisions = [Revision::new(a, "old"), Revision::new(b, "new")];
    let mut work = BehaviorWork::default();
    let mut results = BTreeMap::new();
    let mut engine = None;
    for (name, fa) in old {
        let Some(fb) = new.get(name) else {
            continue;
        };
        if canonical(&fa.body) == canonical(&fb.body) {
            continue;
        }
        let mut result = BehaviorResult::default();
        if [fa, *fb]
            .iter()
            .any(|f| has(f, EffectContractKind::VerificationHeap))
        {
            results.insert(
                name.to_owned(),
                BehaviorResult::unavailable(
                    BehaviorEquivalence::Unsupported,
                    "heap verification is outside result comparison",
                ),
            );
            continue;
        }
        if [fa, *fb]
            .iter()
            .any(|f| !has(f, EffectContractKind::Verified) || !has(f, EffectContractKind::Pure))
        {
            results.insert(name.to_owned(), result);
            continue;
        }
        let unsupported = if [fa, *fb]
            .iter()
            .any(|f| has(f, EffectContractKind::VerificationHeap))
        {
            Some("heap verification is outside result comparison")
        } else if signature(fa) != signature(fb) {
            Some("signature changed")
        } else if a.data_digest != b.data_digest || a.models.definitions != b.models.definitions {
            Some("immutable data definitions changed")
        } else {
            None
        };
        if let Some(reason) = unsupported {
            result.reason = Some(reason.into());
        } else if !a.errors.is_empty()
            || !b.errors.is_empty()
            || a.purity_losses.contains(name)
            || b.purity_losses.contains(name)
            || reports_a.get(name) != Some(&&Status::Proven)
            || reports_b.get(name) != Some(&&Status::Proven)
        {
            result = BehaviorResult::unavailable(
                BehaviorEquivalence::Unknown,
                "both implementation proofs must be PROVEN",
            );
        } else {
            result = match query(
                a,
                fa,
                fb,
                &revisions,
                options,
                cache,
                &mut work,
                &mut engine,
            ) {
                Ok(r) => r,
                Err(e) => BehaviorResult::unavailable(
                    BehaviorEquivalence::Unknown,
                    e.message.into_owned(),
                ),
            };
        }
        result.contracts_unchanged = contract_digest(fa) == contract_digest(fb);
        results.insert(name.to_owned(), result);
    }
    if !scope.receipt().usable() {
        for result in results.values_mut() {
            *result = BehaviorResult::unavailable(
                BehaviorEquivalence::Unknown,
                "verification evidence unavailable",
            );
        }
    }
    (results, work)
}

#[allow(
    clippy::too_many_arguments,
    reason = "paired isolated snapshots share only positional inputs and a request cache"
)]
fn query(
    a: &Snapshot,
    fa: &FunctionDecl,
    fb: &FunctionDecl,
    revisions: &[Revision; 2],
    options: &Options,
    cache: &mut ProofCache,
    work: &mut BehaviorWork,
    engine: &mut Option<VerificationResult<solver::Solver>>,
) -> VerificationResult<BehaviorResult> {
    let key = digest(
        &json!({
            "schema": "behavior-v1",
            "invocation": service::Scope::current().expect("comparison scope").invocation(),
            "solver": options.solver.as_os_str().as_encoded_bytes(),
            "version": solver::VERSION,
            "timeout": options.timeout_ms,
            "resources": options.resource_limit,
            "data": revisions[0].model_identity,
            "old": canonical(fa), "new": canonical(fb),
        })
        .to_string(),
    );
    let owner = format!("behavior:{}", fa.name);
    let mut inputs = Vec::new();
    let mut symbols = BTreeMap::new();
    let mut domain = vec!["true".to_owned()];
    let mut declarations = String::new();
    for (i, p) in fa.params.iter().enumerate() {
        let input = format!("input_{i}");
        declarations += &format!("(declare-const {input} {})\n", sort(&p.ty)?);
        domain.push(super::super::data::domain(&p.ty, &input));
        symbols.insert(input.clone(), p.name.clone());
        inputs.push(input);
    }
    let args = inputs.clone();
    for (f, namespace) in [(fa, "old"), (fb, "new")] {
        let id = format!("{namespace}{}", symbol(f));
        for suffix in ["pre", "pre_safe", "safe", "post_safe", "assume"] {
            domain.push(application(&format!("f{id}_{suffix}"), &args));
        }
        declarations += &format!(
            "(define-fun {namespace}_result () {} {})\n",
            sort(&f.return_type)?,
            application(&format!("f{id}_value"), &args)
        );
        inputs.push(format!("{namespace}_result"));
    }
    if let Some((obligations, _)) = cache.get(&owner, &key) {
        work.cache_hits += 1;
        let o = &obligations[0];
        return Ok(BehaviorResult {
            contracts_unchanged: false,
            status: if o.solver_result == "unsat" {
                BehaviorEquivalence::Proven
            } else {
                BehaviorEquivalence::Different
            },
            reason: None,
            counterexample: o.counterexample_candidate.clone(),
            input_symbols: symbols,
        });
    }
    let mut definitions = String::new();
    for (revision, f) in revisions.iter().zip([fa, fb]) {
        let summary = encode(
            revision.names[f.name.as_str()],
            &revision.functions,
            &revision.names,
            &revision.data,
        )?;
        if !summary.dependencies.is_empty()
            || !summary.contract_dependencies.is_empty()
            || !summary.loop_symbols.is_empty()
            || AstWalk::new(AstEvent::Block(&f.body))
                .any(|e| matches!(e, AstEvent::Stmt(Stmt::While(_) | Stmt::For(_))))
        {
            return Ok(BehaviorResult::unavailable(
                BehaviorEquivalence::Unknown,
                "abstract call or loop summary cannot establish a concrete result difference",
            ));
        }
        definitions += &summary.definitions;
    }
    work.encoded_bytes += definitions.len();
    let solver = engine
        .get_or_insert_with(|| {
            let mut solver = solver::Solver::start(options)?;
            solver.exchange(&format!(
                "{PRELUDE}(set-option :rlimit {})\n{}",
                options.resource_limit, a.models.definitions
            ))?;
            Ok(solver)
        })
        .as_mut()
        .map_err(|e| e.clone())?;
    solver.exchange(&format!("(push 1)\n{definitions}{declarations}"))?;
    work.queries += 1;
    let (answer, counterexample) = solver.query(
        &format!("(and {} (not (= old_result new_result)))", domain.join(" ")),
        &inputs,
    )?;
    solver.exchange("(pop 1)\n")?;
    if answer == Answer::Unknown {
        return Ok(BehaviorResult::unavailable(
            BehaviorEquivalence::Unknown,
            "solver returned UNKNOWN",
        ));
    }
    cache.insert(
        owner,
        key,
        vec![Obligation {
            kind: "behavior".into(),
            solver_result: answer.as_str().into(),
            expected_solver_result: "unsat".into(),
            counterexample_candidate: counterexample.clone(),
            presentation: None,
        }],
        definitions.len(),
    );
    Ok(BehaviorResult {
        contracts_unchanged: false,
        status: if answer == Answer::Unsat {
            BehaviorEquivalence::Proven
        } else {
            BehaviorEquivalence::Different
        },
        reason: None,
        counterexample,
        input_symbols: symbols,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::verification::tests::{options, parse};
    fn check(old: &str, new: &str, expected: BehaviorEquivalence) {
        let _request = service::Scope::begin();
        let mut cache = ProofCache::default();
        let a = capture(parse(old), &options(), &mut cache);
        let b = capture(parse(new), &options(), &mut cache);
        let (results, work) = compare_behavior(&a, &b, &options(), &mut cache);
        assert_eq!(results["f"].status, expected, "{old} => {new}: {results:?}");
        assert!(work.queries <= 1);
        if expected == BehaviorEquivalence::Different {
            let model = results["f"].counterexample.as_ref().unwrap();
            assert!(model.contains("old_result") && model.contains("new_result"));
        }
        let (again, second) = compare_behavior(&a, &b, &options(), &mut cache);
        assert_eq!(again["f"].status, expected);
        assert_eq!(second.queries, 0);
        assert_eq!(second.cache_hits, work.queries);
    }
    #[test]
    fn behavior_result_scalar_perspectives() {
        use BehaviorEquivalence::*;
        for (old, new, expected) in [
            ("x*x+1", "x*x+2", Different),
            ("x*2", "x+x", Proven),
            ("x+1", "1+x", Proven),
            ("x-1", "x+1", Different),
            ("x/2", "x/3", Different),
            ("x%2", "x%3", Different),
            ("x*1", "x+0", Proven),
            ("0", "x-x", Proven),
        ] {
            let f = |body| {
                format!(
                    "@pure @verified fn f(x:i64)->i64 requires x>=0 && x<100 ensures result>=-1 {{ return {body}; }}"
                )
            };
            check(&f(old), &f(new), expected);
        }
        for (old, new, expected) in [
            ("x>0", "0<x", Proven),
            ("x>=0", "x>0", Different),
            ("x==0", "!(x!=0)", Proven),
        ] {
            let f = |body| format!("@pure @verified fn f(x:i64)->bool {{return {body};}}");
            check(&f(old), &f(new), expected);
        }
        check(
            "@pure @verified fn f(x:i64)->i64 {if x>0 {return x;} return 0;}",
            "@pure @verified fn f(x:i64)->i64 {if x<=0 {return 0;} return x;}",
            Proven,
        );
        check(
            "@pure @verified fn f(x:i64)->i64 requires x==0 {return x;}",
            "@pure @verified fn f(x:i64)->i64 requires x==1 {return 1;}",
            Proven,
        );
        check(
            "@pure @verified fn f(x:i64)->i64 requires x>=0 ensures result>=0 {return x;}",
            "@pure @verified fn f(x:i64)->i64 requires x>0 ensures result>0 {return 1;}",
            Different,
        );
        check(
            "@pure @verified fn f(x:i64)->i64 {return x;}",
            "@pure @verified fn f(x:i64)->i64 {return x+1;}",
            Unknown,
        );
        check(
            "@pure @verified fn f()->String {return \"a\";}",
            "@pure @verified fn f()->String {return \"b\";}",
            Different,
        );
        check(
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 requires a.len()>0 {return a[0];}",
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 requires a.len()>0 {return 0;}",
            Different,
        );
    }
    #[test]
    fn behavior_result_uncertainty_controls() {
        use BehaviorEquivalence::*;
        for (old_attr, new_attr, expected) in [
            ("", "", Unsupported),
            ("@pure", "@pure @verified", Unsupported),
            ("@pure @verified", "@pure", Unsupported),
        ] {
            check(
                &format!("{old_attr} fn f()->i64 {{return 1;}}"),
                &format!("{new_attr} fn f()->i64 {{return 2;}}"),
                expected,
            );
        }
        check(
            "@pure @verified fn f(n:i64)->i64 requires n>=0 {let mut x=n; while x>0 invariant x>=0 variant x {x=x-1;} return x;}",
            "@pure @verified fn f(n:i64)->i64 requires n>=0 {return 0;}",
            Unknown,
        );
        check(
            "@pure @verified fn g()->i64 {return 1;} @pure @verified fn f()->i64 {return g();}",
            "@pure @verified fn g()->i64 {return 2;} @pure @verified fn f()->i64 {let x=g(); return x;}",
            Unknown,
        );
        check(
            "@pure @verified fn f<T>(x:T)->i64 {return 1;}",
            "@pure @verified fn f<T>(x:T)->i64 {return 2;}",
            Unknown,
        );
    }
    #[test]
    fn behavior_result_match_recursion_and_solver_unknown() {
        use BehaviorEquivalence::*;
        check(
            "@pure @verified fn f(x:bool)->i64 {return match x {true=>1,false=>2};}",
            "@pure @verified fn f(x:bool)->i64 {if x {return 1;} return 2;}",
            Proven,
        );
        check(
            "@pure @verified fn f(x:i64)->i64 requires x>=0 {if x==0 {return 0;} return f(x-1);}",
            "@pure @verified fn f(x:i64)->i64 requires x>=0 {if x==0 {return 1;} return f(x-1);}",
            Unknown,
        );
        let mut cache = ProofCache::default();
        let a = capture(
            parse("@pure @verified fn f(x:i64)->i64 requires x>=0 && x<100 {return x*x+1;}"),
            &options(),
            &mut cache,
        );
        let b = capture(
            parse("@pure @verified fn f(x:i64)->i64 requires x>=0 && x<100 {return x*x+2;}"),
            &options(),
            &mut cache,
        );
        let limited = Options {
            resource_limit: 1,
            ..options()
        };
        let (results, _) = compare_behavior(&a, &b, &limited, &mut cache);
        assert_eq!(results["f"].status, Unknown);
        assert!(results["f"].reason.is_some());
    }

    #[test]
    fn behavior_result_nested_data_and_heap_controls() {
        use BehaviorEquivalence::*;
        for (declarations, ty) in [
            ("enum Box {Wrap(i64),Empty}", "FrozenArray<Box>"),
            ("enum Box {Wrap(FrozenArray<i64>),Empty}", "Box"),
        ] {
            let old = format!("{declarations} @pure @verified fn f(x:{ty})->i64 {{return 0;}}");
            check(&old, &old.replace("return 0", "return 1"), Different);
        }
        check(
            "class Cell {pub value:i64;} @verified(heap) fn f()->i64 {let c=new Cell(1); return c.value;}",
            "class Cell {pub value:i64;} @verified(heap) fn f()->i64 {let c=new Cell(2); return c.value;}",
            Unsupported,
        );
        check(
            "enum Box {A,B} @pure @verified fn f(x:Box)->i64 {return 0;}",
            "enum Box {A,B,C} @pure @verified fn f(x:Box)->i64 {return 1;}",
            Unsupported,
        );
        check(
            "fn before()->i64 {return 9;} @pure @verified fn f()->i64 {return 0;} fn after()->i64 {return 8;}",
            "fn before()->i64 {return 9;} @pure @verified fn f()->i64 {return 1;} fn after()->i64 {return 8;}",
            Different,
        );
    }

    #[test]
    fn behavior_result_scaling() {
        let _request = service::Scope::begin();
        for depth in [4, 8, 16] {
            for fanout in [1, 4, 8] {
                let old = (0..fanout)
                    .map(|i| {
                        format!(
                            "@pure @verified fn f{i}(x:i64)->i64 {{return x{};}}",
                            "+0".repeat(depth)
                        )
                    })
                    .collect::<String>();
                let new = old.replace("+0", "*1");
                let mut cache = ProofCache::default();
                let a = capture(parse(&old), &options(), &mut cache);
                let b = capture(parse(&new), &options(), &mut cache);
                let (results, work) = compare_behavior(&a, &b, &options(), &mut cache);
                assert!(
                    results
                        .values()
                        .all(|r| r.status == BehaviorEquivalence::Proven),
                    "{results:?}"
                );
                assert_eq!(work.queries, fanout);
                eprintln!(
                    "behavior depth={depth} fanout={fanout} queries={} encoded_bytes={} retained_results={}",
                    work.queries,
                    work.encoded_bytes,
                    results.len()
                );
                let (_, cached) = compare_behavior(&a, &b, &options(), &mut cache);
                assert_eq!(cached.queries, 0);
                assert_eq!(cached.cache_hits, fanout);
            }
        }
    }

    #[test]
    fn behavior_result_cache_is_invocation_local() {
        let mut cache = ProofCache::default();
        let a = capture(
            parse("@pure @verified fn f()->i64 {return 1;}"),
            &options(),
            &mut cache,
        );
        let b = capture(
            parse("@pure @verified fn f()->i64 {return 2;}"),
            &options(),
            &mut cache,
        );
        for _ in 0..2 {
            let _request = service::Scope::begin();
            let (_, work) = compare_behavior(&a, &b, &options(), &mut cache);
            assert_eq!(work.queries, 1);
            assert_eq!(work.cache_hits, 0);
        }
    }

    #[test]
    fn behavior_result_unchanged_does_not_query() {
        let mut cache = ProofCache::default();
        let a = capture(
            parse("@pure @verified fn f()->i64 {return 1;}"),
            &options(),
            &mut cache,
        );
        let (r, work) = compare_behavior(&a, &a, &options(), &mut cache);
        assert!(r.is_empty());
        assert_eq!(work.queries, 0);
    }
}
