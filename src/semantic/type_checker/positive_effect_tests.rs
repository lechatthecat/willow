use super::{ErrorCode, check_source};

#[test]
fn positive_effect_direct_and_transitive_controls() {
    for (name, source, rejected) in [
        ("empty", "fn f()->void uses {} {}", false),
        (
            "arithmetic",
            "fn f(x:i64)->i64 uses {} { return x+1; }",
            false,
        ),
        (
            "allocation",
            "fn f()->String uses {} { return \"hello\"; }",
            false,
        ),
        (
            "console allowed",
            "fn f()->void uses {console} { println(1); }",
            false,
        ),
        (
            "console rejected",
            "fn f()->void uses {} { println(1); }",
            true,
        ),
        (
            "transitive console",
            "fn g(){println(1);} fn f()->void uses {} {g();}",
            true,
        ),
        (
            "declared console",
            "fn g()->void uses {console} {} fn f()->void uses {} {g();}",
            true,
        ),
        (
            "declared marker",
            "effect db; fn g()->void uses {db} {} fn f()->void uses {} {g();}",
            true,
        ),
        (
            "allowed marker",
            "effect db; fn g()->void uses {db} {} fn f()->void uses {db} {g();}",
            false,
        ),
        (
            "negative marker",
            "effect db; fn g()->void uses {db} {} @effects(no_db) fn f(){g();}",
            true,
        ),
        (
            "transitive marker",
            "effect db; fn g()->void uses {db} {} fn h(){g();} @effects(no_db) fn f(){h();}",
            true,
        ),
        (
            "unrelated marker",
            "effect db; effect mail; fn g()->void uses {mail} {} @effects(no_db) fn f(){g();}",
            false,
        ),
        (
            "pure marker",
            "effect db; fn g()->void uses {db} {} @pure fn f(){g();}",
            true,
        ),
        (
            "contextual names",
            "fn effect()->i64{return 1;} fn uses()->i64{return effect();} fn f(){let effect=uses();}",
            false,
        ),
    ] {
        let diagnostics = check_source(&format!("{source} fn main() {{}}"));
        assert_eq!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E2610),
            rejected,
            "{name}: {diagnostics:?}"
        );
        if !rejected {
            assert!(diagnostics.is_empty(), "{name}: {diagnostics:?}");
        }
    }
}

#[test]
fn positive_effect_value_transfer_controls() {
    for (name, value, rejected) in [
        ("quiet named", "quiet", false),
        ("loud named", "loud", true),
        ("quiet lambda", "|| {}", false),
        ("loud lambda", "|| { println(1); }", true),
    ] {
        let diagnostics = check_source(&format!(
            "fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn main(){{take({value});}}"
        ));
        assert_eq!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E2610),
            rejected,
            "{name}: {diagnostics:?}"
        );
        if !rejected {
            assert!(diagnostics.is_empty(), "{name}: {diagnostics:?}");
        }
    }
}

#[test]
fn positive_effect_field_and_callback_controls() {
    for (name, source, rejected) in [
        (
            "bounded field",
            "class Hook {pub f:fn(i64)->i64 uses {}; @effects(no_io) pub fn fire(self,x:i64)->i64{return (self.f)(x);}} fn main(){let h=new Hook(|v:i64|v+1); println(h.fire(1));}",
            false,
        ),
        (
            "bad field transfer",
            "class Hook {pub f:fn(i64)->i64 uses {}; @effects(no_io) pub fn fire(self,x:i64)->i64{return (self.f)(x);}} fn main(){let h=new Hook(|v:i64|{println(v);return v;});}",
            true,
        ),
        (
            "declared callback",
            "fn apply(f:fn()->void)->void uses {|f}{f();} fn quiet(){} fn g()->void uses {}{apply(quiet);} fn main(){}",
            false,
        ),
        (
            "undeclared callback",
            "fn apply(f:fn()->void)->void uses {}{f();} fn main(){}",
            true,
        ),
        (
            "callback effect",
            "fn apply(f:fn()->void)->void uses {|f}{f();} fn loud()->void uses {console}{} fn g()->void uses {}{apply(loud);} fn main(){}",
            true,
        ),
        (
            "unused declared callback",
            "fn apply(f:fn()->void)->void uses {|f}{} fn loud()->void uses {console}{} fn g()->void uses {}{apply(loud);} fn main(){}",
            true,
        ),
    ] {
        let diagnostics = check_source(source);
        assert_eq!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E2610),
            rejected,
            "{name}: {diagnostics:?}"
        );
        if !rejected {
            assert!(diagnostics.is_empty(), "{name}: {diagnostics:?}");
        }
    }
}

#[test]
fn positive_effect_hook_transfers_are_local() {
    let definitions = "effect db; fn query()->void uses {db}{} fn quiet(x:i64)->i64{return x+1;} fn store(x:i64)->i64{query();return x;} fn log(x:i64)->i64{println(x);return x;} class Hook{pub f:fn(i64)->i64 uses {console}; pub fn fire(self,x:i64)->i64 uses {console}{return (self.f)(x);}}";
    let allowed = format!(
        "{definitions} fn main(){{let a=new Hook(quiet);let b=new Hook(log);println(a.fire(1));println(b.fire(2));}}"
    );
    assert!(check_source(&allowed).is_empty());
    let rejected = allowed.replace("new Hook(log)", "new Hook(store)");
    let diagnostics = check_source(&rejected);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, ErrorCode::E2610);
    let argument = rejected.rfind("store").unwrap();
    assert_eq!(diagnostics[0].labels[0].span.start, argument);
    assert_eq!(diagnostics[0].labels[0].span.end, argument + "store".len());
    assert!(
        diagnostics[0]
            .helps
            .iter()
            .any(|help| help.contains("store -> query"))
    );
}

