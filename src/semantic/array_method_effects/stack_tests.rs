use super::*;

#[test]
fn fresh_and_stored_bodies_agree_on_a_small_stack() {
    let _ = crate::prelude::program();
    for padding in [0, 32] {
        for source in [
            "fn f() {}",
            "fn f(){let c=Channel<Array<i64>>::new();select{c.send([1])=>{}}}",
            "fn f(){let c=Channel<Array<i64>>::new();let v=c.recv();v.push(1);}",
            "fn f(){let m=Map<i64,Array<i64>>::new();m.insert(0,[1]);}",
            "fn f(){let a=AtomicBool::new(false);a.store(true);}",
            "fn f()->i64 { return 1; }",
            "fn f(xs:Array<i64>) { xs.push(1); }",
            "fn f(xs:Array<i64>)->i64 { return xs.len(); }",
            "fn f()->Array<i64> { return [1,2]; }",
            "fn f(xs:Array<i64>)->Array<i64> { return xs; }",
            "fn f(xs:Array<Array<i64>>) { xs[0].push(1); }",
            "fn f(xs:Array<i64>) { let ys=xs; ys.push(1); }",
            "fn id(xs:Array<i64>)->Array<i64> { return xs; } fn f(xs:Array<i64>) { id(xs).push(1); }",
            "fn f(xs:Array<i64>) { let edit=|| { xs.push(1); }; edit(); }",
        ] {
            for cached in [false, true] {
                let mut source = source.to_owned();
                for i in 0..padding {
                    source.push_str(&format!("fn side{i}()->i64 {{ return {i}; }}"));
                }
                let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
                let (program, errors) = crate::parser::Parser::new(tokens).parse();
                assert!(errors.is_empty(), "{errors:?} {source}");
                let (expected, expected_work) =
                    solve_counted(&[("", &program)], &HashMap::new(), None);
                let mut stored = HashMap::new();
                if cached {
                    for item in &program.items {
                        if let Item::Function(function) = item {
                            stored.insert(function.body.id, Raw::collect(&function.body));
                        }
                    }
                }
                // Return owned inputs too: their destruction is independent
                // from the analysis whose native stack this test bounds.
                let ((actual, actual_work), _program, _stored) = std::thread::Builder::new()
                    .name(format!("effect-summary cached={cached} padding={padding}"))
                    .stack_size(64 * 1024)
                    .spawn(move || {
                        let result = solve_counted(&[("", &program)], &stored, None);
                        (result, program, stored)
                    })
                    .unwrap()
                    .join()
                    .unwrap();
                assert_eq!(actual, expected, "cached={cached} {source}");
                assert_eq!(
                    actual_work.total(),
                    expected_work.total(),
                    "cached={cached} {source}"
                );
            }
        }
    }
}
