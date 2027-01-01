//! Compiler-only purity facts. Runtime waiting effects are deliberately independent.
use super::*;
use crate::parser::ast::ExprKind;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::call_graph::CallGraph;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct PuritySummary(u8);
impl PuritySummary {
    const READ_EXTERNAL: Self = Self(1);
    const WRITE_EXTERNAL: Self = Self(2);
    const NONDETERMINISTIC: Self = Self(4);
    pub(super) const UNKNOWN: Self = Self(8);
    const BITS: [Self; 4] = [
        Self::READ_EXTERNAL,
        Self::WRITE_EXTERNAL,
        Self::NONDETERMINISTIC,
        Self::UNKNOWN,
    ];
    pub(super) fn contains(self, bit: Self) -> bool {
        self.0 & bit.0 != 0
    }
    fn insert(&mut self, bits: Self) {
        self.0 |= bits.0;
    }
    fn name(self) -> &'static str {
        match self.0 {
            1 => "READ_EXTERNAL",
            2 => "WRITE_EXTERNAL",
            4 => "NONDETERMINISTIC",
            _ => "UNKNOWN",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purity_undetermined_comes_from_selected_evidence() {
        for (name, source, undetermined) in [
            (
                "known reference write",
                "@pure fn f(x:&mut i64) { x=1; }",
                false,
            ),
            (
                "known UNKNOWN name",
                "@pure fn UNKNOWN(x:&mut i64) { x=1; }",
                false,
            ),
            (
                "indirect",
                "@pure fn f(g:fn()->i64)->i64 { return g(); }",
                true,
            ),
            (
                "allocation",
                "class C {pub x:i64;} @pure fn f() { let c=new C(1); }",
                true,
            ),
            ("closure", "@pure fn f(x:i64) { let g=|| x; }", true),
            (
                "string",
                "@pure fn f(a:String,b:String)->String { return a+b; }",
                true,
            ),
            (
                "transitive known",
                "class C {pub static mut x:i64=0;} @pure fn f() { g(); } fn g() { C::x=1; }",
                false,
            ),
            (
                "transitive unknown",
                "@pure fn f(x:i64) { g(x); } fn g(x:i64) { let h=|| x; }",
                true,
            ),
            (
                "mixed known witness",
                "@pure fn f(x:&mut i64,g:fn()->i64) { x=g(); }",
                false,
            ),
            (
                "external write",
                "class C {pub x:i64;} @pure fn f(c:&mut C) { c.x=1; }",
                false,
            ),
        ] {
            for source in [source.to_owned(), source.replace("@pure", "@effects(pure)")] {
                let diagnostics = check_source(&format!("{source} fn main() {{}}"));
                let errors: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(errors.len(), 1, "{name}: {errors:?}");
                assert_eq!(errors[0].code, ErrorCode::E2610, "{name}: {errors:?}");
                assert_eq!(errors[0].undetermined, undetermined, "{name}: {errors:?}");
            }
        }
    }

    #[test]
    fn purity_acceptance_perspectives() {
        let cases = [
            (
                "integer",
                "@pure fn f(x:i64)->i64 { return x * 2 + 1; }",
                false,
            ),
            (
                "local mutation",
                "@pure fn f(x:i64)->i64 { let mut y=x; y=y+1; return y; }",
                false,
            ),
            ("boolean", "@pure fn f(x:bool)->bool { return !x; }", false),
            ("float", "@pure fn f(x:f64)->f64 { return x+1.0; }", false),
            (
                "string",
                "@pure fn f(x:String)->String { return x; }",
                false,
            ),
            (
                "branch",
                "@pure fn f(x:i64)->i64 { if x>0 { return x; } return 0; }",
                false,
            ),
            (
                "loop",
                "@pure fn f()->i64 { let mut x=0; while x<3 { x=x+1; } return x; }",
                false,
            ),
            (
                "forward pure",
                "@pure fn f()->i64 { return g(); } @pure fn g()->i64 { return 2; }",
                false,
            ),
            (
                "known ordinary",
                "@pure fn f()->i64 { return g(); } fn g()->i64 { return 2; }",
                false,
            ),
            (
                "recursive",
                "@pure fn f(x:i64)->i64 { if x<1 {return 0;} return f(x-1); }",
                false,
            ),
            (
                "mutual recursion",
                "@pure fn f(x:i64)->i64 { return g(x); } @pure fn g(x:i64)->i64 { return f(x); }",
                false,
            ),
            ("no declaration", "fn f() { println(1); }", false),
            (
                "combined",
                "@pure @effects(no_wait) fn f()->i64 { return 1; }",
                false,
            ),
            (
                "field read",
                "class C { pub x:i64; } @pure fn f(c:C)->i64 { return c.x; }",
                false,
            ),
            (
                "field write",
                "class C { pub x:i64; } @pure fn f(c:&mut C) { c.x=2; }",
                true,
            ),
            (
                "static read",
                "class C { pub static mut x:i64=1; } @pure fn f()->i64 { return C::x; }",
                true,
            ),
            (
                "static write",
                "class C { pub static mut x:i64=1; } @pure fn f() { C::x=2; }",
                true,
            ),
            ("print", "@pure fn f() { println(1); }", true),
            (
                "transitive",
                "@pure fn f() { middle(); } fn middle() { leaf(); } fn leaf() { println(1); }",
                true,
            ),
            (
                "indirect",
                "@pure fn f(g:fn()->i64)->i64 { return g(); }",
                true,
            ),
            (
                "no wait write",
                "class C { pub x:i64; } @effects(no_wait) fn g(c:&mut C) { c.x=2; } @pure fn f(c:&mut C) { g(&mut c); }",
                true,
            ),
            ("defer", "@pure fn f() { defer { println(1); } }", true),
            ("sleep", "@pure fn f() { sleep(1); }", true),
            (
                "spawn",
                "fn g() -> i64 { return 1; } @pure fn f() -> i64 { let t = spawn g(); return t.join(); }",
                true,
            ),
            ("channel", "@pure fn f(c:Channel<i64>) { c.recv(); }", true),
            (
                "dynamic",
                "open class C { @pure pub open fn g(self)->i64 { return 1; } } @pure fn f(c:C)->i64 { return c.g(); }",
                true,
            ),
            (
                "direct method",
                "class C { @pure pub fn g(self)->i64 { return 1; } } @pure fn f(c:C)->i64 { return c.g(); }",
                false,
            ),
            (
                "inherited direct method",
                "open class B { @pure pub fn g(self)->i64 { return 1; } } class C extends B {} @pure fn f(c:C)->i64 { return c.g(); }",
                false,
            ),
            (
                "array read",
                "import std::collections::Array; @pure fn f(a:Array<i64>)->i64 { return a[0]; }",
                true,
            ),
            (
                "lambda value",
                "@pure fn f() { let g=|| { println(1); }; }",
                false,
            ),
        ];
        for (name, source, rejected) in cases {
            for source in [
                source.to_string(),
                source.replace("@pure", "@effects(pure)"),
            ] {
                let diagnostics = check_source(&format!("{source} fn main() {{}}"));
                let errors: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(
                    errors.iter().any(|d| d.code == ErrorCode::E2610),
                    rejected,
                    "{name}: {errors:?}"
                );
                assert!(
                    errors.iter().all(|d| d.code == ErrorCode::E2610),
                    "{name}: unexpected errors {errors:?}"
                );
            }
        }
    }

    #[test]
    fn pure_colorless_migration() {
        // Ordinary calls execute in the current task. Purity describes the
        // checked body; creating or observing another task is not pure.
        for (name, declarations, rejected) in [
            (
                "ordinary call",
                "fn leaf(x:i64)->i64{return x;} @effects(pure) fn f(x:i64)->i64{return leaf(x);}",
                false,
            ),
            (
                "branch",
                "@effects(pure) fn f(x:i64)->i64{if x>0{return x;}return 0;}",
                false,
            ),
            (
                "string",
                "@effects(pure) fn f(s:String)->i64{return s.len();}",
                false,
            ),
            (
                "frozen",
                "@effects(pure) fn f(a:FrozenArray<i64>)->i64{return a.len();}",
                false,
            ),
            (
                "immutable",
                "class Value {pub x:i64;} @effects(pure) fn f(v:Value)->i64{return v.x;}",
                false,
            ),
            (
                "inherited",
                "open class Base {pub fn value(self)->i64{return 1;}} class Derived extends Base {} @effects(pure) fn f(v:Derived)->i64{return v.value();}",
                false,
            ),
            (
                "callable creation",
                "@effects(pure) fn f(){let function=|| 1;}",
                false,
            ),
            (
                "verified",
                "@verified @effects(pure) fn f(x:i64)->i64 ensures result==x {return x;}",
                false,
            ),
            ("panic", "@effects(pure) fn f(){panic(\"stop\");}", false),
            (
                "panic argument io",
                "fn message()->String{println(1);return \"stop\";} @effects(pure) fn f(){panic(message());}",
                true,
            ),
            (
                "panic interpolation",
                "@effects(pure) fn f(){panic(\"{}\",1);}",
                true,
            ),
            ("sleep", "@effects(pure) fn f(){sleep(1);}", true),
            (
                "clock",
                "import std::time; @effects(pure) fn f()->i64{return time::now_ns();}",
                true,
            ),
            (
                "channel",
                "@effects(pure) fn f(c:Channel<i64>)->i64{return c.recv();}",
                true,
            ),
            (
                "select",
                "@effects(pure) fn f(c:Channel<i64>){select {let v=c.recv()=>{} sleep(1)=>{}}}",
                true,
            ),
            (
                "lock",
                "@effects(pure) fn f(m:Mutex<i64>){lock m as n {let x=n;}}",
                true,
            ),
            (
                "task handle",
                "@effects(pure) fn f(t:Task<i64>)->i64{return t.join();}",
                true,
            ),
            (
                "explicit spawn",
                "fn leaf()->i64{return 1;} @effects(pure) fn f()->i64{let t=spawn leaf();return t.join();}",
                true,
            ),
            (
                "open override dispatch",
                "open class Base {pub open fn value(self)->i64{return 1;}} class Derived extends Base {pub override fn value(self)->i64{return 2;}} @effects(pure) fn f(v:Base)->i64{return v.value();}",
                true,
            ),
            (
                "unknown callable",
                "@effects(pure) fn f(g:fn()->i64)->i64{return g();}",
                true,
            ),
            (
                "shared field",
                "class Value {pub x:i64;} fn change(v:&mut Value){v.x=2;} @effects(pure) fn f(v:Value)->i64{return v.x;}",
                true,
            ),
        ] {
            let errors: Vec<_> = check_source(&format!("{declarations} fn main(){{}}"))
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert_eq!(
                errors.iter().any(|d| d.code == ErrorCode::E2610),
                rejected,
                "{name}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2610),
                "{name}: {errors:?}"
            );
        }
    }

    #[test]
    fn purity_immutable_data_reads() {
        for (name, source, rejected) in [
            (
                "frozen indexing",
                "@pure fn f(a:FrozenArray<i64>)->i64 {return a[0];}",
                false,
            ),
            (
                "frozen length",
                "@pure fn f(a:FrozenArray<i64>)->i64 {return a.len();}",
                false,
            ),
            (
                "frozen iteration",
                "@pure fn f(a:FrozenArray<i64>)->i64 {let mut n=0;for x in a {n=x;}return n;}",
                false,
            ),
            (
                "nested record",
                "class Inner {pub x:i64;} class Outer {pub inner:Inner;} @pure fn f(o:Outer)->i64 {return o.inner.x;}",
                false,
            ),
            (
                "foreign mutation",
                "class C {pub x:i64;} fn change(c:&mut C){c.x=3;} @pure fn f(c:C)->i64{return c.x;}",
                true,
            ),
            (
                "mutable descendant",
                "class C {pub a:Array<i64>;} @pure fn f(c:C)->i64{return c.a[0];}",
                true,
            ),
            (
                "mutable frozen element",
                "class C {pub x:i64;} fn change(c:&mut C){c.x=3;} @pure fn f(a:FrozenArray<C>)->i64{return a[0].x;}",
                true,
            ),
            (
                "open record",
                "open class C {pub x:i64;} @pure fn f(c:C)->i64{return c.x;}",
                true,
            ),
            (
                "recursive record",
                "class C {pub child:C;pub x:i64;} @pure fn f(c:C)->i64{return c.x;}",
                true,
            ),
            (
                "identity remains impure",
                "class C {pub x:i64;} @pure fn f(a:C,b:C)->bool{return a==b;}",
                true,
            ),
        ] {
            let source = format!("import std::collections::Array; {source} fn main() {{}}");
            let errors: Vec<_> = check_source(&source)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert_eq!(
                errors.iter().any(|d| d.code == ErrorCode::E2610),
                rejected,
                "{name}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2610),
                "{name}: {errors:?}"
            );
        }
    }

    #[test]
    fn purity_immutable_depth_is_relative_to_the_requested_root() {
        let mut source = String::from("class N0{pub value:i64;}");
        for n in 1..=130 {
            source += &format!("class N{n}{{pub value:N{};}}", n - 1);
        }
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        for sequence in [[130, 127, 128, 0], [0, 127, 128, 130]] {
            let mut cache = Immutable::default();
            for n in sequence {
                assert_eq!(
                    checker.verification_immutable_type(&Type::Named(format!("N{n}")), &mut cache),
                    n <= 127
                );
            }
        }
    }

    #[test]
    fn purity_immutable_type_cache_and_rejection() {
        for size in [8, 16, 32] {
            let mut source = String::from("class Leaf {pub value:i64;}");
            for i in 0..size {
                let child = if i == 0 {
                    "Leaf".into()
                } else {
                    format!("N{}", i - 1)
                };
                source.push_str(&format!("class N{i} {{pub child:{child};}}"));
            }
            source.push_str(
                "enum Data {One(i64), Flag(bool)} class Cycle {pub next:Cycle;} fn main() {}",
            );
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty());
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            let mut cache = Immutable::default();
            for i in (0..size).rev() {
                assert!(
                    checker.verification_immutable_type(&Type::Named(format!("N{i}")), &mut cache)
                );
            }
            assert_eq!(cache.len(), size + 2);
            let count = cache.len();
            for _ in 0..size {
                assert!(checker.verification_immutable_type(
                    &Type::Named(format!("N{}", size - 1)),
                    &mut cache
                ));
            }
            assert_eq!(cache.len(), count);
            assert!(checker.verification_immutable_type(&Type::Named("Data".into()), &mut cache));
            for ty in [
                Type::Named("Cycle".into()),
                Type::Named("AtomicI64".into()),
                Type::Named("Missing".into()),
                Type::Array(Box::new(Type::I64)),
            ] {
                assert!(!checker.verification_immutable_type(&ty, &mut cache));
            }
            eprintln!("immutable chain={size} distinct cached types={count}");
        }
    }

