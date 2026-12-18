use super::*;
use crate::parser::ast::ExprKind;

fn parse(source: &str) -> Program {
    let (program, errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{errors:?}\n{source}");
    program
}
fn prove(source: &str) -> Verification {
    verify(
        &parse(source),
        &Options {
            artifacts: None,
            ..Options::default()
        },
        false,
    )
}

#[test]
fn verified_data_proof_perspectives() {
    use Status::*;
    let cases = [
        (
            "array length",
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 ensures result>=0 {return a.len();}",
            Proven,
        ),
        (
            "array read",
            "@pure @verified fn f(a:FrozenArray<i64>,i:i64)->i64 requires i>=0 && i<a.len() ensures result==a[i] {return a[i];}",
            Proven,
        ),
        (
            "bad array contract",
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 requires a.len()>0 ensures result==7 {return a[0];}",
            Counterexample,
        ),
        (
            "missing array bounds",
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 {return a[0];}",
            Counterexample,
        ),
        (
            "negative index",
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 {return a[-1];}",
            Counterexample,
        ),
        (
            "boolean elements",
            "@pure @verified fn f(a:FrozenArray<bool>)->bool requires a.len()>0 ensures result==a[0] {return a[0];}",
            Proven,
        ),
        (
            "mutable array",
            "@pure @verified fn f(a:Array<i64>)->i64 {return a[0];}",
            Unknown,
        ),
        (
            "record field",
            "class Point {pub x:i64;} @pure @verified fn f(p:Point)->i64 ensures result==p.x {return p.x;}",
            Proven,
        ),
        (
            "record false contract",
            "class Point {pub x:i64;} @pure @verified fn f(p:Point)->i64 ensures result==0 {return p.x;}",
            Counterexample,
        ),
        (
            "nested record",
            "class Point {pub x:i64;} class Boxed {pub p:Point;} @pure @verified fn f(p:Boxed)->i64 ensures result==p.p.x {return p.p.x;}",
            Proven,
        ),
        (
            "mutable record",
            "class Point {pub x:i64;} fn change(p:Point){p.x=1;} @pure @verified fn f(p:Point)->i64 {return p.x;}",
            Unknown,
        ),
        (
            "enum payload",
            "enum Choice { Yes(i64), No } @pure @verified fn f(c:Choice)->i64 ensures result==match c {Choice::Yes(x)=>x, Choice::No=>0} {return match c {Choice::Yes(x)=>x,Choice::No=>0};}",
            Proven,
        ),
        (
            "enum false",
            "enum Choice { Yes(i64), No } @pure @verified fn f(c:Choice)->i64 ensures result==0 {return match c {Choice::Yes(x)=>x,Choice::No=>0};}",
            Counterexample,
        ),
        (
            "universal elements",
            "@pure @verified fn f(a:FrozenArray<i64>,i:i64)->i64 requires forall(0,a.len(),|j:i64| a[j]>=0) requires i>=0 && i<a.len() ensures result>=0 {return a[i];}",
            Proven,
        ),
        (
            "existential",
            "@pure @verified fn f(a:FrozenArray<i64>)->bool requires a.len()>0 ensures exists(0,a.len(),|j:i64| a[j]==a[0]) {return true;}",
            Proven,
        ),
        (
            "empty universal",
            "@pure @verified fn f()->bool ensures result {return forall(0,0,|j:i64| false);}",
            Proven,
        ),
        (
            "empty existential",
            "@pure @verified fn f()->bool ensures !result {return exists(3,0,|j:i64| true);}",
            Proven,
        ),
        (
            "quantifier false",
            "@pure @verified fn f()->bool ensures result {return forall(0,3,|j:i64| j<2);}",
            Counterexample,
        ),
        (
            "quantifier safety",
            "@pure @verified fn f()->bool {return forall(0,3,|j:i64| 1/j>0);}",
            Counterexample,
        ),
        (
            "nested quantifier",
            "@pure @verified fn f()->bool ensures result {return forall(0,3,|i:i64| exists(0,3,|j:i64| i==j));}",
            Proven,
        ),
        (
            "for induction",
            "@pure @verified fn f(n:i64)->i64 requires n>=0 ensures result==n {let mut x=0;for i in 0..n invariant i>=0 && i<=n invariant x==i variant n-i {x=x+1;}return x;}",
            Proven,
        ),
        (
            "for continue",
            "@pure @verified fn f(n:i64)->i64 requires n>=0 ensures result==n {let mut x=0;for i in 0..n invariant i>=0 && i<=n invariant x==i variant n-i {x=x+1;continue;}return x;}",
            Proven,
        ),
        (
            "while break",
            "@pure @verified fn f(n:i64)->i64 requires n>=0 ensures result==n {let mut x=n;while x>0 invariant x==n variant x {break;}return x;}",
            Proven,
        ),
        (
            "while continue decreases",
            "@pure @verified fn f(n:i64)->i64 requires n>=0 ensures result==0 {let mut x=n;while x>0 invariant x>=0 variant x {x=x-1;continue;}return x;}",
            Proven,
        ),
        (
            "continue stutters",
            "@pure @verified fn f(n:i64)->i64 requires n>=0 {let mut x=n;while x>0 invariant x>=0 variant x {continue;}return x;}",
            Counterexample,
        ),
        (
            "frozen array for",
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 ensures result==a.len() {let mut count=0; for value in a invariant count==iteration invariant count>=0 && count<=a.len() variant a.len()-count {count=count+1;continue;} return count;}",
            Proven,
        ),
        (
            "for inferred annotations",
            "@pure @verified fn f()->i64 {for i in 0..1 {}return 0;}",
            Proven,
        ),
    ];
    for (name, source, expected) in cases {
        let v = prove(source);
        let r = v.reports.last().unwrap();
        assert_eq!(r.status, expected, "{name}: {:?}\n{}", v.reports, v.smt);
        if expected == Counterexample && !r.input_names.is_empty() {
            assert!(
                r.obligations
                    .iter()
                    .any(|o| o.counterexample_candidate.is_some()),
                "{name}"
            );
        }
        if expected == Unknown {
            assert_eq!(r.failure_kind.unwrap().code(), ErrorCode::E2631, "{name}");
        }
    }
}

#[test]
fn verified_data_checked_frontend_and_comparison() {
    let source = "class Point {pub x:i64;} enum Choice {Yes(i64), No} @pure @verified fn f(a:FrozenArray<i64>,p:Point,c:Choice)->i64 requires a.len()>0 requires forall(0,a.len(),|i:i64| a[i]>=p.x) ensures result>=p.x {return a[0];}";
    let options = Options {
        artifacts: None,
        ..Options::default()
    };
    let mut cache = ProofCache::default();
    let base = comparison::capture(parse(source), &options, &mut cache);
    assert!(base.errors.is_empty(), "{:?}", base.errors);
    assert_eq!(
        base.verification.reports.last().unwrap().status,
        Status::Proven,
        "{:?}",
        base.verification.reports
    );
    let same = comparison::capture(parse(&format!("\n{source}")), &options, &mut cache);
    assert_eq!(base.lock, same.lock);
    let preserved = comparison::compare(&base, &same, &options);
    assert_eq!(
        preserved["changes"][0]["contract_preserved"], "PROVEN",
        "{preserved}"
    );
    let weak = comparison::capture(
        parse(&source.replace("result>=p.x", "true")),
        &options,
        &mut cache,
    );
    let changed = comparison::compare(&base, &weak, &options);
    assert_eq!(
        changed["changes"][0]["contract_preserved"], "NOT_PRESERVED",
        "{changed}"
    );
    let record = comparison::capture(
        parse(&source.replace("pub x:i64;", "pub x:i64; pub y:bool;")),
        &options,
        &mut cache,
    );
    assert_ne!(base.lock, record.lock);
    let changed = comparison::compare(&base, &record, &options);
    assert_eq!(
        changed["changes"][0]["contract_preserved"], "NOT_PRESERVED",
        "{changed}"
    );
}

#[test]
fn verified_length_preserves_user_receiver_diagnostic() {
    let program = parse(
        "class C {pub x:i64; pub fn len(self)->i64 {return self.x;}} @pure @verified fn f(c:C)->i64 {return c.len();}",
    );
    let mut checker = crate::semantic::TypeChecker::new();
    checker.check_program(&program);
    assert!(
        checker
            .errors
            .iter()
            .any(|error| error.code == ErrorCode::E2631
                && error.message
                    == "@verified `f`: UNKNOWN: len requires immutable FrozenArray or String")
    );
}

#[test]
fn checked_length_encoding_uses_receiver_identity() {
    use crate::parser::iter::{AstEvent, AstWalk};
    use crate::semantic::intrinsics::Intrinsic;
    for (source, intrinsic, error) in [
        (
            r#"fn text()->String {return "abc";} @pure @verified fn f()->i64 {return text().len();}"#,
            Some(Intrinsic::StringLen),
            Some("callee is not @pure"),
        ),
        (
            "class C {pub x:i64; pub fn len(self)->i64 {return self.x;}} @pure @verified fn f(c:C)->i64 {return c.len();}",
            None,
            Some("len requires immutable FrozenArray or String"),
        ),
        (
            "@pure @verified fn f(a:FrozenArray<i64>)->i64 ensures result>=0 {return a.len();}",
            Some(Intrinsic::FrozenArrayLen),
            None,
        ),
    ] {
        let program = parse(source);
        let mut checker = crate::semantic::TypeChecker::new();
        checker.check_program(&program);
        let functions: Vec<_> = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Function(f) => Some(f),
                _ => None,
            })
            .collect();
        let names: HashMap<_, _> = functions
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.as_str(), i))
            .collect();
        let f = functions[names["f"]];
        let id = AstWalk::new(AstEvent::Block(&f.body))
            .find_map(|event| match event {
                AstEvent::Expr(Expr {
                    kind: ExprKind::MethodCall { data: _c },

                    id: _c_id,
                    ..
                }) => Some(_c_id.to_owned()),
                _ => None,
            })
            .unwrap();
        assert_eq!(checker.builtin_calls.get(&id).copied(), intrinsic);
        let data = DataTypes {
            calls: Some(&checker.builtin_calls),
            ..DataTypes::new(
                &program,
                &crate::semantic::field_writes::FieldWrites::from_program(&program),
            )
        };
        let encoded = encode::encode(names["f"], &functions, &names, &data);
        assert_eq!(
            encoded.err().as_ref().map(|e| e.message.as_ref()),
            error,
            "{source}"
        );
        if error.is_none() {
            assert_eq!(checker.proofs.reports().reports[0].status, Status::Proven);
        }
    }
}