#[test]
fn positive_effect_nested_and_inherited_controls() {
    for (name, source, rejected) in [
        (
            "first class safe domain",
            "fn apply(f:fn()->void)->void uses {|f}{f();} fn take(f:fn(fn()->void uses {})->void uses {}){} fn main(){take(apply);}",
            false,
        ),
        (
            "first class unsafe domain",
            "fn apply(f:fn()->void)->void uses {|f}{f();} fn take(f:fn(fn()->void)->void uses {}){} fn main(){take(apply);}",
            true,
        ),
        (
            "independent callback operation",
            "fn apply(f:fn()->void)->void uses {|f}{println(1);f();} fn main(){}",
            true,
        ),
        (
            "bounded callback",
            "fn apply(f:fn()->void uses {})->void uses {}{f();} fn main(){}",
            false,
        ),
        (
            "inherited body violation",
            "interface I {fn fire(self)->void uses {};} class C implements I {pub fn fire(self){println(1);}} fn main(){}",
            true,
        ),
        (
            "inherited quiet body",
            "interface I {fn fire(self)->void uses {};} class C implements I {pub fn fire(self){}} fn main(){}",
            false,
        ),
        (
            "inherited public upper bound",
            "interface I {fn fire(self)->void uses {console};} class C implements I {pub fn fire(self){}} fn f()->void uses {}{new C().fire();} fn main(){}",
            true,
        ),
        (
            "inherited public bound allowed",
            "interface I {fn fire(self)->void uses {console};} class C implements I {pub fn fire(self){}} fn f()->void uses {console}{new C().fire();} fn main(){}",
            false,
        ),
        (
            "inherited method value bound",
            "interface I {fn fire(self)->void uses {console};} class C implements I {pub fn fire(self){}} fn take(f:fn()->void uses {}){} fn main(){let c=new C();take(c.fire);}",
            true,
        ),
        (
            "renamed callback parameter",
            "interface I {fn fire(self,f:fn()->void)->void uses {|f};} class C implements I {pub fn fire(self,g:fn()->void)->void uses {|g}{g();}} fn main(){}",
            false,
        ),
        (
            "inherited bound with independent prohibition",
            "interface I {fn fire(self)->void uses {};} class C implements I {@effects(no_panic) pub fn fire(self){}} fn main(){}",
            false,
        ),
        (
            "override widening",
            "open class B {pub open fn fire(self)->void uses {}{}} class C extends B {pub override fn fire(self)->void uses {console}{}} fn main(){}",
            true,
        ),
        (
            "override narrowing",
            "open class B {pub open fn fire(self)->void uses {console}{}} class C extends B {pub override fn fire(self)->void uses {}{}} fn main(){}",
            false,
        ),
        (
            "negative override",
            "effect db; open class B {@effects(no_db) pub open fn fire(self){}} class C extends B {@effects(no_io) pub override fn fire(self){}} fn main(){}",
            true,
        ),
        (
            "return inner bound",
            "fn quiet()->void uses {}{} fn make()->fn()->void uses {}{println(1);return quiet;} fn main(){}",
            false,
        ),
        (
            "return outer bound",
            "fn quiet()->void uses {}{} fn make()->(fn()->void uses {}) uses {}{println(1);return quiet;} fn main(){}",
            true,
        ),
        (
            "generic bound preserved",
            "fn take<T>(v:T,f:fn()->void uses {}){} fn loud()->void uses {console}{} fn main(){take(1,loud);}",
            true,
        ),
        (
            "generic bound accepts",
            "fn take<T>(v:T,f:fn()->void uses {}){} fn quiet()->void uses {}{} fn main(){take(1,quiet);}",
            false,
        ),
        (
            "mutable array invariant",
            "fn take(a:[fn()->void uses {console};1]){} fn quiet()->void uses {}{} fn main(){let a:[fn()->void uses {};1]=[quiet];take(a);}",
            true,
        ),
    ] {
        let diagnostics = check_source(source);
        assert_eq!(!diagnostics.is_empty(), rejected, "{name}: {diagnostics:?}");
    }
}

#[test]
fn positive_effect_combinations_and_unknown_controls() {
    for (name, source, rejected) in [
        (
            "spawn marker rejected",
            "effect db; fn marked()->void uses {db}{} fn f()->void uses {}{let t=spawn marked();t.join();} fn main(){}",
            true,
        ),
        (
            "spawn marker allowed",
            "effect db; fn marked()->void uses {db}{} fn f()->void uses {db}{let t=spawn marked();t.join();} fn main(){}",
            false,
        ),
        (
            "unknown positive",
            "fn f(g:fn()->void)->void uses {}{g();} fn main(){}",
            true,
        ),
        (
            "unknown negative",
            "effect db; @effects(no_db) fn f(g:fn()->void){g();} fn main(){}",
            true,
        ),
        (
            "callback pair allowed",
            "effect db; fn quiet()->void uses {}{} fn marked()->void uses {db}{} fn apply(a:fn()->void,b:fn()->void)->void uses {|a,b}{a();b();} fn f()->void uses {db}{apply(quiet,marked);} fn main(){}",
            false,
        ),
        (
            "callback pair rejected",
            "effect db; fn quiet()->void uses {}{} fn marked()->void uses {db}{} fn apply(a:fn()->void,b:fn()->void)->void uses {|a,b}{a();b();} fn f()->void uses {}{apply(marked,quiet);} fn main(){}",
            true,
        ),
        (
            "returned capture allowed",
            "fn wrap(f:fn()->void)->fn()->void{return ||f();} fn quiet()->void uses {}{} fn run()->void uses {}{let f=wrap(quiet);f();} fn main(){}",
            false,
        ),
        (
            "returned capture rejected",
            "effect db; fn wrap(f:fn()->void)->fn()->void{return ||f();} fn marked()->void uses {db}{} fn run()->void uses {}{let f=wrap(marked);f();} fn main(){}",
            true,
        ),
        (
            "recursive marker",
            "effect db; fn a()->void uses {db}{b();} @effects(no_db) fn b(){a();} fn main(){}",
            true,
        ),
        (
            "option payload allowed",
            "enum Option<T>{Some(T),None} fn quiet()->i64 uses {}{return 1;} fn f()->void uses {}{let value:Option<fn()->i64 uses {}>=Some(quiet);match value{Some(g)=>{g();},None=>{}}} fn main(){}",
            false,
        ),
        (
            "option payload rejected",
            "enum Option<T>{Some(T),None} effect db; fn marked()->i64 uses {db}{return 1;} fn f(){let value:Option<fn()->i64 uses {}>=Some(marked);} fn main(){}",
            true,
        ),
    ] {
        let diagnostics = check_source(source);
        assert_eq!(!diagnostics.is_empty(), rejected, "{name}: {diagnostics:?}");
    }
    for order in [false, true] {
        let arms = if order {
            "if b {console} else {marked}"
        } else {
            "if b {marked} else {console}"
        };
        for (allowed, bound) in [(true, "console,db"), (false, "console")] {
            let source = format!(
                "effect db; fn console()->void uses {{console}}{{}} fn marked()->void uses {{db}}{{}} fn run(b:bool)->void uses {{{bound}}}{{let before=1;let f={arms};f();let after=before+1;}} fn main(){{}}"
            );
            let diagnostics = check_source(&source);
            assert_eq!(
                diagnostics.is_empty(),
                allowed,
                "order={order} bound={bound}: {diagnostics:?}"
            );
        }
    }
    for reserved in ["console", "panic", "alloc", "block", "suspend", "wait"] {
        let diagnostics = check_source(&format!("effect {reserved}; fn main(){{}}"));
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0351),
            "{reserved}: {diagnostics:?}"
        );
    }
    for (source, suggestion) in [
        ("fn f()->void uses {consol}{} fn main(){}", "console"),
        (
            "effect database; @effects(no_databse) fn f(){} fn main(){}",
            "database",
        ),
        ("fn f()->void uses {panic}{} fn main(){}", "no_panic"),
    ] {
        let diagnostics = check_source(source);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0102),
            "{diagnostics:?}"
        );
        assert!(
            format!("{diagnostics:?}").contains(suggestion),
            "missing correction {suggestion}: {diagnostics:?}"
        );
    }
}