    #[test]
    fn purity_unsupported_allocations_are_unknown() {
        for body in [
            "let xs = [1, 2];",
            "let xs = [[1], [2]];",
            "let xs: Array<i64> = [];",
            "let c = new C(1);",
            "let c = C { x: 1 };",
        ] {
            let legacy_object = body.contains("C {");
            for transitive in [false, true] {
                let functions = if transitive {
                    format!("@pure fn f() {{ helper(); }} fn helper() {{ {body} }}")
                } else {
                    format!("@pure fn f() {{ {body} }}")
                };
                let source = format!(
                    "import std::collections::Array; class C {{ pub x:i64; }} {functions} fn main() {{}}"
                );
                let diagnostics = check_source(&source);
                let errors: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(
                    errors.len(),
                    1 + usize::from(legacy_object),
                    "{source}: {errors:?}"
                );
                let purity = errors
                    .iter()
                    .find(|d| d.code == ErrorCode::E2610)
                    .expect("purity diagnostic");
                assert!(purity.message.contains("UNKNOWN"), "{source}: {errors:?}");
                if transitive {
                    assert!(
                        purity.notes.iter().any(|n| n.contains("f -> helper")),
                        "{errors:?}"
                    );
                }
                let plain = check_source(&source.replace("@pure ", ""));
                assert!(
                    plain.iter().all(|d| d.severity != Severity::Error
                        || (legacy_object && d.code == ErrorCode::E0102)),
                    "{plain:?}"
                );
            }
        }
    }

