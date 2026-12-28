#![allow(clippy::unwrap_used, reason = "Test fixtures")]
use super::*;
use crate::lexer::Lexer;

fn parse(source: &str) -> (Program, Vec<Diagnostic>) {
    Parser::new(Lexer::new(source).tokenize().unwrap()).parse()
}

#[test]
fn self_type_equivalent_nested_signatures() {
    for ty in [
        "Self",
        "Self?",
        "Array<Self>",
        "Array<Self?>",
        "Option<Array<Self>>",
        "(Self, i64)",
        "(i64, Self)",
        "(Self, Self)",
        "fn(Self) -> Self",
        "fn(&Self) -> Self",
        "fn(&mut Self) -> Self",
        "[Self; 3]",
        "Array<(Self, T)>",
        "(T, Array<Self>)",
    ] {
        for owner in ["Cell", "Cell<T>", "Cell<T, U>"] {
            let source = format!("class {owner} {{ fn same(self, x: {ty}) -> {ty} {{ x }} }}");
            let (actual, errors) = parse(&source);
            assert!(errors.is_empty(), "{source}: {errors:?}");
            let (expected, errors) = parse(&source.replace("Self", owner));
            assert!(errors.is_empty(), "{errors:?}");
            let (Item::Class(a), Item::Class(b)) = (&actual.items[0], &expected.items[0]) else {
                panic!()
            };
            assert_eq!(a.methods[0].params[0].ty, b.methods[0].params[0].ty);
            assert_eq!(a.methods[0].return_type, b.methods[0].return_type);
            assert!(
                actual
                    .type_uses
                    .iter()
                    .any(|u| u.lexical_self && u.name == "Cell")
            );
        }
    }
}

#[test]
fn self_type_invalid_scope_and_recovery() {
    for source in [
        "fn bad(x: Self) {}",
        "fn bad() -> Self {}",
        "class C { x: Self; }",
        "enum E { V(Self) }",
        "class C { init(self, x: Self) {} }",
        "class C { fn f(self) { let x: Self = self; } }",
        "class C { fn f(self, x: Self<i64>) {} }",
        "class C { fn f(self, x: Self::X) {} }",
        "class C { fn f<T: Self>(self) {} }",
        "class C { fn f<T>(self) where T: Self {} }",
        "class Self {}",
        "interface Self {}",
        "enum Self { V }",
        "class C<Self> {}",
        "interface I<Self> {}",
        "fn f<Self>() {}",
        "class C { fn f<Self>(self) {} }",
        "class C { fn f(self, x: Self) -> } fn bad(x: Self) {}",
    ] {
        let (_, errors) = parse(source);
        assert!(!errors.is_empty(), "accepted {source}");
    }
    let (p, errors) = parse(
        "class A { fn f(self, x: Self) -> Self { x } } class B { fn f(self, x: Self) -> Self { x } } fn main() {}",
    );
    assert!(errors.is_empty(), "{errors:?}");
    let Item::Class(b) = &p.items[1] else {
        panic!()
    };
    assert_eq!(b.methods[0].return_type, Type::Named("B".into()));
}

#[test]
fn self_type_interface_static_and_reference_signatures() {
    for source in [
        "interface I<T> { fn f(self, x: Self) -> Self; }",
        "interface I<T> { fn f(self, x: Self) -> Self { x } }",
        "class C<T> { static fn f(x: Self) -> Self { x } }",
        "class C<T> { fn f(self, x: &Self) -> Self { self } }",
        "class C<T> { fn f(self, x: &mut Self) -> Self { self } }",
    ] {
        let (_, errors) = parse(source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn self_type_scaling_expanded_nodes() {
    for arity in [1, 4, 16] {
        for count in [1, 8, 32] {
            for depth in [1, 8, 32] {
                let args = (0..arity)
                    .map(|n| format!("T{n}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let ty = format!("{}Self{}", "Option<".repeat(depth), ">".repeat(depth));
                let methods = (0..count)
                    .map(|n| format!("fn f{n}(self, x: {ty}) -> {ty} {{ x }}"))
                    .collect::<String>();
                let (program, errors) = parse(&format!("class C<{args}> {{ {methods} }}"));
                assert!(errors.is_empty(), "{errors:?}");
                assert_eq!(
                    program.type_uses.iter().filter(|u| u.lexical_self).count(),
                    2 * count
                );
                let Item::Class(c) = &program.items[0] else {
                    panic!()
                };
                for m in &c.methods {
                    let mut t = &m.return_type;
                    for _ in 0..depth {
                        let Type::Generic(name, args) = t else {
                            panic!()
                        };
                        assert_eq!(name, "Option");
                        t = &args[0];
                    }
                    let Type::Generic(name, args) = t else {
                        panic!()
                    };
                    assert_eq!(name, "C");
                    assert_eq!(args.len(), arity);
                }
            }
        }
    }
}

#[test]
fn self_type_no_use_fanout_and_failed_owner_restoration() {
    for count in [1, 8, 32] {
        let methods = (0..count)
            .map(|n| format!("fn f{n}(self, x: i64) -> i64 {{ x }}"))
            .collect::<String>();
        let (p, errors) = parse(&format!("class C<T, U> {{ {methods} }}"));
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!p.type_uses.iter().any(|u| u.lexical_self));
    }
    let (p, errors) = parse(
        "class Bad { fn f(self, x: Self) -> } class Good { fn f(self, x: Self) -> Self { x } } fn wrong(x: Self) {}",
    );
    assert!(errors.len() >= 2, "{errors:?}");
    let good = p
        .items
        .iter()
        .find_map(|i| match i {
            Item::Class(c) if c.name == "Good" => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(good.methods[0].return_type, Type::Named("Good".into()));
}