#[test]
fn positive_effect_inferred_joins_and_reassignments() {
    let check_source = |source: &str| {
        let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = super::TypeChecker::new();
        crate::register_prelude(&mut checker).expect("prelude");
        checker.check_program(&program);
        checker.errors
    };
    for expression in [
        "if flag {LEFT} else {RIGHT}",
        "match flag {true=>LEFT,false=>RIGHT}",
        "if flag {LEFT} else {match flag {true=>LEFT,false=>RIGHT}}",
    ] {
        for (quiet, loud) in [
            ("quiet", "loud"),
            ("|| {}", "|| {println(1);}"),
            ("declared_quiet", "loud"),
            ("quiet", "declared_loud"),
        ] {
            for (left, right, valid) in [
                (quiet, quiet, true),
                (quiet, loud, false),
                (loud, quiet, false),
            ] {
                let expr = expression.replace("LEFT", left).replace("RIGHT", right);
                let source = format!(
                    "fn quiet(){{}} fn loud(){{println(1);}} fn declared_quiet()->void uses {{}}{{}} fn declared_loud()->void uses {{console}}{{}} fn take(f:fn()->void uses {{}})->void uses {{}}{{f();}} fn test(flag:bool)->void uses {{}}{{let before=1;let f={expr};let after=before+1;take(f);}} fn main(){{}}"
                );
                let diagnostics = check_source(&source);
                assert_eq!(diagnostics.is_empty(), valid, "{source}: {diagnostics:?}");
            }
        }
    }
    for expression in [
        "if flag {LEFT} else {RIGHT}",
        "match flag {true=>LEFT,false=>RIGHT}",
    ] {
        for (wrapper, extract) in [
            ("Option::Some(VALUE)", "chosen.unwrap()"),
            ("|| VALUE", "chosen()"),
        ] {
            for (left, right, valid) in [
                ("quiet", "quiet", true),
                ("quiet", "loud", false),
                ("loud", "quiet", false),
            ] {
                let expr = expression
                    .replace("LEFT", &wrapper.replace("VALUE", left))
                    .replace("RIGHT", &wrapper.replace("VALUE", right));
                let source = format!(
                    "effect db; fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn test(flag:bool){{let chosen={expr};take({extract});}} fn main(){{}}"
                );
                let diagnostics = check_source(&source);
                assert_eq!(diagnostics.is_empty(), valid, "{source}: {diagnostics:?}");
            }
        }
    }
    for (replacement, valid) in [("quiet", true), ("loud", false)] {
        for constructor in ["Option::Some", "Some"] {
            let source = format!(
                "effect db; fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn main(){{let mut f=Option::Some(quiet);f={constructor}({replacement});take(f.unwrap());}}"
            );
            let diagnostics = check_source(&source);
            assert_eq!(diagnostics.is_empty(), valid, "{source}: {diagnostics:?}");
        }
    }
    for marker in ["", "effect db;"] {
        let source = format!(
            "{marker} fn a(){{println(1);}} fn b(){{println(2);}} fn main(){{let mut f=a;f=b;f();}}"
        );
        assert!(check_source(&source).is_empty(), "{source}");
    }
    for initial in ["quiet", "loud"] {
        let source = format!(
            "effect db; fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn main(){{let mut f={initial};f=loud;take(f);}}"
        );
        assert!(!check_source(&source).is_empty(), "{source}");
    }
    let source = "effect db; fn a(){} fn b(){} fn take(f:fn()->void uses {}){} fn main(){let mut f=a;f=b;take(f);}";
    assert!(check_source(source).is_empty());
    // A later quiet assignment must not hide an earlier value that survives
    // when the conditional assignment does not execute.
    let source = "effect db; fn quiet(){} fn loud(){println(1);} fn take(f:fn()->void uses {}){} fn test(flag:bool){let mut f=loud;if flag {f=quiet;}take(f);} fn main(){}";
    assert!(!check_source(source).is_empty());
}