    #[test]
    fn purity_closure_allocation_uses_resolved_type() {
        for (body, rejected) in [
            ("let g = || x;", true),
            ("let g: fn() -> i64 = || x;", true),
            ("let g = || 1;", false),
            ("let g: fn() -> i64 = || 1;", false),
            ("let g = || { println(1); };", false),
            ("let g = || { let h = || x; };", true),
            ("let g = || { let y = 1; let h = || y; };", false),
        ] {
            for transitive in [false, true] {
                let functions = if transitive {
                    format!("@pure fn f(x:i64) {{ helper(x); }} fn helper(x:i64) {{ {body} }}")
                } else {
                    format!("@pure fn f(x:i64) {{ {body} }}")
                };
                let source = format!("{functions} fn main() {{}}");
                let diagnostics = check_source(&source);
                let errors: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(errors.len(), usize::from(rejected), "{source}: {errors:?}");
                if rejected {
                    assert_eq!(errors[0].code, ErrorCode::E2610, "{errors:?}");
                    assert!(errors[0].message.contains("UNKNOWN"), "{errors:?}");
                    if transitive {
                        assert!(
                            errors[0].notes.iter().any(|n| n.contains("f -> helper")),
                            "{errors:?}"
                        );
                    }
                }
                let plain = check_source(&source.replace("@pure ", ""));
                assert!(
                    plain.iter().all(|d| d.severity != Severity::Error),
                    "{plain:?}"
                );
            }
        }
    }

    #[test]
    fn purity_string_and_enum_allocations_are_unknown() {
        for (declarations, result, body, rejected) in [
            ("", "String", "return a + b;", true),
            ("", "String", "return (a + b) + a;", true),
            ("", "String", "return a;", false),
            ("", "i64", "return 1 + 2;", false),
            (
                "enum Pair { Values(i64,i64) }",
                "Pair",
                "return Pair::Values(1,2);",
                true,
            ),
            (
                "enum Pair { Values(i64,i64) }",
                "Pair",
                "let p:Pair = Pair::Values(1,2); return p;",
                true,
            ),
            (
                "enum Pair { Values(i64,i64) }",
                "Pair",
                "return Values(1,2);",
                true,
            ),
            ("enum Pair { Empty }", "Pair", "return Pair::Empty;", true),
            ("enum Pair { Empty }", "Pair", "return Empty;", true),
            (
                "enum Pair<T> { Value(T) }",
                "Pair<i64>",
                "return Pair::Value(1);",
                true,
            ),
        ] {
            for transitive in [false, true] {
                let functions = if transitive {
                    format!(
                        "@pure fn f(a:String,b:String)->{result} {{ return helper(a,b); }} fn helper(a:String,b:String)->{result} {{ {body} }}"
                    )
                } else {
                    format!("@pure fn f(a:String,b:String)->{result} {{ {body} }}")
                };
                let source = format!("{declarations} {functions} fn main() {{}}");
                let diagnostics = check_source(&source);
                let errors: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(errors.len(), usize::from(rejected), "{source}: {errors:?}");
                if rejected {
                    assert_eq!(errors[0].code, ErrorCode::E2610, "{errors:?}");
                    assert!(errors[0].message.contains("UNKNOWN"), "{errors:?}");
                    if transitive {
                        assert!(
                            errors[0].notes.iter().any(|n| n.contains("f -> helper")),
                            "{errors:?}"
                        );
                    }
                }
                let plain = check_source(&source.replace("@pure ", ""));
                assert!(
                    plain.iter().all(|d| d.severity != Severity::Error),
                    "{plain:?}"
                );
            }
        }
    }