#[test]
fn verified_data_unknown_and_quantifier_scopes() {
    let source = "@pure @verified fn f(a:FrozenArray<i64>)->bool ensures result {return forall(0,a.len(),|i:i64| exists(0,a.len(),|j:i64| i==j));}";
    let options = Options {
        artifacts: None,
        ..Options::default()
    };
    let v = verify(
        &parse(source),
        &Options {
            resource_limit: 1,
            ..options
        },
        false,
    );
    assert_eq!(v.reports[0].status, Status::Unknown);
    assert_eq!(v.reports[0].failure_kind.unwrap().code(), ErrorCode::E2632);
    for source in [
        "@pure @verified fn f()->bool ensures result {return forall(0,3,|i:i64| forall(0,3,|j:i64| i==j));}",
        "@pure @verified fn f()->bool ensures result {return forall(0,3,|i:i64| exists(0,1,|j:i64| i==j));}",
    ] {
        assert_eq!(prove(source).reports[0].status, Status::Counterexample);
    }
}

#[test]
fn verified_data_scaling_counts() {
    for size in [8, 16, 32] {
        let mut source =
            String::from("@pure @verified fn f(a:FrozenArray<i64>)->i64 requires a.len()>0 ");
        for _ in 0..size {
            source.push_str("requires forall(0,a.len(),|i:i64| a[i]>=0) ");
        }
        source.push_str("ensures result>=0 {return a[0];}");
        let p = parse(&source);
        let model = DataTypes::new(
            &p,
            &crate::semantic::field_writes::FieldWrites::from_program(&p),
        );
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
        let names = HashMap::from([("f", 0)]);
        let summary = encode(0, &fs, &names, &model).unwrap();
        assert_eq!(model.visits, 1);
        assert!(summary.nodes < 30 * size + 50, "{}", summary.nodes);
        assert!(
            summary.definitions.len() < 20_000 * size + 20_000,
            "{}",
            summary.definitions.len()
        );
        eprintln!(
            "quantifiers={size} types={} nodes={} bytes={}",
            model.visits,
            summary.nodes,
            summary.definitions.len()
        );
        let mut predicate = "true".to_owned();
        for index in 0..size {
            predicate = format!("forall(0,2,|idx{index}:i64| {predicate})");
        }
        let p = parse(&format!(
            "@pure @verified fn f()->bool {{return {predicate};}}"
        ));
        let Item::Function(f) = &p.items[0] else {
            panic!()
        };
        let summary = encode(0, &[f], &names, &DataTypes::default()).unwrap();
        assert!(
            summary.definitions.len() < 5_000 * size + 10_000,
            "nested {size}: {}",
            summary.definitions.len()
        );
        assert!(summary.assembly_bytes < 1_000 * size + 5_000);
        eprintln!(
            "quantifier depth={size} nodes={} bytes={} assembly_bytes={}",
            summary.nodes,
            summary.definitions.len(),
            summary.assembly_bytes,
        );
    }
}

