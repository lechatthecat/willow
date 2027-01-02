use super::*;

#[test]
fn structural_identity_visits_each_node_once() {
    let mut checker = TypeChecker::new();
    let tokens = crate::lexer::Lexer::new("class Car {}").tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty());
    checker.check_module_program(&program);
    let info = checker.symbols.lookup_class("Car").unwrap().clone();
    checker.symbols.define_class("Alias".into(), info);
    for size in [8, 32, 128, 512] {
        let mut chain = Type::Named("Car".into());
        let mut alias_chain = Type::Named("Alias".into());
        for _ in 0..size {
            chain = Type::Array(Box::new(chain));
            alias_chain = Type::Array(Box::new(alias_chain));
        }
        let wide = Type::Fn(
            vec![Type::Named("Car".into()); size],
            Box::new(Type::Bool),
            None,
        );
        let alias_wide = Type::Fn(
            vec![Type::Named("Alias".into()); size],
            Box::new(Type::Bool),
            None,
        );
        for (ty, alias, expected) in [
            (&chain, &alias_chain, size + 1),
            (&wide, &alias_wide, size + 2),
        ] {
            TYPE_IDENTITY_VISITS.with(|v| v.set(0));
            for _ in 0..size {
                assert!(checker.same_type_identity(ty, alias));
            }
            assert_eq!(TYPE_IDENTITY_VISITS.with(|v| v.get()), expected * size);
        }
    }
}

/// `implements` entries are matched against an alias-spelled generic target
/// without allocating canonical copies: each entry costs one visit per node
/// up to its first mismatch, so a lookup is linear in the entries' combined
/// size.
#[test]
fn implements_lookup_visits_each_entry_node_once() {
    let mut checker = TypeChecker::new();
    let source = "interface P<T> { fn t(self, x: T) -> bool; } class Car {} class K {}";
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty());
    checker.check_module_program(&program);
    let car = checker.symbols.lookup_class("Car").unwrap().clone();
    checker.symbols.define_class("Alias".into(), car);
    let nested = |depth: usize, leaf: &str| {
        let mut ty = Type::Named(leaf.into());
        for _ in 0..depth {
            ty = Type::Array(Box::new(ty));
        }
        Type::Generic("P".into(), vec![ty])
    };
    for (entries, depth) in [(4, 4), (16, 4), (64, 4), (16, 16), (16, 64)] {
        let mut k = checker.symbols.lookup_class("K").unwrap().clone();
        k.implements = (0..entries)
            .map(|i| nested(depth, &format!("Other{i}")))
            .chain(std::iter::once(nested(depth, "Car")))
            .collect();
        checker.symbols.define_class("K".into(), k);
        TYPE_IDENTITY_VISITS.with(|v| v.set(0));
        assert!(checker.class_implements_interface("K", &nested(depth, "Alias")));
        let visits = TYPE_IDENTITY_VISITS.with(|v| v.get());
        assert_eq!(visits, (entries + 1) * (depth + 2));
        eprintln!("implements entries={entries} depth={depth} visits={visits}");
    }
}

/// Interface conformance compares each required signature by identity in
/// one structural pass: every parameter and return node is visited once
/// per requirement, so checking a class is linear in its interface's
/// signature size, however the class spells the types.
#[test]
fn conformance_visits_each_signature_node_once() {
    let parse = |source: &str| {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        program
    };
    for (methods, params) in [(4, 1), (16, 1), (64, 1), (16, 4), (16, 16)] {
        let args = |ty: &str| {
            (0..params)
                .map(|p| format!(", a{p}: {ty}"))
                .collect::<String>()
        };
        let iface = (0..methods)
            .map(|m| format!("fn m{m}(self{}) -> I;", args("I")))
            .collect::<String>();
        let class = (0..methods)
            .map(|m| {
                format!(
                    "pub fn m{m}(self{}) -> Alias {{ return self; }}",
                    args("Alias")
                )
            })
            .collect::<String>();
        // The class spells the interface by a second registered name, as
        // an importer spells a provider's interface by its access path.
        let mut checker = TypeChecker::new();
        checker.check_module_program(&parse(&format!("interface I {{ {iface} }}")));
        let info = checker.symbols.lookup_interface("I").unwrap().clone();
        checker
            .symbols
            .define_interface("Alias".into(), info.clone());
        let program = parse(&format!("class C implements I {{ {class} }}"));
        checker.check_module_program(&program);
        let Item::Class(class) = &program.items[0] else {
            panic!("expected class");
        };
        TYPE_IDENTITY_VISITS.with(|v| v.set(0));
        checker.check_interface_conformance(class, &info);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let visits = TYPE_IDENTITY_VISITS.with(|v| v.get());
        assert_eq!(visits, methods * (params + 1));
        eprintln!("conformance methods={methods} params={params} visits={visits}");
    }
}

#[test]
fn positive_effect_callable_comparison_is_linear() {
    let checker = TypeChecker::new();
    for n in [8, 32, 128, 512] {
        for parameter in [false, true] {
            let clause = |bits| {
                std::sync::Arc::new(EffectClause {
                    inferred: None,
                    names: vec![],
                    callbacks: vec![],
                    span: Span::dummy(),
                    resolved: Some(InteractionRow {
                        builtins: bits,
                        ..Default::default()
                    }),
                })
            };
            let mut a = Type::Fn(vec![], Box::new(Type::Void), Some(clause(0)));
            let mut b = Type::Fn(vec![], Box::new(Type::Void), Some(clause(1)));
            for _ in 0..n {
                if parameter {
                    (a, b) = (
                        Type::Fn(vec![b], Box::new(Type::Void), None),
                        Type::Fn(vec![a], Box::new(Type::Void), None),
                    );
                } else {
                    a = Type::Fn(vec![], Box::new(a), None);
                    b = Type::Fn(vec![], Box::new(b), None);
                }
            }
            TYPE_IDENTITY_VISITS.with(|v| v.set(0));
            assert!(checker.callable_subtype(&a, &b));
            let visits = TYPE_IDENTITY_VISITS.with(|v| v.get());
            assert!(visits <= 4 * n + 4, "{n}: {visits}");
            println!("callable comparison depth={n} parameter={parameter} visits={visits}");
            assert!(!checker.callable_subtype(&b, &a));
        }
    }
    for n in [8, 32, 128, 512] {
        let a = Type::Fn(
            vec![Type::Fn(vec![], Box::new(Type::Void), None); n],
            Box::new(Type::Void),
            None,
        );
        TYPE_IDENTITY_VISITS.with(|v| v.set(0));
        assert!(checker.callable_subtype(&a, &a));
        let visits = TYPE_IDENTITY_VISITS.with(|v| v.get());
        assert!(visits <= 4 * n + 4);
        println!("callable comparison fanout={n} visits={visits}");
    }
}