    #[test]
    fn purity_try_propagation_is_unknown() {
        for (declarations, params, args, result, body) in [
            (
                "",
                "x:Option<i64>",
                "x",
                "Option<i64>",
                "let n = x?; return x;",
            ),
            (
                "",
                "x:Result<i64,i64>",
                "x",
                "Result<i64,i64>",
                "let n = x?; return x;",
            ),
            (
                "interface Into<T> { fn into(self)->T; } class Dest {} class Source implements Into<Dest> { pub dest:Dest; pub fn into(self)->Dest { println(97); return self.dest; } }",
                "x:Result<i64,Source>, y:Result<i64,Dest>",
                "x,y",
                "Result<i64,Dest>",
                "let n = x?; return y;",
            ),
        ] {
            for transitive in [false, true] {
                let functions = if transitive {
                    format!(
                        "@pure fn f({params})->{result} {{ return helper({args}); }} fn helper({params})->{result} {{ {body} }}"
                    )
                } else {
                    format!("@pure fn f({params})->{result} {{ {body} }}")
                };
                let source = format!("{declarations} {functions} fn main() {{}}");
                let diagnostics = check_source(&source);
                let errors: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(errors.len(), 1, "{source}: {errors:?}");
                assert_eq!(errors[0].code, ErrorCode::E2610, "{errors:?}");
                assert!(errors[0].message.contains("UNKNOWN"), "{errors:?}");
                if transitive {
                    assert!(
                        errors[0].notes.iter().any(|n| n.contains("f -> helper")),
                        "{errors:?}"
                    );
                }
                let plain = check_source(&source.replace("@pure ", ""));
                assert!(
                    plain.iter().all(|d| d.severity != Severity::Error),
                    "{plain:?}"
                );
            }
        }
    }

    #[test]
    fn purity_cause_path() {
        let errors = check_source(
            "@pure fn f() { middle(); } fn middle() { leaf(); } fn leaf() { println(1); } fn main() {}",
        );
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E2610
                && d.notes.iter().any(|n| n.contains("f -> middle -> leaf"))),
            "{errors:?}"
        );
    }

    #[test]
    fn purity_attribute_syntax_and_storage() {
        for source in ["@pure() fn f() {}", "@pure class C {}"] {
            let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
            let (_, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(!errors.is_empty(), "{source}");
        }
        let tokens = crate::lexer::Lexer::new("@pure pub fn f() {}")
            .tokenize()
            .unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let json = serde_json::to_string(&program).unwrap();
        let restored: Program = serde_json::from_str(&json).unwrap();
        let Item::Function(f) = &restored.items[0] else {
            panic!("function");
        };
        assert_eq!(f.effect_contracts[0].kind, EffectContractKind::Pure);
    }

    #[test]
    fn purity_propagation_work_bounds() {
        for n in [16, 64, 256, 1024] {
            for shape in ["chain", "fan", "cycle"] {
                let ids: Vec<_> = (0..n).map(|i| FunctionId::free(format!("f{i}"))).collect();
                let mut nodes: HashMap<_, _> =
                    ids.iter().map(|&id| (id, Node::default())).collect();
                nodes.get_mut(&ids[n - 1]).unwrap().summary = PuritySummary(15);
                let mut reverse: HashMap<_, Vec<_>> = HashMap::new();
                for i in 0..n - 1 {
                    let callee = if shape == "fan" { n - 1 } else { i + 1 };
                    reverse.entry(ids[callee]).or_default().push((ids[i], None));
                }
                if shape == "cycle" {
                    reverse.entry(ids[0]).or_default().push((ids[n - 1], None));
                }
                let edges = n - 1 + usize::from(shape == "cycle");
                let work = propagate(&mut nodes, &reverse, &ids);
                assert_eq!(work, 4 * edges);
                assert!(nodes.values().all(|n| n.summary == PuritySummary(15)));
                println!("{shape} nodes={n} edges={edges} edge_visits={work}");
            }
        }
    }
}

/// Direct evidence of a default body, before propagation through call edges.
/// Injected receivers reuse it in the declaring environment rather than scan
/// a foreign body without its expression/type identities.
#[derive(Clone, Debug)]
pub(crate) struct DefaultSeed {
    origin: Span,
    summary: PuritySummary,
    roots: [Option<Span>; 4],
}
impl PartialEq for DefaultSeed {
    fn eq(&self, other: &Self) -> bool {
        let relative = |seed: &Self| {
            seed.roots.map(|span| {
                span.map(|s| {
                    (
                        s.file_id,
                        s.start as isize - seed.origin.start as isize,
                        s.end as isize - seed.origin.start as isize,
                        s.line as isize - seed.origin.line as isize,
                        if s.line == seed.origin.line {
                            s.col as isize - seed.origin.col as isize
                        } else {
                            s.col as isize
                        },
                    )
                })
            })
        };
        self.summary == other.summary && relative(self) == relative(other)
    }
}
impl Eq for DefaultSeed {}
impl DefaultSeed {
    fn node(&self, origin: Span) -> Node {
        let mut roots = self.roots;
        for span in roots.iter_mut().flatten() {
            crate::compiler_db::resident::rebase_owner_span(self.origin, origin, span);
        }
        Node {
            summary: self.summary,
            roots,
            next: Default::default(),
        }
    }
}

#[derive(Default)]
struct Node {
    summary: PuritySummary,
    roots: [Option<Span>; 4],
    next: [Option<(FunctionId, Option<Span>)>; 4],
}
impl Node {
    fn seed(&mut self, bits: PuritySummary, span: Span) {
        self.summary.insert(bits);
        for (i, bit) in PuritySummary::BITS.iter().enumerate() {
            if bits.contains(*bit) && self.roots[i].is_none() {
                self.roots[i] = Some(span);
            }
        }
    }
}

/// Each bit enters each node once. Edges are visited at most four times;
/// next-hop witnesses share paths rather than copying a chain at every node.
fn propagate(
    nodes: &mut HashMap<FunctionId, Node>,
    reverse: &HashMap<FunctionId, Vec<(FunctionId, Option<Span>)>>,
    seeds: &[FunctionId],
) -> usize {
    let mut queue = VecDeque::new();
    for &id in seeds {
        for (i, bit) in PuritySummary::BITS.iter().enumerate() {
            if nodes[&id].summary.contains(*bit) {
                queue.push_back((id, i));
            }
        }
    }
    let mut work = 0;
    while let Some((callee, i)) = queue.pop_front() {
        for &(caller, span) in reverse.get(&callee).into_iter().flatten() {
            work += 1;
            let node = nodes.get_mut(&caller).expect("indexed caller");
            let bit = PuritySummary::BITS[i];
            if !node.summary.contains(bit) {
                node.summary.insert(bit);
                node.next[i] = Some((callee, span));
                queue.push_back((caller, i));
            }
        }
    }
    work
}

/// Values are the ordered short-circuit observations used by the parallel
/// suggestion adapter. Only context-independent results enter the memo.
#[derive(Default)]
pub(crate) struct Immutable {
    pub(crate) values: HashMap<Type, bool>,
    heights: HashMap<Type, usize>,
    stack: Vec<usize>,
}
impl std::ops::Deref for Immutable {
    type Target = HashMap<Type, bool>;
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}
impl Immutable {
    fn observe(&mut self, height: usize) {
        if let Some(parent) = self.stack.last_mut() {
            *parent = (*parent).max(height + 1);
        }
    }
}