#[test]
fn verified_data_adverse_shapes_and_exit_counts() {
    for n in [8, 16, 32] {
        let mut source = String::from("class Leaf {pub x:i64;} ");
        for i in 0..n {
            let child = if i == 0 {
                "Leaf".into()
            } else {
                format!("Node{}", i - 1)
            };
            source += &format!("class Node{i} {{pub child:{child};}}");
        }
        for i in 0..n {
            source += &format!(
                "@pure @verified fn f{i}(x:Node{})->i64 ensures result==0 {{return 0;}}",
                n - 1
            );
        }
        let p = parse(&source);
        let model = DataTypes::new(
            &p,
            &crate::semantic::field_writes::FieldWrites::from_program(&p),
        );
        assert_eq!(model.visits, n + 1);
        assert_eq!(model.constructors.len(), n + 1);
        eprintln!(
            "record chain={n} callers={n} type_visits={} data_bytes={}",
            model.visits,
            model.definitions.len()
        );
        let mut source = String::from("enum Choice {");
        for i in 0..n {
            source += &format!("V{i}(i64),");
        }
        source += "} @pure @verified fn f(x:Choice)->i64 {return match x {";
        for i in 0..n {
            source += &format!("Choice::V{i}(v)=>v,");
        }
        source += "};}";
        let p = parse(&source);
        let model = DataTypes::new(
            &p,
            &crate::semantic::field_writes::FieldWrites::from_program(&p),
        );
        let Item::Function(f) = &p.items[1] else {
            panic!()
        };
        let summary = encode(0, &[f], &HashMap::from([("f", 0)]), &model).unwrap();
        assert!(summary.nodes < n * 6 + 20);
        assert!(summary.definitions.len() < n * 9_000 + 10_000);
        eprintln!(
            "enum variants={n} nodes={} bytes={}",
            summary.nodes,
            summary.definitions.len()
        );
        let mut source = String::from(
            "@pure @verified fn f(n:i64)->i64 requires n>=0 ensures result>=0 {let mut x=n;while x>0 invariant x>=0 variant x {",
        );
        for i in 0..n {
            source += &format!("if x=={} {{break;}}", i + 1);
        }
        source += "x=x-1;continue;}return x;}";
        let p = parse(&source);
        let Item::Function(f) = &p.items[0] else {
            panic!()
        };
        let summary = encode(0, &[f], &HashMap::from([("f", 0)]), &DataTypes::default()).unwrap();
        assert!(summary.nodes < n * 12 + 100);
        eprintln!(
            "loop breaks={n} nodes={} bytes={}",
            summary.nodes,
            summary.definitions.len()
        );
    }
}