#[test]
fn positive_effect_generic_inferred_origins() {
    for marker in ["", "effect db;"] {
        let source = format!(
            "{marker} fn quiet(){{}}fn loud(){{println(1);}}fn set<T>(f:&mut T,g:T){{f=g;}}fn main(){{let mut f=quiet;set(&mut f,loud);}}"
        );
        let errors = check_source(&source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }

    for marker in ["", "effect db;"] {
        for arguments in ["quiet,b", "b,quiet"] {
            let source = format!(
                "{marker} fn quiet(){{}}fn choose<T>(a:T,b:T)->T{{return a;}}fn main(){{let b:fn()->void=quiet;let f=choose({arguments});}}"
            );
            let errors = check_source(&source);
            assert!(errors.is_empty(), "{source}: {errors:?}");
            let source = format!(
                "{marker} fn quiet(){{}}fn loud(){{println(1);}}fn choose<T>(a:T,b:T)->T{{return a;}}fn take(f:fn()->void uses {{}}){{}}fn main(){{let b:fn()->void=loud;take(choose({arguments}));}}"
            );
            let errors = check_source(&source);
            assert!(
                !errors.is_empty() && errors.iter().all(|error| error.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
        }
    }

    for marker in ["", "effect db;"] {
        for (a, b) in [("a", "b"), ("b", "a")] {
            for wrapper in ["VALUE", "Option::Some(VALUE)", "|| VALUE"] {
                let a = wrapper.replace("VALUE", a);
                let b = wrapper.replace("VALUE", b);
                let source = format!(
                    "{marker} enum Option<T>{{Some(T),None}} fn a(){{}} fn b(){{}} fn choose<T>(a:T,b:T)->T{{return a;}} fn main(){{let f=choose({a},{b});}}"
                );
                let errors = check_source(&source);
                assert!(errors.is_empty(), "{source}: {errors:?}");
            }
        }
    }
    for (a, b) in [("quiet", "loud"), ("loud", "quiet")] {
        for (wrapper, extract) in [
            ("VALUE", "f"),
            ("Option::Some(VALUE)", "match f {Some(g)=>g,None=>quiet}"),
            ("|| VALUE", "f()"),
        ] {
            let a = wrapper.replace("VALUE", a);
            let b = wrapper.replace("VALUE", b);
            let source = format!(
                "enum Option<T>{{Some(T),None}} effect db; fn quiet(){{}} fn loud(){{println(1);}} fn choose<T>(a:T,b:T)->T{{return a;}} fn take(f:fn()->void uses {{}}){{}} fn main(){{let f=choose({a},{b});take({extract});}}"
            );
            let errors = check_source(&source);
            assert!(
                errors.iter().any(|error| error.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
            assert!(
                errors.iter().all(|error| error.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn positive_effect_loop_value_versions() {
    for loop_kind in ["for i in 0..2", "while flag"] {
        for (name, initial, body, after, rejected) in [
            ("backedge", "quiet", "take(f); f=loud;", "", true),
            ("reverse", "loud", "take(f); f=quiet;", "", true),
            ("quiet", "quiet", "take(f); f=quiet;", "", false),
            ("overwrite", "loud", "f=quiet; take(f); f=loud;", "", false),
            (
                "dead intermediate",
                "quiet",
                "take(f); f=loud; f=quiet;",
                "",
                false,
            ),
            (
                "sequential",
                "quiet",
                "f=loud; f=quiet; take(f);",
                "",
                false,
            ),
            (
                "inner alias",
                "quiet",
                "let g=f; f=quiet; take(g); f=loud;",
                "",
                true,
            ),
            (
                "fresh local",
                "quiet",
                "let mut g=quiet; take(g); g=loud;",
                "",
                false,
            ),
            (
                "both branches",
                "loud",
                "if flag { f=quiet; } else { f=quiet; } take(f);",
                "",
                false,
            ),
            (
                "one branch",
                "loud",
                "if flag { f=quiet; } take(f);",
                "",
                true,
            ),
            (
                "continue kill",
                "quiet",
                "take(f); continue; f=loud;",
                "",
                false,
            ),
            (
                "continue carried",
                "quiet",
                "take(f); f=loud; continue; f=quiet;",
                "",
                true,
            ),
            (
                "break not backedge",
                "quiet",
                "take(f); f=loud; break;",
                "",
                false,
            ),
            ("break exit", "quiet", "f=loud; break;", "take(f);", true),
            (
                "return not backedge",
                "quiet",
                "take(f); f=loud; return;",
                "",
                false,
            ),
            (
                "unconditional block",
                "loud",
                "{ f=quiet; } take(f);",
                "",
                false,
            ),
            (
                "nested loop",
                "quiet",
                "for j in 0..2 { take(f); f=loud; }",
                "",
                true,
            ),
            (
                "quiet nested",
                "quiet",
                "for j in 0..2 { f=quiet; take(f); }",
                "",
                false,
            ),
        ] {
            let source = format!(
                "fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}})->void uses {{}}{{f();}} fn run(flag:bool){{let mut f={initial}; {loop_kind} {{{body}}} {after}}} fn main(){{}}"
            );
            let errors = check_source(&source);
            assert_eq!(
                errors.iter().any(|e| e.code == ErrorCode::E2610),
                rejected,
                "{loop_kind} {name}: {errors:?}"
            );
            assert!(
                errors.iter().all(|e| e.code == ErrorCode::E2610),
                "{loop_kind} {name}: {errors:?}"
            );
        }
    }
}

#[test]
fn positive_effect_cleanup_value_versions() {
    for (name, body, rejected) in [
        ("registration", "defer { f=loud; } take(f);", false),
        (
            "scope overwrite",
            "f=loud; { defer {f=quiet;} } take(f);",
            false,
        ),
        ("late read", "{defer {take(f);} f=loud;}", true),
        ("late quiet", "f=loud; {defer {take(f);} f=quiet;}", false),
        ("lifo", "{defer {f=quiet;} defer {f=loud;}} take(f);", false),
        (
            "lifo reversed",
            "{defer {f=loud;} defer {f=quiet;}} take(f);",
            true,
        ),
        (
            "late alias",
            "let mut g=quiet; {defer {f=g;} g=loud;} take(f);",
            true,
        ),
        (
            "intermediate unwind",
            "{defer {take(f);} defer {f=loud; may_panic(); f=quiet;}}",
            true,
        ),
        (
            "quiet unwind",
            "f=loud; f=quiet; defer {take(f);} may_panic();",
            false,
        ),
        (
            "early unwind",
            "f=loud; defer {take(f);} may_panic(); f=quiet;",
            true,
        ),
        (
            "continue cleanup",
            "for i in 0..2 {take(f); defer {f=loud;} continue;}",
            true,
        ),
        (
            "break cleanup",
            "for i in 0..2 {defer {f=loud;} break;} take(f);",
            true,
        ),
        (
            "branch return",
            "{defer {f=quiet;} if flag {f=loud; return;} } take(f);",
            false,
        ),
    ] {
        let source = format!(
            "fn quiet(){{}} fn loud(){{println(1);}} fn may_panic(){{}} fn take(f:fn()->void uses {{}}){{}} fn run(flag:bool){{let mut f=quiet; {body}}} fn main(){{}}"
        );
        let errors = check_source(&source);
        assert_eq!(
            errors.iter().any(|e| e.code == ErrorCode::E2610),
            rejected,
            "{name}: {errors:?}"
        );
        assert!(
            errors.iter().all(|e| e.code == ErrorCode::E2610),
            "{name}: {errors:?}"
        );
    }
}

#[test]
fn positive_effect_wrapped_loop_and_branch_versions() {
    for wrapper in ["VALUE", "Option::Some(VALUE)", "|| VALUE"] {
        let extraction = match wrapper {
            "VALUE" => "take(f);",
            "|| VALUE" => "take(f());",
            _ => "match f {Some(g)=>{take(g);},None=>{}}",
        };
        for loop_kind in ["for i in 0..2", "while flag"] {
            for (before, after, overwritten, rejected) in [
                ("quiet", "loud", false, true),
                ("loud", "quiet", false, true),
                ("quiet", "quiet", false, false),
                ("loud", "quiet", true, false),
            ] {
                let before = wrapper.replace("VALUE", before);
                let after = wrapper.replace("VALUE", after);
                let assignment = format!("f={after};");
                let body = if overwritten {
                    format!("{assignment}{extraction}")
                } else {
                    format!("{extraction}{assignment}")
                };
                let source = format!(
                    "enum Option<T>{{Some(T),None}} fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn run(flag:bool){{let mut f={before};{loop_kind}{{{body}}}}} fn main(){{}}"
                );
                let errors = check_source(&source);
                assert_eq!(
                    errors.iter().any(|e| e.code == ErrorCode::E2610),
                    rejected,
                    "{source}: {errors:?}"
                );
                assert!(
                    errors.iter().all(|e| e.code == ErrorCode::E2610),
                    "{source}: {errors:?}"
                );
            }
        }
    }
    for body in [
        "let g=f; for i in 0..2 {f=loud;take(g);}",
        "for i in 0..2 {if flag {f=loud;return;} else {f=quiet;} take(f);}",
        "for i in 0..2 {let g=|| {return;}; g(); f=quiet;take(f);}",
    ] {
        let source = format!(
            "fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn run(flag:bool){{let mut f=quiet;{body}}} fn main(){{}}"
        );
        let errors = check_source(&source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn positive_effect_flow_scaling() {
    use super::interaction_flow::WORK;
    for shape in [
        "depth",
        "bindings",
        "aliases",
        "assignments",
        "cleanup_depth",
        "cleanup_exits",
        "keys",
    ] {
        for size in [1, 4, 16] {
            let bindings = if shape == "bindings" { size } else { 1 };
            let depth = if shape == "depth" { size } else { 1 };
            let mut body = (0..bindings)
                .map(|n| format!("let mut value{n}=quiet;"))
                .collect::<String>();
            if shape == "aliases" {
                let mut previous = "value0".to_owned();
                for n in 0..size {
                    body += &format!("let alias{n}={previous};");
                    previous = format!("alias{n}");
                }
                body += &format!("take({previous});");
            }
            body += &"for _ in 0..2 {".repeat(depth);
            if shape == "cleanup_depth" {
                body += &"{defer {value0=quiet;}".repeat(size);
            }
            if shape == "cleanup_exits" {
                body += "defer {value0=quiet;}";
                body += &"if flag {return;}".repeat(size);
            }
            for n in 0..bindings {
                body += &format!("take(value{n});value{n}=quiet;");
            }
            if shape == "assignments" {
                body += &"value0=quiet;".repeat(size);
            }
            if shape == "cleanup_depth" {
                body += &"}".repeat(size);
            }
            body += &"}".repeat(depth);
            let markers = if shape == "keys" {
                (0..size)
                    .map(|n| format!("effect marker{n};"))
                    .collect::<String>()
            } else {
                String::new()
            };
            let names = (0..size)
                .map(|n| format!("marker{n}"))
                .collect::<Vec<_>>()
                .join(",");
            let (quiet, allowed) = if shape == "keys" {
                (
                    format!("fn seed()->void uses {{{names}}}{{}} fn quiet(){{seed();}}"),
                    names,
                )
            } else {
                ("fn quiet(){}".to_owned(), String::new())
            };
            let source = format!(
                "{markers} {quiet} fn take(f:fn()->void uses {{{allowed}}}){{}} fn run(flag:bool){{{body}}} fn main(){{}}"
            );
            WORK.with(|n| n.set([0; 5]));
            crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|n| n.set(0));
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let mut checker = super::TypeChecker::new();
            checker.check_program(&program);
            assert!(
                checker.errors.is_empty(),
                "{shape} {size}: {:?}",
                checker.errors
            );
            let readers = checker.flow_terminal_reads();
            let memberships: usize = readers.values().map(|set| set.len()).sum();
            let nodes: Vec<_> = checker.interaction_flow_nodes.iter().collect();
            let bytes = serde_json::to_vec(&nodes).unwrap().len();
            let visits = crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|n| n.get());
            eprintln!(
                "interaction retained {shape} size={size} nodes={} memberships={memberships} bytes={bytes} key_edge_visits={visits}",
                nodes.len()
            );
            assert!(memberships <= 64 * size + 64);
            assert!(bytes <= 16384 * size + 16384);
            assert!(visits <= 512 * size + 512);
            let work = WORK.with(|n| n.get());
            eprintln!("interaction flow {shape} size={size}: {work:?}");
            assert!(work[0] <= 128 * size + 128, "{shape} {work:?}");
            assert!(work[1] <= 32 * size + 32, "{shape} {work:?}");
            assert!(work[2] <= 64 * size + 64, "{shape} {work:?}");
            assert!(work[3] <= 128 * size + 128, "{shape} {work:?}");
        }
    }
    WORK.with(|n| n.set([0; 5]));
    assert!(
        check_source("fn quiet(){} fn main(){let mut f=quiet;for _ in 0..2{f=quiet;}} ").is_empty()
    );
    assert_eq!(WORK.with(|n| n.get()), [0; 5]);
}

#[test]
fn positive_effect_alternative_and_cleanup_boundaries() {
    let mut failures = Vec::new();
    for (name, body, rejected) in [
        (
            "and return",
            "let b=flag && match true {true=>{f=loud;return;},false=>false};take(f);",
            false,
        ),
        (
            "or return",
            "let b=flag || match true {true=>{f=loud;return;},false=>false};take(f);",
            false,
        ),
        (
            "select",
            "select {sleep(1)=>{f=loud;} default=>{f=quiet;}} take(f);",
            true,
        ),
        (
            "select reversed",
            "select {sleep(1)=>{f=quiet;} default=>{f=loud;}} take(f);",
            true,
        ),
        (
            "select overwrite",
            "f=loud;select {sleep(1)=>{f=quiet;} default=>{f=quiet;}} take(f);",
            false,
        ),
        (
            "late match",
            "{defer match flag {true=>{take(f);},false=>{take(f);}};f=loud;}",
            true,
        ),
        (
            "late select",
            "{defer select {sleep(1)=>{take(f);} default=>{take(f);}};f=loud;}",
            true,
        ),
        (
            "late select overwrite",
            "f=loud;{defer select {sleep(1)=>{f=quiet;} default=>{f=quiet;}};}take(f);",
            false,
        ),
        ("frozen argument", "defer take(f);f=loud;", false),
        (
            "frozen loud argument",
            "f=loud;defer take(f);f=quiet;",
            true,
        ),
        (
            "frozen cleanup unwind",
            "{defer {take(f);} defer may_panic();f=loud;}",
            true,
        ),
        (
            "recovered loud",
            "{defer {let info=recover();} f=loud;may_panic();f=quiet;}take(f);",
            true,
        ),
        (
            "recovered overwrite",
            "{defer {let info=recover();f=quiet;} f=loud;may_panic();}take(f);",
            false,
        ),
        (
            "recovered frozen",
            "{defer {let info=recover();} defer panic(\"stop\");f=loud;}take(f);",
            true,
        ),
        (
            "index store unwind",
            "let a=[0];{defer {take(f);} f=loud;a[9]=1;f=quiet;}",
            true,
        ),
        (
            "field store unwind",
            "let a=new Box(0);{defer {take(f);} f=loud;a.x=1;f=quiet;}",
            true,
        ),
        (
            "shadow",
            "for i in 0..2 {let mut f=loud;f=quiet;take(f);}take(f);",
            false,
        ),
        ("captured write", "let g=|| {f=loud;};g();take(f);", true),
        (
            "captured late read",
            "let g=|| {take(f);};f=loud;g();",
            true,
        ),
        (
            "deferred captured read",
            "{defer {let g=|| {take(f);};g();}f=loud;}",
            true,
        ),
        (
            "nested cleanup lambda",
            "{defer {let g=|| f;take(g());} f=loud;}",
            true,
        ),
        (
            "nested cleanup quiet lambda",
            "f=loud;{defer {let g=|| f;take(g());} f=quiet;}",
            false,
        ),
    ] {
        let source = format!(
            "class Box{{pub x:i64;}} fn quiet(){{}} fn loud(){{println(1);}} fn may_panic(){{}} fn take(f:fn()->void uses {{}}){{}} fn run(flag:bool){{let mut f=quiet;{body}}} fn main(){{}}"
        );
        let errors = check_source(&source);
        if errors.iter().any(|e| e.code == ErrorCode::E2610) != rejected
            || errors.iter().any(|e| e.code != ErrorCode::E2610)
        {
            failures.push(format!("{name}: {errors:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn positive_effect_generic_loop_recursion() {
    for marker in ["", "effect db;"] {
        let source = format!(
            "{marker} fn quiet(){{}} fn recur<T>(x:T,n:i64){{let mut f=x;for i in 0..2{{if n>0{{recur(f,n-1);}}f=x;}}}} fn main(){{recur(quiet,0);}}"
        );
        let errors = check_source(&source);
        assert!(errors.is_empty(), "{marker}: {errors:?}");
    }
}

#[test]
fn positive_effect_return_cleanup_boundaries() {
    for (body, rejected) in [
        (
            "let mut f=quiet;defer {take(f);}f=loud;let x=maybe()?;f=quiet;return Ok();",
            true,
        ),
        (
            "let mut f=loud;f=quiet;defer {take(f);}let x=maybe()?;return Ok();",
            false,
        ),
        (
            "let mut f=quiet;{defer {f=loud;}{defer {let info=recover();}let x=maybe()?;}}take(f);return Ok();",
            true,
        ),
    ] {
        let source = format!(
            "enum Result<T,E>{{Ok(T),Err(E)}} fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn maybe()->Result<i64,String>{{return Ok(1);}} fn run()->Result<void,String>{{{body}}} fn main(){{}}"
        );
        let errors = check_source(&source);
        assert_eq!(
            errors.iter().any(|e| e.code == ErrorCode::E2610),
            rejected,
            "{body}: {errors:?}"
        );
        assert!(
            errors.iter().all(|e| e.code == ErrorCode::E2610),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn positive_effect_capture_lifecycles() {
    let mut failures = Vec::new();
    for (name, body, rejected) in [
        ("quiet write", "let g=||{f=quiet;};g();take(f);", false),
        (
            "unrelated call",
            "let g=||{f=loud;};unrelated();take(f);",
            false,
        ),
        (
            "overwrite after call",
            "let g=||{f=loud;};g();f=quiet;take(f);",
            false,
        ),
        (
            "immutable alias",
            "let a=f;let g=||{take(a);};f=loud;g();",
            false,
        ),
        (
            "nested writer",
            "let g=||{let h=||{f=loud;};h();};g();take(f);",
            true,
        ),
        (
            "loop writer",
            "let mut g=||{f=quiet;};for i in 0..2{g();take(f);g=||{f=loud;};}",
            true,
        ),
        (
            "break activation",
            "while true {f=loud;f=quiet;let g=||{take(f);};g();break;}",
            false,
        ),
        (
            "return activation",
            "while true {f=loud;f=quiet;let g=||{take(f);};g();return;}",
            false,
        ),
        (
            "carried activation",
            "for i in 0..2{f=loud;f=quiet;let g=||{take(f);};g();}",
            true,
        ),
        (
            "escaping deferred read",
            "let mut g:fn()->void=||{};{defer {g=||{take(f);};}}f=loud;g();",
            true,
        ),
        (
            "escaping deferred quiet",
            "f=loud;let mut g:fn()->void=||{};{defer {g=||{take(f);};}f=quiet;}g();",
            false,
        ),
        (
            "escaping deferred write",
            "let mut g:fn()->void=||{};{defer {g=||{f=loud;};}}g();take(f);",
            true,
        ),
        (
            "frozen writer delayed",
            "let g=||{f=loud;};{defer g();take(f);}",
            false,
        ),
        (
            "frozen writer cleanup",
            "let g=||{f=loud;};{defer g();}take(f);",
            true,
        ),
        (
            "frozen writer overwritten",
            "let g=||{f=loud;};{defer g();}f=quiet;take(f);",
            false,
        ),
        (
            "array writer exposure",
            "let a=[||{f=loud;}];(a[0])();take(f);",
            true,
        ),
        (
            "prior capture",
            "f=loud;let a=||f;f=quiet;let b=||{take(f);};b();",
            true,
        ),
    ] {
        let source = format!(
            "fn quiet(){{}} fn loud(){{println(1);}} fn unrelated(){{}} fn take(f:fn()->void uses {{}}){{}} fn run(){{let mut f=quiet;{body}}} fn main(){{}}"
        );
        let errors = check_source(&source);

        if errors.iter().any(|e| e.code == ErrorCode::E2610) != rejected
            || errors.iter().any(|e| e.code != ErrorCode::E2610)
        {
            failures.push(format!("{name}: {errors:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn positive_effect_mutable_generic_storage() {
    for (body, rejected) in [
        ("let b=new Box(quiet);b.f=loud;take(b.f);", true),
        ("let b=new Box(quiet);b.f=quiet;", false),
        ("let mut f=quiet;set(&mut f,loud);take(f);", true),
    ] {
        let source = format!(
            "class Box<T>{{pub f:T;}} fn quiet(){{}} fn loud(){{println(1);}} fn set<T>(f:&mut T,g:T){{f=g;}} fn take(f:fn()->void uses {{}}){{}} fn main(){{{body}}}"
        );
        let errors = check_source(&source);
        assert_eq!(
            errors
                .iter()
                .any(|e| matches!(e.code, ErrorCode::E2610 | ErrorCode::E0201)),
            rejected,
            "{body}: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .all(|e| matches!(e.code, ErrorCode::E2610 | ErrorCode::E0201)),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn positive_effect_parametric_return_controls() {
    for source in [
        "effect db; fn loud(){println(1);} fn other<T>(a:T)->T{return loud;} fn main(){}",
        "effect db; fn loud(){println(1);} fn other<T>(a:T)->T{return loud;} fn quiet(){} fn main(){let f=other(quiet);}",
    ] {
        let errors = check_source(source);
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::E0201),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn positive_effect_future_domains_and_storage() {
    let mut failures = Vec::new();
    for (body, rejected) in [
        ("let b=new Box(quiet);take(b.get());", true),
        (
            "let b=new Box<fn()->void uses {}>(quiet);take(b.get());",
            false,
        ),
        ("let b=new Box<fn()->void uses {}>(quiet);b.f=loud;", true),
        ("let a=[quiet];a[0]=loud;take(a[0]);", true),
        ("let a=[||{}];a[0]=||{println(1);};take(a[0]);", true),
        ("let a:Array<fn()->void uses {}>=[quiet];take(a[0]);", false),
        ("let a:Array<fn()->void uses {}>=[quiet];a[0]=loud;", true),
        (
            "let a=[Option::Some(quiet)];a[0]=Option::Some(loud);match a[0]{Some(f)=>take(f),None=>{}}",
            true,
        ),
        ("let a=wrap(quiet);a[0]=loud;", false),
        ("let a=wrap(quiet);a[0]=loud;take(a[0]);", true),
        ("let a=fixed(quiet);a[0]=loud;", false),
        ("let a=fixed(quiet);a[0]=loud;take(a[0]);", true),
        (
            "let m=Mutex::new(quiet);lock m as mut f {f=loud;}lock m as f {take(f);}",
            true,
        ),
        (
            "let m=Mutex<fn()->void uses {}>::new(quiet);lock m as f {take(f);}",
            false,
        ),
        ("let id=factory(quiet);let f=id(loud);take(f);", true),
        ("let id=factory(bounded);let f=id(bounded);take(f);", false),
        ("let id=factory(bounded);let f=id(loud);", true),
        ("let f=choose(quiet,quiet);take(f);", false),
        (
            "let f=choose(Option::Some(quiet),Option::Some(quiet));match f{Some(g)=>take(g),None=>{}}",
            false,
        ),
        ("let cb=context(quiet,|f|{take(f);});", true),
        ("let cb=context(bounded,|f|{take(f);});", false),
    ] {
        let source = format!(
            "enum Option<T>{{Some(T),None}} class Box<T>{{pub f:T;pub fn get(self)->T{{return self.f;}}}} fn quiet(){{}} fn bounded()->void uses {{}}{{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn choose<T>(a:T,b:T)->T{{return a;}} fn factory<T>(seed:T)->fn(T)->T{{return |cb:T|cb;}} fn context<T>(seed:T,cb:fn(T)->void)->fn(T)->void{{return cb;}} fn wrap<T>(x:T)->Array<T>{{return [x];}} fn fixed<T>(x:T)->[T;1]{{return [x];}} fn main(){{{body}}}"
        );
        let errors = check_source(&source);
        if errors.is_empty() == rejected
            || errors
                .iter()
                .any(|e| !matches!(e.code, ErrorCode::E0201 | ErrorCode::E2610))
        {
            failures.push(format!("{body}: {errors:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn positive_effect_capture_scaling() {
    for shape in ["cells", "calls", "fanout", "mixed"] {
        for n in [1, 4, 16] {
            let cells = if matches!(shape, "cells" | "mixed") {
                n
            } else {
                1
            };
            let calls = if shape == "calls" { n } else { 1 };
            let fanout = if shape == "fanout" { n } else { 1 };
            let mut body = (0..cells)
                .map(|i| format!("let mut f{i}=quiet;"))
                .collect::<String>();
            for i in 0..fanout {
                body += &format!("let w{i}=||{{");
                for j in 0..cells {
                    body += &format!("f{j}=quiet;");
                }
                body += "};";
            }
            for _ in 0..calls {
                for i in 0..fanout {
                    body += &format!("w{i}();");
                }
            }
            // Vary cells independently, then explicitly test overlapping calls.
            if shape == "mixed" {
                for i in 0..cells {
                    body += &format!("take(f{i});");
                }
            } else {
                body += "take(f0);";
            }
            let source =
                format!("fn quiet(){{}} fn take(f:fn()->void uses {{}}){{}} fn main(){{{body}}}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            super::interaction_flow::WORK.with(|c| c.set([0; 5]));
            let mut checker = super::TypeChecker::new();
            checker.check_program(&program);
            assert!(
                checker.errors.is_empty(),
                "{shape} {n}: {:?}",
                checker.errors
            );
            let nodes = checker.interaction_flow_nodes.len();
            let work = super::interaction_flow::WORK.with(|c| c.get());
            let bytes =
                serde_json::to_vec(&checker.interaction_flow_nodes.iter().collect::<Vec<_>>())
                    .unwrap()
                    .len();
            let size = if shape == "mixed" { n * n } else { n };
            assert!(nodes <= 16 * size + 16, "{shape} {n}: nodes={nodes}");
            assert!(work[3] <= 128 * n * n + 128, "{shape} {n}: {work:?}");
            assert!(bytes <= 16384 * size + 16384, "{shape} {n}: {bytes}");
            eprintln!("capture scaling {shape} n={n} nodes={nodes} bytes={bytes} work={work:?}");
        }
    }
}

#[test]
fn positive_effect_guard_failure_continuations() {
    let cases = [
        ("match 0 {_ if change()=>{},_=>{take(f);}}", true),
        (
            "match 0 {_ if let Some(1) = change_o()=>{},_=>{take(f);}}",
            true,
        ),
        (
            "if let Some(_) = Maybe::Some(0) && change() {} else {take(f);}",
            true,
        ),
        ("match 0 {_ if true && change()=>{},_=>{take(f);}}", true),
        ("match 0 {_ if change() && true=>{},_=>{take(f);}}", true),
        (
            "match 0 {_ if let Some(_) = Maybe::Some(0) && change()=>{},_=>{take(f);}}",
            true,
        ),
        ("match 0 {_ if change()=>{return;},_=>{take(f);}}", true),
        ("match 0 {_ if change()=>{return;},_=>{}}take(f);", true),
        ("match 0 {_ if change()=>{},_=>{}}take(f);", true),
        ("match 0 {1 if change()=>{},_=>{take(f);}}", true),
        (
            "match 0 {_ if change()=>{},_ if change()=>{},_=>{take(f);}}",
            true,
        ),
        ("match 0 {_ if change()=>{take(f);},_=>{}}", true),
        (
            "match 0 {_ if change()=>{return;},_=>{f=quiet;}}take(f);",
            false,
        ),
        ("match 0 {_ if false && change()=>{},_=>{take(f);}}", false),
        ("match 0 {_ if false=>{f=loud;},_=>{take(f);}}", false),
        (
            "match 0 {_ if change()=>{f=quiet;},_=>{f=quiet;}}take(f);",
            false,
        ),
        ("match 0 {_ if true=>{f=loud;return;},_=>{take(f);}}", false),
        (
            "match 0 {_ if true=>{},_ if change()=>{},_=>{}}take(f);",
            false,
        ),
        (
            "let before=f;match 0 {_ if change()=>{},_=>{take(before);}}",
            false,
        ),
        (
            "match 0 {_ if (match 0 {_=>change()})=>{},_=>{take(f);}}",
            true,
        ),
        (
            "match 0 {_ if (false) && change()=>{},_=>{take(f);}}",
            false,
        ),
        (
            "match 0 {_ if (true)=>{},_ if change()=>{},_=>{}}take(f);",
            false,
        ),
        (
            "match Maybe::Some(0) {None=>{},_ if change()=>{},_=>{take(f);}}",
            true,
        ),
        (
            "let alias=change;match 0 {_ if alias()=>{},_=>{take(f);}}",
            true,
        ),
        (
            "match 0 {_ if (||{let writer=||{f=loud;};writer();return false;})()=>{},_=>{take(f);}}",
            true,
        ),
        (
            "match 0 {_ if (||{let mut local=quiet;let writer=||{local=loud;};writer();return false;})()=>{},_=>{take(f);}}",
            false,
        ),
        (
            "while let Some(_) = Maybe::Some(0) && change() {break;}take(f);",
            true,
        ),
    ];
    for named in [false, true] {
        for quiet_writer in [false, true] {
            for (body, rejected) in cases {
                let body = if quiet_writer {
                    body.replace("f=loud", "f=quiet")
                } else {
                    body.to_owned()
                };
                let loud = if named {
                    "effect db; fn loud()->void uses {db}{}"
                } else {
                    "fn loud(){println(1);}"
                };
                let write = if quiet_writer { "quiet" } else { "loud" };
                let source = format!(
                    "enum Maybe<T>{{Some(T),None}}fn quiet(){{}}{loud}fn take(f:fn()->void uses {{}}){{}}fn run(){{let mut f=quiet;let change=||{{f={write};return false;}};let change_o=||{{f={write};return Maybe::Some(0);}};{body}}}fn main(){{}}"
                );
                let errors = check_source(&source);
                assert_eq!(
                    errors.iter().any(|e| e.code == ErrorCode::E2610),
                    rejected && !quiet_writer,
                    "{source}: {errors:?}"
                );
                assert!(
                    errors.iter().all(|e| e.code == ErrorCode::E2610),
                    "{source}: {errors:?}"
                );
            }
        }
    }
}

#[test]
fn positive_effect_guard_scaling() {
    for shape in ["guards", "arms", "depth", "bindings", "cells"] {
        let mut previous = None;
        for n in [1, 4, 16] {
            let bindings = if matches!(shape, "bindings" | "cells") {
                n
            } else {
                1
            };
            let mut body = (0..bindings)
                .map(|i| format!("let mut f{i}=quiet;"))
                .collect::<String>();
            body += "let change=||{";
            for i in 0..if shape == "cells" { bindings } else { 1 } {
                body += &format!("f{i}=quiet;");
            }
            body += "return false;};";
            if shape == "depth" {
                for _ in 0..n {
                    body += "match 0 {_ if change()=>{},_=>{";
                }
                body += "take(f0);";
                body += &"}}".repeat(n);
            } else if shape == "arms" {
                body += "match 0 {";
                body += &"_ if change()=>{},".repeat(n);
                body += "_=>{take(f0);}}";
            } else {
                let guards = if shape == "guards" { n } else { 1 };
                body += "match 0 {_ if ";
                body += &vec!["let true = change()"; guards].join(" && ");
                body += "=>{},_=>{take(f0);}}";
            }
            let source =
                format!("fn quiet(){{}}fn take(f:fn()->void uses {{}}){{}}fn main(){{{body}}}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            super::interaction_flow::SNAPSHOT_WORK.with(|c| c.set(0));
            super::interaction_flow::SNAPSHOT_PEAK.with(|c| c.set(0));
            let mut checker = super::TypeChecker::new();
            checker.check_program(&program);
            assert!(
                checker.errors.is_empty(),
                "{shape} {n}: {:?}",
                checker.errors
            );
            let work = super::interaction_flow::SNAPSHOT_WORK.with(|c| c.get());
            let peak = super::interaction_flow::SNAPSHOT_PEAK.with(|c| c.get());
            assert!(peak <= 12 * n + 12, "{shape} {n}: peak={peak}");
            let nodes = checker.interaction_flow_nodes.len();
            let bytes =
                serde_json::to_vec(&checker.interaction_flow_nodes.iter().collect::<Vec<_>>())
                    .unwrap()
                    .len();
            assert!(work <= 512 * n + 512, "{shape} {n}: {work}");
            assert!(nodes <= 32 * n + 32, "{shape} {n}: {nodes}");
            assert!(bytes <= 32768 * n + 32768, "{shape} {n}: {bytes}");
            if let Some(old) = previous {
                assert!(work <= 4 * old + 32, "{shape} {n}: {work} vs {old}");
            }
            previous = Some(work);
            eprintln!(
                "guard scaling {shape} n={n} visits={work} snapshot_slots={peak} nodes={nodes} bytes={bytes}"
            );
        }
    }
    super::interaction_flow::SNAPSHOT_WORK.with(|c| c.set(0));
    super::interaction_flow::SNAPSHOT_PEAK.with(|c| c.set(0));
    let errors = check_source(
        "fn quiet(){}fn main(){let mut f=quiet;let change=||{f=quiet;return false;};match 0{_ if change()=>{},_=>{f();}}}",
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(super::interaction_flow::SNAPSHOT_WORK.with(|c| c.get()), 0);
    assert_eq!(super::interaction_flow::SNAPSHOT_PEAK.with(|c| c.get()), 0);
}