/// Shared immutable-type proof over the compiler's checked symbol table.
/// Query clients keep their own cache; no extra work is added to checking.
pub(crate) fn immutable_type(
    symbols: &crate::semantic::symbols::SymbolTable,
    ty: &Type,
    cache: &mut Immutable,
) -> bool {
    immutable_type_at(symbols, ty, cache, 0, None)
}
fn immutable_type_at(
    symbols: &crate::semantic::symbols::SymbolTable,
    ty: &Type,
    cache: &mut Immutable,
    depth: usize,
    checker: Option<&TypeChecker>,
) -> bool {
    if depth > 128 {
        cache.observe(129);
        return false;
    }
    let retained = checker
        .and_then(|c| c.effect_queries.as_ref())
        .and_then(|(q, u)| q.fields.immutable_value(*u, ty));
    let _walk = checker.and_then(|c| {
        let (q, unit) = c.effect_queries.as_ref()?;
        q.fields.immutable(
            *unit,
            c.local.current_effect_callable,
            ty,
            cache.heights.contains_key(ty) || retained.is_some(),
        )
    });
    if let Some((known, height)) =
        retained.or_else(|| cache.heights.get(ty).map(|&h| (cache.values[ty], h)))
    {
        cache.observe(height);
        return known && height + depth <= 128;
    }
    cache.heights.insert(ty.clone(), 0);
    cache.values.insert(ty.clone(), false);
    cache.stack.push(0);
    use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
    let result = match ty {
        Type::I8
        | Type::I16
        | Type::I32
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::Char
        | Type::U8
        | Type::I64
        | Type::Bool
        | Type::String => true,
        Type::Generic(name, args) if Builtin::from_name(name) == Some(Builtin::FrozenArray) => {
            args.len() == 1 && immutable_type_at(symbols, &args[0], cache, depth + 1, checker)
        }
        Type::Named(name) | Type::Generic(name, _) if Builtin::from_name(name).is_none() => {
            if let Some(en) = symbols.lookup_enum(name) {
                let args = match ty {
                    Type::Generic(_, args) => args.as_slice(),
                    _ => &[],
                };
                en.type_params.len() == args.len()
                    && en.instantiate(args).variants.iter().all(|variant| {
                        variant.payload_types.iter().all(|payload| {
                            immutable_type_at(symbols, payload, cache, depth + 1, checker)
                        })
                    })
            } else if let Some(class) = symbols.lookup_class(name) {
                matches!(ty, Type::Named(_))
                    && !class.is_open
                    && class.base_class.is_none()
                    && class.instance_field_order.iter().all(|(field, _)| {
                        let name = field;
                        let field = &class.fields[name];
                        !checker.map_or(field.reassigned, |c| c.observed_field_write(name, field))
                            && immutable_type_at(symbols, &field.ty, cache, depth + 1, checker)
                    })
            } else {
                false
            }
        }
        _ => false,
    };
    let height = cache.stack.pop().expect("active immutable query");
    cache.observe(height);
    if height + depth > 128 {
        cache.heights.remove(ty);
        return false;
    }
    cache.values.insert(ty.clone(), result);
    cache.heights.insert(ty.clone(), height);
    if let Some((q, u)) = checker.and_then(|c| c.effect_queries.as_ref()) {
        q.fields.issue_immutable(*u, ty, (result, height));
    }
    result
}

impl TypeChecker {
    fn static_constant_read(&self, id: ExprId, class: &str, field: &str) -> bool {
        let class = self
            .static_call_classes
            .get(&id)
            .map(ToString::to_string)
            .or_else(|| self.resolve_static_call_class_quiet(class))
            .unwrap_or_else(|| class.to_owned());
        self.lookup_static_prop_in_hierarchy(&class, field)
            .is_some_and(|(_, info)| info.constant_data)
    }

    /// Immutable proof data is narrower than Sync: atomics and locks are Sync
    /// but their reads are not mathematical values. Cache failures as well as
    /// successes; a provisional failure rejects recursive data graphs.
    pub(super) fn verification_immutable_type(&self, ty: &Type, cache: &mut Immutable) -> bool {
        if self
            .effect_queries
            .as_ref()
            .is_some_and(|(q, _)| q.observes_fields())
        {
            immutable_type_at(&self.symbols, ty, cache, 0, Some(self))
        } else {
            immutable_type(&self.symbols, ty, cache)
        }
    }

    fn purity_body(
        &self,
        body: &Block,
        params: &[Param],
        external: bool,
        immutable: &mut Immutable,
    ) -> Node {
        let mut node = self.purity_root(
            AstEvent::Block(body),
            params.iter().map(|p| {
                (
                    p.name.clone(),
                    matches!(p.mode, ParamMode::Reference { .. }),
                )
            }),
            immutable,
        );
        if external {
            node.seed(PuritySummary::UNKNOWN, body.span);
        }
        node
    }

    fn scalar_option_construction(&self, expr: &Expr) -> bool {
        self.expr_types.get(&expr.id()).is_some_and(|ty| {
            matches!(ty, Type::Generic(name, args) if name == "Option"
                && args.len() == 1 && args[0].scalar_layout().is_some())
        }) && (self.enum_variant_resolutions.contains_key(&expr.id())
            || matches!(&expr.kind, ExprKind::StaticCall { data: c }
                    if c.class == "Option" && self.static_call_enum_key(&c.class).is_some()))
    }

    fn mutable_map_read(&self, expr: &Expr) -> bool {
        use crate::semantic::builtin_types::{self, BuiltinTypeId};
        use crate::semantic::intrinsics::Intrinsic;
        let ExprKind::MethodCall { data } = &expr.kind else {
            return false;
        };
        matches!(
            self.builtin_calls.get(&expr.id()),
            Some(Intrinsic::MapGetOr | Intrinsic::MapIsEmpty)
        ) && !self
            .expr_types
            .get(&data.object.id())
            .is_some_and(|ty| builtin_types::is(ty, BuiltinTypeId::FrozenMap))
    }