#[test]
fn verified_data_iteration_binding_and_nested_breaks() {
    for source in [
        "@pure @verified fn f(a:FrozenArray<i64>)->i64 requires a.len()<=100 ensures result==a.len()*9 {let iteration=9;let mut total=0;for x in a invariant total==iteration*9 invariant iteration>=0 && iteration<=a.len() variant a.len()-iteration {total=total+iteration;}return total;}",
        "@pure @verified fn f(n:i64)->i64 requires n>=0 ensures result==0 {let mut x=n;while x>0 invariant x>=0 variant x {let mut y=x;while y>0 invariant y==x variant y {break;}x=x-1;continue;}return x;}",
    ] {
        let v = prove(source);
        assert_eq!(v.reports[0].status, Status::Proven, "{:?}", v.reports);
    }
    let wrong = "@pure @verified fn f(a:FrozenArray<i64>)->i64 requires a.len()>0 requires a.len()<=100 ensures result==0 {let iteration=9;let mut total=0;for x in a invariant total==iteration*9 invariant iteration>=0 && iteration<=a.len() variant a.len()-iteration {total=total+iteration;}return total;}";
    assert_eq!(prove(wrong).reports[0].status, Status::Counterexample);
}

#[test]
fn verified_data_replay_determinism() {
    let source = "@pure @verified fn f(a:FrozenArray<i64>)->i64 ensures result==a.len() {let mut count=0;for value in a invariant count==iteration invariant count>=0 && count<=a.len() variant a.len()-count {count=count+1;}return count;}";
    let first = prove(source);
    let second = prove(source);
    assert_eq!(first.reports[0].status, Status::Proven);
    assert_eq!(first.smt, second.smt);
    assert_eq!(
        first.reports[0].input_symbols,
        second.reports[0].input_symbols
    );
    let mut solver = solver::Solver::new(&Options::default().solver, 5000).unwrap();
    assert!(!solver.exchange(&first.smt).unwrap().contains("unknown"));
}

#[test]
fn verified_nested_patterns_and_let_chains() {
    let decls = "enum Inner { Num(i64), Flag(bool), Empty } enum Outer { Wrap(Inner), Pair(Inner, Inner), Nothing }";
    for (source, expected) in [
        (
            "@pure @verified fn f(o:Outer)->i64 ensures result>=0 {return match o {Outer::Wrap(Inner::Num(n)) if n>0 =>n, Outer::Pair(Inner::Flag(true), Inner::Num(m)) if m>=0 =>m, _=>0};}",
            Status::Proven,
        ),
        (
            "@pure @verified fn f(o:Outer)->i64 ensures result>=0 {return match o {Outer::Wrap(Inner::Num(n))=>n, _=>0};}",
            Status::Counterexample,
        ),
        (
            "@pure @verified fn f(o:Outer)->i64 ensures result!=7 {return match o {Outer::Pair(Inner::Empty, Inner::Flag(false))=>7, Outer::Pair(Inner::Empty, Inner::Flag(b))=>1, _=>0};}",
            Status::Counterexample,
        ),
        (
            "@pure @verified fn f(o:Outer, p:Inner)->i64 ensures result>=0 {return match o {Outer::Wrap(Inner::Num(n)) if let Inner::Num(m) = p && n>0 && m>0 =>m, _=>0};}",
            Status::Proven,
        ),
        (
            "@pure @verified fn f(o:Outer, p:Inner)->i64 ensures result>=0 {return match o {Outer::Wrap(Inner::Num(n)) if let Inner::Num(m) = p && n>0 =>m, _=>0};}",
            Status::Counterexample,
        ),
    ] {
        let source = format!("{decls} {source}");
        let v = prove(&source);
        assert_eq!(v.reports[0].status, expected, "{source}\n{:?}", v.reports);
    }
}