    fn purity_root(
        &self,
        root: AstEvent<'_>,
        params: impl Iterator<Item = (String, bool)>,
        immutable: &mut Immutable,
    ) -> Node {
        let mut node = Node::default();
        let mut references = crate::semantic::scopes::Scopes::with_frame(params);
        let mut walk = AstWalk::new(root);
        while let Some(event) = walk.next() {
            match event {
                AstEvent::EnterScope => references.push(),
                AstEvent::ExitScope => references.pop(),
                AstEvent::Bind(name) => references.insert(name.to_owned(), false),
                AstEvent::Expr(expr) => {
                    let bit = match expr {
                        // A spawned task runs concurrently with this body.
                        _ if expr.spawn_keyword().is_some() => {
                            Some(PuritySummary::NONDETERMINISTIC)
                        }
                        // Interpolated panics may perform implicit formatting.
                        // A single checked String message only raises a language fault.
                        Expr {
                            kind: ExprKind::Call { data: call },
                            ..
                        } if call.args.len() != 1
                            && self.builtin_calls.free(&expr.id())
                                == Some(crate::semantic::intrinsics::FreeBuiltin::Panic) =>
                        {
                            Some(PuritySummary::UNKNOWN)
                        }
                        _ if self.mutable_map_read(expr) => Some(PuritySummary::READ_EXTERNAL),
                        // Allocation is outside the supported purity subset.
                        // Literal allocations have no resolved call edge, and
                        // a constructor's body alone cannot prove allocation pure.
                        Expr {
                            kind: ExprKind::ArrayLiteral { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::ObjectLiteral { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::New { .. },
                            ..
                        } => Some(PuritySummary::UNKNOWN),
                        // Failure paths can allocate an enum and invoke an
                        // implicit Into conversion absent from the call graph.
                        Expr {
                            kind: ExprKind::TryPropagate { .. },
                            ..
                        } => Some(PuritySummary::UNKNOWN),
                        Expr {
                            kind: ExprKind::Binary { data: b },
                            ..
                        } if b.op == BinOp::Add
                            && self.expr_types.get(&expr.id()) == Some(&Type::String) =>
                        {
                            Some(PuritySummary::UNKNOWN)
                        }
                        // Scalar Options are immutable register pairs; creating
                        // their tag/payload neither allocates nor exposes identity.
                        _ if self.scalar_option_construction(expr) => None,
                        // Contextual variants can bypass call-edge recording.
                        // Use the same resolved enum identity as lowering, not
                        // the presence of an ordinary function call edge.
                        Expr {
                            kind: ExprKind::Call { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Var { .. },
                            ..
                        } if self.enum_variant_resolutions.contains_key(&expr.id()) => {
                            Some(PuritySummary::UNKNOWN)
                        }
                        Expr {
                            kind: ExprKind::StaticCall { data: c },
                            ..
                        } if self.static_call_enum_key(&c.class).is_some() => {
                            Some(PuritySummary::UNKNOWN)
                        }
                        Expr {
                            kind: ExprKind::StaticField { data: c },
                            ..
                        } if self.static_call_enum_key(&c.class).is_some() => {
                            Some(PuritySummary::UNKNOWN)
                        }
                        Expr {
                            kind:
                                ExprKind::FieldAccess {
                                    object: receiver, ..
                                },
                            ..
                        }
                        | Expr {
                            kind:
                                ExprKind::Index {
                                    array: receiver, ..
                                },
                            ..
                        } => (!self
                            .expr_types
                            .get(&receiver.id())
                            .is_some_and(|ty| self.verification_immutable_type(ty, immutable)))
                        .then_some(PuritySummary::READ_EXTERNAL),
                        Expr {
                            kind: ExprKind::StaticField { data: c },
                            ..
                        } => (!self.static_constant_read(expr.id(), &c.class, &c.field))
                            .then_some(PuritySummary::READ_EXTERNAL),
                        Expr {
                            id: _c_id,
                            kind: ExprKind::StaticCall { data: c },
                            span: _c_span,
                            ..
                        } if self.is_static_field_call(Expr {
                            span: _c_span.to_owned(),
                            id: _c_id.to_owned(),
                            kind: c,
                        }) && self
                            .symbols
                            .lookup_module_func(&c.class, &c.method)
                            .is_none_or(|f| f.constant.is_none()) =>
                        {
                            (!self.static_constant_read(expr.id(), &c.class, &c.method))
                                .then_some(PuritySummary::READ_EXTERNAL)
                        }
                        Expr {
                            kind: ExprKind::Var { name },
                            ..
                        } if references.get(name).copied().unwrap_or(false) => {
                            Some(PuritySummary::READ_EXTERNAL)
                        }
                        Expr {
                            kind: ExprKind::Print { .. },
                            ..
                        } => Some(PuritySummary::WRITE_EXTERNAL),
                        Expr {
                            kind: ExprKind::Select { .. },
                            ..
                        } => Some(PuritySummary::NONDETERMINISTIC),
                        Expr {
                            kind: ExprKind::Binary { data: b },
                            ..
                        } if matches!(b.op, BinOp::Eq | BinOp::Ne)
                            && self.expr_types.get(&b.lhs.id()).is_some_and(|t| {
                                !matches!(
                                    t,
                                    Type::I8
                                        | Type::I16
                                        | Type::I32
                                        | Type::U16
                                        | Type::U32
                                        | Type::U64
                                        | Type::Char
                                        | Type::U8
                                        | Type::I64
                                        | Type::F64
                                        | Type::Bool
                                        | Type::String
                                )
                            }) =>
                        {
                            Some(PuritySummary::NONDETERMINISTIC)
                        }
                        Expr {
                            kind: ExprKind::Lambda { data: _lambda },

                            id: _lambda_id,
                            ..
                        } => {
                            // Only a captured environment allocates per
                            // evaluation; a captureless value is one shared,
                            // permanent object. Creation never runs the body.
                            walk.skip_children();
                            self.lambda_allocates_environment(_lambda_id.to_owned())
                                .then_some(PuritySummary::UNKNOWN)
                        }
                        _ => None,
                    };
                    if let Some(bit) = bit {
                        node.seed(bit, expr.span());
                    }
                }
                AstEvent::Stmt(stmt) => {
                    let bit = match stmt {
                        Stmt::FieldAssign(_)
                        | Stmt::StaticFieldAssign(_)
                        | Stmt::IndexAssign(_) => Some(PuritySummary::WRITE_EXTERNAL),
                        Stmt::Assign(s) if references.get(&s.name).copied().unwrap_or(false) => {
                            Some(PuritySummary::WRITE_EXTERNAL)
                        }
                        Stmt::Lock(_) => Some(PuritySummary::NONDETERMINISTIC),
                        Stmt::For(s) if !matches!(s.iterable.kind, ExprKind::Range { .. }) => {
                            (!self.expr_types.get(&s.iterable.id()).is_some_and(|ty| {
                                crate::semantic::builtin_types::unary_arg(
                                    ty,
                                    crate::semantic::builtin_types::BuiltinTypeId::FrozenArray,
                                )
                                .is_some()
                                    && self.verification_immutable_type(ty, immutable)
                            }))
                            .then_some(PuritySummary::READ_EXTERNAL)
                        }
                        _ => None,
                    };
                    if let Some(bit) = bit {
                        node.seed(bit, stmt.span());
                    }
                }
                _ => {}
            }
        }
        node
    }

    /// Lambda bodies have independent call graph identities. Scan each subtree
    /// once, retaining the parent body identity for contextual lambda lookup.
    fn purity_lambdas(
        &mut self,
        program: &Program,
        immutable: &mut Immutable,
    ) -> Vec<(FunctionId, Span, Node)> {
        let mut pending: Vec<_> = super::effect_contracts::contract_body_roots(program)
            .into_iter()
            .map(|root| (root.body_id, root.function, root.root))
            .collect();
        let origins: HashMap<_, _> = if self.body_queries.is_none() {
            self.indirect_lock
                .values
                .iter()
                .filter_map(|value| Some(((value.creator, value.span), value.target?)))
                .collect()
        } else {
            HashMap::new()
        };
        let mut found = Vec::new();
        while let Some((parent, creator, root)) = pending.pop() {
            let mut walk = AstWalk::new(root);
            while let Some(event) = walk.next() {
                let AstEvent::Lambda(lambda) = event else {
                    continue;
                };
                walk.skip_children();
                let id = self
                    .body_queries
                    .as_ref()
                    .and_then(|queries| queries.index().lambda_in(parent, lambda.id))
                    .or(match &lambda.body {
                        LambdaBody::Block(body) => Some(body.id),
                        _ => None,
                    });
                let Some(id) = id else {
                    continue;
                };
                let root = match &lambda.body {
                    LambdaBody::Block(body) => AstEvent::Block(body),
                    LambdaBody::Expr(expr) => AstEvent::Expr(expr),
                };
                let callable = if self.body_queries.is_none() {
                    origins
                        .get(&(Some(creator), lambda.span))
                        .copied()
                        .unwrap_or_else(|| FunctionId::lambda(id))
                } else {
                    FunctionId::lambda(id)
                };
                self.local.current_effect_callable = Some(callable);
                let mut node = self.purity_root(
                    root,
                    lambda.params.iter().map(|p| (p.name.clone(), false)),
                    immutable,
                );
                if !matches!(self.expr_types.get(&lambda.id), Some(Type::Fn(..)))
                    || !self
                        .lambda_captures
                        .get(&lambda.id)
                        .is_some_and(|captures| {
                            captures.iter().all(|capture| {
                                !capture.mutable
                                    && self.verification_immutable_type(&capture.ty, immutable)
                            })
                        })
                {
                    node.seed(PuritySummary::UNKNOWN, lambda.span);
                }
                found.push((callable, lambda.span, node));
                pending.push((id, callable, root));
            }
        }
        found
    }

    fn purity_nodes(
        &mut self,
        program: &Program,
        templates: bool,
    ) -> (
        HashMap<FunctionId, Node>,
        HashMap<FunctionId, Span>,
        Vec<FunctionId>,
    ) {
        let mut nodes = HashMap::new();
        let mut spans = HashMap::new();
        let mut order = Vec::new();
        let prior_owner = self.local.current_effect_callable;
        let mut immutable = Immutable::default();
        let mut defaults = HashMap::new();
        for item in &program.items {
            if let Item::Interface(interface) = item {
                for method in &interface.methods {
                    if let Some(body) = &method.default_body {
                        let id = interface_default_effect_id(&interface.name, &method.name);
                        self.local.current_effect_callable = Some(id);
                        let node = self.purity_body(body, &method.params, false, &mut immutable);
                        defaults.insert(
                            id,
                            DefaultSeed {
                                origin: method.span,
                                summary: node.summary,
                                roots: node.roots,
                            },
                        );
                    }
                }
            }
        }
        if !templates
            && !defaults.is_empty()
            && let Some((queries, unit)) = &self.effect_queries
        {
            queries.purity_defaults.borrow_mut().insert(
                *unit,
                defaults
                    .iter()
                    .map(|(&id, seed)| (id, seed.clone()))
                    .collect(),
            );
        }
        for item in &program.items {
            match item {
                Item::Function(f) => {
                    let id = FunctionId::free(&f.name);
                    self.local.current_effect_callable = Some(id);
                    nodes.insert(
                        id,
                        self.purity_body(
                            &f.body,
                            &f.params,
                            f.rust_bridge.is_some(),
                            &mut immutable,
                        ),
                    );
                    spans.insert(id, f.span);
                    order.push(id);
                }
                Item::Class(c) => {
                    for m in &c.methods {
                        let id = FunctionId::method(TypeId::local(&c.name), &m.name);
                        self.local.current_effect_callable = Some(id);
                        nodes.insert(
                            id,
                            if m.is_default_injected {
                                let seed =
                                    self.effect_queries.as_ref().and_then(|(queries, unit)| {
                                        let targets = self.effect_inputs.edges.get(&id)?;
                                        if targets.len() != 1 {
                                            return None;
                                        }
                                        let source = *targets.iter().next()?;
                                        defaults.get(&source).cloned().or_else(|| {
                                            let (provider, source) = queries
                                                .external_target(
                                                    *unit,
                                                    &source,
                                                    &self.effect_index.imports,
                                                )
                                                .unwrap_or((
                                                    *unit,
                                                    self.effect_index.local_target(source),
                                                ));
                                            queries.default_purity(provider, source)
                                        })
                                    });
                                match seed {
                                    Some(seed) => seed.node(m.span),
                                    None if templates || self.effect_queries.is_none() => {
                                        self.purity_body(&m.body, &m.params, false, &mut immutable)
                                    }
                                    None => {
                                        self.body_query_error = Some(anyhow::anyhow!(
                                            "missing default purity evidence for {id}"
                                        ));
                                        let mut node = Node::default();
                                        node.seed(PuritySummary::UNKNOWN, m.span);
                                        node
                                    }
                                }
                            } else {
                                self.purity_body(&m.body, &m.params, false, &mut immutable)
                            },
                        );
                        spans.insert(id, m.span);
                        order.push(id);
                    }
                }
                Item::Interface(i) => {
                    for m in &i.methods {
                        if m.default_body.is_some() {
                            let id = interface_default_effect_id(&i.name, &m.name);
                            nodes.insert(id, defaults[&id].node(m.span));
                            spans.insert(id, m.span);
                            order.push(id);
                        }
                    }
                }
                _ => {}
            }
        }
        for (id, span, node) in self.purity_lambdas(program, &mut immutable) {
            nodes.insert(id, node);
            spans.insert(id, span);
            order.push(id);
        }
        self.local.current_effect_callable = prior_owner;
        (nodes, spans, order)
    }
    pub(super) fn report_purity(
        &mut self,
        program: &Program,
        graph: &CallGraph,
        declarations: &[(FunctionId, EffectContract)],
        templates: bool,
    ) {
        let (mut nodes, mut spans, mut order) = self.purity_nodes(program, templates);
        if !templates && let Some(inputs) = &mut self.generics.contract_inputs {
            for (id, summary) in &mut inputs.refreshed {
                if let Some(node) = nodes.get(id) {
                    summary.local_purity = node.summary;
                }
            }
        }
        if let Some((queries, unit)) = &self.effect_queries {
            for (&(owner, source), receivers) in &queries.methods.borrow().defaults {
                if owner == *unit
                    && let Some(&span) = spans.get(&source)
                {
                    for &id in receivers {
                        nodes.entry(id).or_default();
                        spans.insert(id, span);
                        order.push(id);
                    }
                }
            }
        }
        let mut reverse: HashMap<_, Vec<_>> = HashMap::new();
        let mut external_summaries = HashMap::new();
        let mut dynamic_targets = HashMap::new();
        for (&caller, sites) in graph.iter() {
            let Some(&span) = spans.get(&caller) else {
                continue;
            };
            if sites.has_unknown || !sites.indirect_spans.is_empty() {
                nodes
                    .get_mut(&caller)
                    .expect("each indexed caller span has a corresponding purity node")
                    .seed(
                        PuritySummary::UNKNOWN,
                        sites
                            .unknown_span
                            .or_else(|| sites.indirect_spans.values().next().copied())
                            .unwrap_or(span),
                    );
            }
            for target in &sites.virtual_calls {
                let dynamic = *dynamic_targets.entry(*target).or_insert_with(|| {
                    target.owner_type().is_none_or(|owner| {
                        let name = owner.to_string();
                        self.symbols.lookup_interface(&name).is_some()
                            || self
                                .resolved_method_class(&name, target.name().as_ref())
                                .and_then(|owner| self.symbols.lookup_class(&owner))
                                .and_then(|c| c.methods.get(target.name().as_ref()))
                                .is_none_or(|m| m.is_open)
                    })
                });
                if dynamic {
                    nodes
                        .get_mut(&caller)
                        .expect("each indexed caller span has a corresponding purity node")
                        .seed(
                            PuritySummary::UNKNOWN,
                            sites.virtual_spans.get(target).copied().unwrap_or(span),
                        );
                }
            }
            for target in &sites.targets {
                // String and frozen-container lengths cannot change, even when
                // array elements are outside the immutable proof-data subset.
                if *target == crate::semantic::intrinsics::Intrinsic::FrozenArrayLen.function_id()
                    || *target == crate::semantic::intrinsics::Intrinsic::StringLen.function_id()
                    || matches!(
                        crate::semantic::intrinsics::Intrinsic::from_function_id(target),
                        Some(
                            crate::semantic::intrinsics::Intrinsic::IntegerConvert
                                | crate::semantic::intrinsics::Intrinsic::IntegerCheckedConvert
                                | crate::semantic::intrinsics::Intrinsic::ScalarParse
                                | crate::semantic::intrinsics::Intrinsic::StringParseF64
                                | crate::semantic::intrinsics::Intrinsic::StringIsEmpty
                                | crate::semantic::intrinsics::Intrinsic::FrozenArrayIsEmpty
                                | crate::semantic::intrinsics::Intrinsic::MapGetOr
                                | crate::semantic::intrinsics::Intrinsic::MapIsEmpty
                        )
                    )
                    || matches!(
                        target.adt_method(),
                        Some(
                            crate::semantic::intrinsics::AdtMethod::IsSome
                                | crate::semantic::intrinsics::AdtMethod::IsNone
                                | crate::semantic::intrinsics::AdtMethod::Unwrap
                        )
                    )
                    || target.builtin() == Some(crate::semantic::intrinsics::FreeBuiltin::Panic)
                {
                    continue;
                }
                let target_local = self.effect_index.local_target(*target);
                let site = sites.call_spans.get(target).copied();
                if nodes.contains_key(&target_local) {
                    reverse
                        .entry(target_local)
                        .or_default()
                        .push((caller, site));
                } else {
                    let summary = *external_summaries.entry(*target).or_insert_with(|| {
                        if let Some(summary) = self
                            .generics
                            .contract_inputs
                            .as_ref()
                            .and_then(|m| m.summaries.get(target))
                        {
                            return summary.purity;
                        }
                        self.effect_queries
                            .as_ref()
                            .and_then(|(q, unit)| {
                                let (provider, id) =
                                    q.external_target(*unit, target, &self.effect_index.imports)?;
                                q.purity(provider, id)
                            })
                            .unwrap_or(PuritySummary::UNKNOWN)
                    });
                    nodes
                        .get_mut(&caller)
                        .expect("each indexed caller span has a corresponding purity node")
                        .seed(summary, site.unwrap_or(span));
                }
            }
        }
        propagate(&mut nodes, &reverse, &order);
        if let Some(summaries) = self.generics.captured_summaries(templates) {
            for (id, summary) in summaries {
                if let Some(node) = nodes.get(id) {
                    summary.purity = node.summary;
                }
            }
        }
        if !templates && let Some((queries, unit)) = &self.effect_queries {
            queries.purity_facts.borrow_mut().insert(
                *unit,
                nodes.iter().map(|(&id, n)| (id, n.summary)).collect(),
            );
        }
        for (id, contract) in declarations
            .iter()
            .filter(|(_, c)| c.kind == EffectContractKind::Pure)
        {
            let Some(node) = nodes.get(id) else {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E2610,
                        format!("@pure cannot be proven for `{id}`: UNKNOWN body"),
                    )
                    .with_undetermined(true)
                    .with_purity_obligation()
                    .with_contract_owner(*id)
                    .with_label(Label::primary(contract.span, "purity declared here")),
                );
                continue;
            };
            let Some(i) = PuritySummary::BITS
                .iter()
                .position(|b| node.summary.contains(*b))
            else {
                continue;
            };
            if templates && let Some(records) = &mut self.generics.template_facts {
                records.witnesses.push((
                    *id,
                    super::generics::Witness::Purity(PuritySummary::BITS[i]),
                ));
            }
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E2610,
                format!(
                    "@pure violated by `{id}`: {}",
                    PuritySummary::BITS[i].name()
                ),
            )
            .with_undetermined(PuritySummary::BITS[i] == PuritySummary::UNKNOWN)
            .with_purity_obligation()
            .with_contract_owner(*id)
            .with_label(Label::primary(contract.span, "purity declared here"));
            let mut current = *id;
            let mut path = vec![id.to_string()];
            while let Some((next, span)) = nodes[&current].next[i] {
                if let Some(span) = span {
                    diagnostic =
                        diagnostic.with_label(Label::secondary(span, format!("calls `{next}`")));
                }
                path.push(next.to_string());
                current = next;
            }
            if let Some(span) = nodes[&current].roots[i] {
                diagnostic =
                    diagnostic.with_label(Label::secondary(span, "operation prevents purity"));
            }
            diagnostic = diagnostic.with_note(format!("purity cause: {}", path.join(" -> ")));
            self.push(diagnostic);
        }
    }
}