#[test]
fn verified_char_conversion_proof_perspectives() {
    use Status::*;
    for (label, source, expected) in [
        (
            "lossless code",
            "@pure @verified fn f(c:char)->i64 ensures result>=0 && result<=0x10ffff {return c.to_i64();}",
            Proven,
        ),
        (
            "surrogate excluded",
            "@pure @verified fn f(c:char)->bool ensures result {let n=c.to_u32();return n<0xd800 || n>0xdfff;}",
            Proven,
        ),
        (
            "all signed inputs",
            "@pure @verified fn f(n:i64)->bool ensures result==(n>=0 && n<=0x10ffff && (n<0xd800 || n>0xdfff)) {return n.checked_to_char().is_some();}",
            Proven,
        ),
        (
            "all unsigned inputs",
            "@pure @verified fn f(n:u64)->bool ensures result==(n<=0x10ffff && (n<0xd800 || n>0xdfff)) {return n.checked_to_char().is_some();}",
            Proven,
        ),
        (
            "signed narrowing",
            "@pure @verified fn f(c:char)->bool ensures result==(c<='\\u{7f}') {return c.checked_to_i8().is_some();}",
            Proven,
        ),
        (
            "conversion in contract only",
            "@pure @verified fn f(n:i64)->bool ensures result==n.checked_to_char().is_some() {return n>=0 && n<=0x10ffff && (n<0xd800 || n>0xdfff);}",
            Proven,
        ),
        (
            "safe unwrap",
            "@pure @verified fn f(n:i64)->char requires n>=0 && n<=127 ensures result.to_i64()==n {return n.checked_to_char().unwrap();}",
            Proven,
        ),
        (
            "unsafe unwrap",
            "@pure @verified fn f(n:i64)->char {return n.checked_to_char().unwrap();}",
            Counterexample,
        ),
        (
            "false surrogate claim",
            "@pure @verified fn f()->bool ensures result {return 55296.checked_to_char().is_some();}",
            Counterexample,
        ),
        (
            "false wrapping claim",
            "@pure @verified fn f()->bool ensures result {let n:u64=18446744073709551615;return n.checked_to_char().is_some();}",
            Counterexample,
        ),
        (
            "local option construction",
            "@pure @verified fn f(c:char)->char ensures result==c {let o:Option<char>=Some(c); return match o {Some(v)=>v,None=>'x'};}",
            Proven,
        ),
        (
            "empty scalar option",
            "@pure @verified fn f()->Option<char> ensures result.is_none() {return None;}",
            Proven,
        ),
        (
            "false presence",
            "@pure @verified fn f(n:Option<char>)->bool ensures result {return n.is_some();}",
            Counterexample,
        ),
        (
            "wrong receiver",
            "class C {pub x:i64;} @pure @verified fn f(c:C)->i64 {return c.to_i64();}",
            Unknown,
        ),
        (
            "unsafe lossless spelling",
            "@pure @verified fn f(n:i64)->u8 {return n.to_u8();}",
            Unknown,
        ),
    ] {
        let result = prove(source);
        assert_eq!(
            result.reports.last().unwrap().status,
            expected,
            "{label}: {:?}",
            result.reports
        );
    }
}

#[test]
fn verified_char_conversion_summary_growth_is_linear() {
    let mut previous = None;
    for count in [8, 16, 32, 64] {
        let mut source = String::from("@pure @verified fn f(n:i64)->bool {");
        for i in 0..count {
            source += &format!("let c{i}=n.checked_to_char(); if c{i}.is_none() {{return false;}}");
        }
        source += "return true;}";
        let program = parse(&source);
        let data = DataTypes::new(
            &program,
            &crate::semantic::field_writes::FieldWrites::from_program(&program),
        );
        let Item::Function(function) = &program.items[0] else {
            panic!()
        };
        let summary = encode(0, &[function], &HashMap::from([("f", 0)]), &data).unwrap();
        assert_eq!(data.visits, 1, "one declaration regardless of calls/exits");
        if let Some((nodes, bytes, data_bytes)) = previous {
            assert!(summary.nodes <= 2 * nodes + 8);
            assert!(summary.definitions.len() <= 2 * bytes + 4096);
            assert_eq!(data.definitions.len(), data_bytes);
        }
        eprintln!(
            "char conversions/exits={count} types={} data_bytes={} nodes={} summary_bytes={}",
            data.visits,
            data.definitions.len(),
            summary.nodes,
            summary.definitions.len()
        );
        previous = Some((
            summary.nodes,
            summary.definitions.len(),
            data.definitions.len(),
        ));
    }
}

#[test]
fn verified_char_conversion_checks_resolved_intrinsic_identity() {
    use crate::parser::iter::{AstEvent, AstWalk};
    use crate::semantic::intrinsics::{BuiltinCalls, BuiltinMethod, Intrinsic};
    let program = parse("@pure @verified fn f(c:char)->i64 {return c.to_i64();}");
    let Item::Function(function) = &program.items[0] else {
        panic!()
    };
    let id = AstWalk::new(AstEvent::Block(&function.body))
        .find_map(|event| {
            if let AstEvent::Expr(Expr {
                kind: ExprKind::MethodCall { .. },
                id,
                ..
            }) = event
            {
                Some(*id)
            } else {
                None
            }
        })
        .unwrap();
    for recorded in [
        None,
        Some(Intrinsic::StringLen),
        Some(Intrinsic::IntegerConvert),
    ] {
        let mut calls = BuiltinCalls::default();
        if let Some(intrinsic) = recorded {
            calls.record(id, BuiltinMethod::Intrinsic(intrinsic), 0, 0);
        }
        let data = DataTypes {
            calls: Some(&calls),
            ..DataTypes::new(
                &program,
                &crate::semantic::field_writes::FieldWrites::from_program(&program),
            )
        };
        let result = encode(0, &[function], &HashMap::from([("f", 0)]), &data);
        assert_eq!(result.is_ok(), recorded == Some(Intrinsic::IntegerConvert));
    }
}

#[test]
fn verified_data_owner_identity_tracks_only_reachable_shapes() {
    let identity = |other: &str, inner: &str| {
        let source = format!(
            "class Inner{{pub n:{inner};}} class Outer{{pub child:Inner;}} @pure @verified fn f(x:Outer)->i64 ensures result==1 {{return 1;}} {other}"
        );
        let p = parse(&source);
        let model = DataTypes::new(
            &p,
            &crate::semantic::field_writes::FieldWrites::from_program(&p),
        );
        (model.identities["f"].clone(), model.visits)
    };
    let baseline = identity("", "i64");
    assert_eq!(baseline.1, 2);
    assert_eq!(
        baseline,
        identity("class Z{pub v:bool;} fn unrelated(z:Z){}", "i64")
    );
    let extra = identity(
        "class Z{pub v:bool;} @pure @verified fn unrelated(z:Z)->bool{return z.v;}",
        "i64",
    );
    assert_eq!(extra.1, 3);
    assert_eq!(baseline.0, extra.0);
    assert_ne!(baseline.0, identity("", "bool").0);
}

#[test]
fn verified_data_height_is_intrinsic_even_when_children_are_cached() {
    for prefix in ["A", "Record", "Leaf"] {
        let mut source: String = (0..129)
            .map(|i| format!("class {prefix}{i}{{pub x:{prefix}{};}}", i + 1))
            .collect();
        source += &format!(
            "class {prefix}129{{pub x:i64;}} @pure fn deep(x:{prefix}0)->i64{{return 0;}} @pure fn boundary(x:{prefix}1)->i64{{return 0;}} @pure fn leaf(x:{prefix}129)->i64{{return 0;}}"
        );
        let p = parse(&source);
        let data = DataTypes::new(
            &p,
            &crate::semantic::field_writes::FieldWrites::from_program(&p),
        );
        let ty = |i| Type::Named(format!("{prefix}{i}"));
        assert_eq!(data.visits, 130);
        assert_eq!(
            data.check(&ty(0)).unwrap_err().message,
            "data type depth budget exceeded"
        );
        assert!(data.check(&ty(1)).is_ok());
        assert!(data.check(&ty(129)).is_ok());
    }
}
