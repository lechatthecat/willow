use super::*;

fn check_source(source: &str) -> Vec<Diagnostic> {
    let assumed = source.contains("import assumed::foreign;");
    if !assumed && !source.contains("import native::foreign;") {
        return super::super::check::check_source(source);
    }
    let source = source
        .replace("import assumed::foreign;", "")
        .replace("import native::foreign;", "");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
    let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let native = if assumed {
        "#[willow::assume(no_io)] pub fn foreign() {}"
    } else {
        "pub fn foreign() {}"
    };
    let (native, errors) = crate::rust_module::parse(
        std::path::Path::new("native.rs"),
        native,
        crate::diagnostics::FileId(1),
    );
    assert!(errors.is_empty(), "{errors:?}");
    program.items.extend(native.items);
    let mut checker = TypeChecker::new();
    checker.check_program(&program);
    checker.errors
}

fn contract_errors(source: &str) -> Vec<Diagnostic> {
    check_source(source)
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

/// Without body queries an expression-bodied lambda has no stable
/// BodyId to scan. An allocating lambda or one reached through a callback
/// edge stays fail-closed; a direct call whose bounded function-value flow
/// has one non-allocating candidate is proven.
#[test]
fn no_alloc_expression_lambda_without_body_queries_fails_closed() {
    for lambda in [
        "|x: i64| x + 1",
        "|x: i64| [x].len()",
        "|x: i64| { return [x].len(); }",
    ] {
        for body in [
            "return h(1);",
            "let o: Option<i64> = Some(1); return o.map(h).unwrap();",
        ] {
            let source = format!(
                "import std::collections::Array; enum Option<T> {{ Some(T), None }} @effects(no_alloc) fn f(h: fn(i64) -> i64) -> i64 {{ {body} }} fn main() {{ let g = {lambda}; f(g); }}"
            );
            let errors = contract_errors(&source);
            if lambda == "|x: i64| x + 1" && body == "return h(1);" {
                // Bounded function-value flow resolves `h` to its only
                // candidate, which does not allocate.
                assert!(errors.is_empty(), "{lambda} {body}: {errors:?}");
                continue;
            }
            assert!(
                !errors.is_empty() && errors.iter().all(|d| matches!(d.code, ErrorCode::E2610)),
                "{lambda} {body}: {errors:?}"
            );
        }
    }
}

/// Calling an async method creates its task at the call site, whether the
/// method is bound directly or through virtual dispatch.
#[test]
fn no_alloc_async_call_through_dispatch() {
    for (receiver, open) in [("Base", true), ("D", true), ("Base", false)] {
        let modifier = if open { "open" } else { "" };
        let source = format!(
            "open class Base {{ pub {modifier} fn run(self) -> i64 {{ return 1; }} }} class D extends Base {{ {} }} @effects(no_alloc) fn f(x: {receiver}) {{ let _ = spawn x.run(); }} fn main() {{}}",
            if open {
                "pub override fn run(self) -> i64 { return 2; }"
            } else {
                ""
            }
        );
        let errors = contract_errors(&source);
        assert!(
            errors.len() == 1 && errors[0].code == ErrorCode::E2610,
            "{receiver} {open}: {errors:?}"
        );
    }
}

#[test]
fn no_alloc_conversion_dispatch_work_bounds() {
    for n in [8, 32, 128, 512] {
        let mut source = String::from(
            "interface Into<T> { fn into(self)->T; } enum Result<T,E> { Ok(T), Err(E) } open class Source implements Into<i64> { pub open fn into(self)->i64 { return 0; } }",
        );
        for i in 0..n {
            source.push_str(&format!("class C{i} extends Source {{ pub override fn into(self)->i64 {{ return {i}; }} }} @effects(no_alloc) fn guard{i}(x:Result<i64,Source>,y:Result<i64,i64>)->Result<i64,i64> {{ x?; x?; return y; }}"));
        }
        CONTRACT_GRAPH_WORK.with(|v| v.set(0));
        let errors: Vec<_> = check_source(&source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert!(errors.is_empty(), "{n}: {errors:?}");
        let work = CONTRACT_GRAPH_WORK.with(|v| v.get());
        assert!(work <= 20 * n + 100, "{n} {work}");
        println!("conversion-dispatch callers={n} overrides={n} graph={work}");
    }
}

#[test]
fn no_alloc_iteration_work_bounds() {
    for n in [8, 32, 128, 512] {
        for (ty, body, allocates) in [
            ("Map<i64,i64>", "for item in value {}", true),
            (
                "Map<i64,i64>",
                "for outer in value { for inner in value {} }",
                true,
            ),
            ("Array<i64>", "for item in value {}", false),
            ("Range<i64>", "for item in value {}", false),
            ("i64", "for item in 0..value {}", false),
        ] {
            let source = format!(
                "import std::collections::Map; import std::collections::Array; @effects(no_alloc) fn f(value:{ty}) {{ {} }}",
                body.repeat(n)
            );
            ALLOCATION_SCAN_WORK.with(|v| v.set(0));
            let errors: Vec<_> = check_source(&source)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert_eq!(
                errors.len(),
                usize::from(allocates),
                "{ty} {body} {n}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2610),
                "{errors:?}"
            );
            let visits = ALLOCATION_SCAN_WORK.with(|v| v.get());
            assert!(visits <= 25 * n + 10, "{ty} {n} {visits}");
            println!(
                "iteration ty={ty} nested={} n={n} ast={visits}",
                body.contains("outer")
            );
        }
    }
}

#[test]
fn no_alloc_interface_option_work_bounds() {
    for n in [8, 32, 128, 512] {
        for (declaration, payload) in [("interface I {}", "I"), ("interface I<T> {}", "I<i64>")] {
            for (shape, expression) in [("some", "Some(y)"), ("none", "None"), ("propagate", "x?")]
            {
                let body = if shape == "propagate" {
                    "x?;".to_owned()
                } else {
                    format!("if true {{ let v:Option<{payload}> = {expression}; }}")
                };
                let source = format!(
                    "{declaration} enum Option<T> {{ Some(T), None }} @effects(no_alloc) fn f(x:Option<{payload}>,y:{payload})->Option<{payload}> {{ {} return x; }}",
                    body.repeat(n)
                );
                ALLOCATION_SCAN_WORK.with(|v| v.set(0));
                let errors: Vec<_> = check_source(&source)
                    .into_iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(errors.len(), 1, "{payload} {shape} {n}: {errors:?}");
                assert_eq!(errors[0].code, ErrorCode::E2610, "{errors:?}");
                let ast = ALLOCATION_SCAN_WORK.with(|v| v.get());
                assert!(ast <= 20 * n + 20, "{payload} {shape} {n} {ast}");
                println!("interface-option payload={payload} shape={shape} n={n} ast={ast}");
            }
        }
    }
}

#[test]
fn no_alloc_enum_representation_work_bounds() {
    for n in [8, 32, 128, 512] {
        let variants = (0..n)
            .map(|i| format!("V{i}"))
            .collect::<Vec<_>>()
            .join(",");
        for (shape, body) in [("tags", "Color::V0;"), ("propagation", "x?;")] {
            let source = format!(
                "enum Color {{ {variants} }} enum Result<T,E> {{ Ok(T), Err(E) }} @effects(no_alloc) fn f(x:Result<i64,bool>)->Result<i64,bool> {{ {} return x; }}",
                body.repeat(n)
            );
            ALLOCATION_SCAN_WORK.with(|v| v.set(0));
            ENUM_REPR_WORK.with(|v| v.set(0));
            let errors: Vec<_> = check_source(&source)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert!(errors.is_empty(), "{shape} {n}: {errors:?}");
            let ast = ALLOCATION_SCAN_WORK.with(|v| v.get());
            let variants = ENUM_REPR_WORK.with(|v| v.get());
            assert!(ast <= 10 * n + 10, "{shape} {n} {ast}");
            assert!(variants <= n, "{shape} {n} {variants}");
            println!("enum-repr shape={shape} n={n} ast={ast} variants={variants}");
        }
    }
}

#[test]
fn no_alloc_storage_lowering_paths() {
    for (source, allocation) in [
        ("fn f(a:&mut Array<I>,v:I) { a[0]=v; }", true),
        (
            "fn f(a:&mut Array<Option<i64>>,v:Option<i64>) { a[0]=v; }",
            true,
        ),
        ("fn f(a:&mut Array<i64>,v:i64) { a[0]=v; }", false),
        (
            "fn f(a:Map<Option<i64>,i64>,v:Option<i64>) { a.contains(v); }",
            true,
        ),
        ("fn f(a:&mut Map<i64,I>,v:I) { a.insert(0,v); }", true),
        ("fn f(a:Map<i64,i64>,v:i64) { a.contains(v); }", true),
        ("fn f(c:Channel<I>,v:&mut I) { c.send(v); }", true),
        ("fn f(c:Mutex<I>) { lock c as v {} }", true),
        ("fn f(c:RwLock<I>) { lock read c as v {} }", false),
        ("fn f(c:Mutex<i64>) { lock c as v {} }", false),
        (
            "fn f(c:Channel<I>,v:&mut I) { select { c.send(v) => {} } }",
            true,
        ),
    ] {
        let source = format!(
            "import std::collections::Array; import std::collections::Map; interface Send {{}} interface Sync extends Send {{}} interface I extends Sync {{}} enum Option<T> {{ Some(T), None }} enum Result<T,E> {{ Ok(T), Err(E) }} @effects(no_alloc) {source}"
        );
        let errors: Vec<_> = check_source(&source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        if allocation {
            assert!(
                errors.iter().any(|d| d.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }
}

#[test]
fn no_alloc_range_storage_work_bounds() {
    for n in [8, 32, 128, 512] {
        for (shape, body, allocation) in [
            ("materialized", "0..10;", true),
            ("inline", "for i in 0..10 {}", false),
            ("pair-store", "c.set(v);", true),
        ] {
            let source = format!(
                "interface Send {{}} interface Sync extends Send {{}} interface I extends Sync {{}} enum Option<T> {{ Some(T), None }} enum Result<T,E> {{ Ok(T), Err(E) }} @effects(no_alloc) fn f(c:BlockingCell<I>,v:&mut I) {{ {} }}",
                body.repeat(n)
            );
            ALLOCATION_SCAN_WORK.with(|v| v.set(0));
            let errors = check_source(&source);
            assert_eq!(
                errors.iter().filter(|d| d.code == ErrorCode::E2610).count(),
                usize::from(allocation),
                "{shape} {n}: {errors:?}"
            );
            assert!(
                errors
                    .iter()
                    .all(|d| d.severity != Severity::Error || d.code == ErrorCode::E2610),
                "{errors:?}"
            );
            let visits = ALLOCATION_SCAN_WORK.with(|v| v.get());
            assert!(visits <= 20 * n + 10, "{shape} {n} {visits}");
            println!("allocation-scan shape={shape} n={n} ast={visits}");
        }
    }
}

#[test]
fn no_alloc_materialized_ranges_and_typed_storage() {
    for (source, allocation) in [
        ("fn f() { let r=0..10; }", true),
        ("fn f() { helper(); } fn helper() { let r=0..10; }", true),
        ("fn f() { for i in 0..10 {} }", false),
        ("fn f(n:i64) { for i in 0..n { for j in 0..i {} } }", false),
        ("fn f() { for i in 0..10 { let r=0..i; } }", true),
        ("fn f(c:BlockingCell<I>,v:&mut I) { c.set(v); }", true),
        ("fn f(c:BlockingRwCell<I>,v:&mut I) { c.write(v); }", true),
        (
            "fn f(c:BlockingCell<Option<i64>>,v:Option<i64>) { c.set(v); }",
            true,
        ),
        (
            "fn f(c:BlockingCell<Option<bool>>,v:Option<bool>) { c.set(v); }",
            true,
        ),
        (
            "fn f(c:BlockingCell<Option<f64>>,v:Option<f64>) { c.set(v); }",
            true,
        ),
        (
            "fn f(c:BlockingRwCell<Result<i64,bool>>,v:Result<i64,bool>) { c.write(v); }",
            true,
        ),
        (
            "fn f(c:BlockingCell<I>,v:&mut I) { helper(c,&mut v); } fn helper(c:BlockingCell<I>,v:&mut I) { c.set(v); }",
            true,
        ),
        ("fn f(c:BlockingCell<i64>,v:i64) { c.set(v); }", false),
        ("fn f(c:BlockingCell<f64>,v:f64) { c.set(v); }", false),
        ("fn f(c:BlockingCell<bool>,v:bool) { c.set(v); }", false),
        ("fn f(c:BlockingRwCell<i64>,v:i64) { c.write(v); }", false),
        ("fn f(c:BlockingCell<String>,v:String) { c.set(v); }", false),
        (
            "fn f(c:BlockingCell<Option<String>>,v:Option<String>) { c.set(v); }",
            false,
        ),
        ("fn f(c:BlockingCell<I>)->I { return c.get(); }", false),
        (
            "fn f(c:BlockingRwCell<Option<i64>>)->Option<i64> { return c.read(); }",
            false,
        ),
        (
            "fn f(c:C,v:I) { c.set(v); } class C { pub fn set(self,v:I) {} }",
            false,
        ),
    ] {
        let source = format!(
            "interface Send {{}} interface Sync extends Send {{}} interface I extends Sync {{}} enum Option<T> {{ Some(T), None }} enum Result<T,E> {{ Ok(T), Err(E) }} @effects(no_alloc) {source}"
        );
        let errors: Vec<_> = check_source(&source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        if allocation {
            assert!(
                errors.iter().any(|d| d.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }
}

#[test]
fn panic_allocation_contract_work_bounds() {
    for (contract, leaf) in [("no_panic", "panic(\"bad\");"), ("no_alloc", "let a=[1];")] {
        for shape in ["chain", "fanout", "cycle"] {
            for n in [8, 32, 128, 512] {
                let mut source = format!("fn leaf() {{ {leaf} }} ");
                for i in 0..n {
                    let next = if shape == "fanout" || i == 0 {
                        "leaf".to_owned()
                    } else {
                        format!("node_{}", i - 1)
                    };
                    let back = if shape == "cycle" && i == 0 {
                        format!("node_{}();", n - 1)
                    } else {
                        String::new()
                    };
                    source.push_str(&format!("fn node_{i}() {{ {next}(); {next}(); {back} }} "));
                }
                source.push_str(&format!(
                    "@effects({contract}) fn guard() {{ node_{}(); }}",
                    n - 1
                ));
                CONTRACT_GRAPH_WORK.with(|v| v.set(0));
                PATH_WORK.with(|v| v.set(0));
                ALLOCATION_SCAN_WORK.with(|v| v.set(0));
                crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.set(0));
                let errors = check_source(&source);
                assert_eq!(
                    errors.iter().filter(|e| e.code == ErrorCode::E2610).count(),
                    1,
                    "{errors:?}"
                );
                let graph = CONTRACT_GRAPH_WORK.with(|v| v.get());
                let paths = PATH_WORK.with(|v| v.get());
                let ast = ALLOCATION_SCAN_WORK.with(|v| v.get());
                let edges = crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.get());
                assert!(
                    graph <= 12 * (n + 4)
                        && paths <= 60 * (n + 4)
                        && ast <= 40 * (n + 4)
                        && edges <= 24 * (n + 4),
                    "{contract} {shape} {n}: {graph} {paths} {ast} {edges}"
                );
                println!(
                    "{contract} {shape} n={n} graph={graph} paths={paths} ast={ast} edges={edges}"
                );
            }
        }
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "Keep the positive and negative contract matrix together"
)]
fn panic_allocation_contract_matrix() {
    for (label, source, expected) in [
        (
            "string constant",
            "const MSG:String=\"hi\"; @effects(no_alloc) fn f()->String { return MSG; }",
            Some(ErrorCode::E2610),
        ),
        (
            "shadowed constant",
            "const MSG:String=\"hi\"; @effects(no_alloc) fn f(MSG:String)->String { return MSG; }",
            None,
        ),
        (
            "requires",
            "@effects(no_panic) fn f(x:i64)->i64 requires x>0 { return x; }",
            Some(ErrorCode::E2610),
        ),
        (
            "ensures",
            "@effects(no_panic) fn f(x:i64)->i64 ensures result>0 { return x; }",
            Some(ErrorCode::E2610),
        ),
        (
            "literal string",
            "@effects(no_alloc) fn f()->String { return \"hello\"; }",
            Some(ErrorCode::E2610),
        ),
        (
            "closure creation",
            "@effects(no_alloc) fn f(x:i64) { let g:fn()->i64 = || x; }",
            Some(ErrorCode::E2610),
        ),
        (
            "pure dispatch",
            "interface I { fn f(self); } class C implements I { pub fn f(self) {} } @effects(no_panic,no_alloc) fn f(i:I) { i.f(); }",
            None,
        ),
        (
            "pure integer",
            "@effects(no_panic, no_alloc) fn f()->i64 { return 7; }",
            None,
        ),
        (
            "explicit panic",
            "@effects(no_panic) fn f() { panic(\"bad\"); }",
            Some(ErrorCode::E2610),
        ),
        (
            "checked arithmetic",
            "@effects(no_panic) fn f(x:i64)->i64 { return x+1; }",
            Some(ErrorCode::E2610),
        ),
        (
            "division",
            "@effects(no_panic) fn f(x:i64)->i64 { return 10/x; }",
            Some(ErrorCode::E2610),
        ),
        (
            "index",
            "import std::collections::Array; @effects(no_panic) fn f(a:Array<i64>)->i64 { return a[0]; }",
            Some(ErrorCode::E2610),
        ),
        (
            "array literal",
            "@effects(no_alloc) fn f() { let a=[1,2]; }",
            Some(ErrorCode::E2610),
        ),
        (
            "object",
            "class C { pub x:i64; } @effects(no_alloc) fn f() { let c=new C(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "concat",
            "@effects(no_alloc) fn f(a:String,b:String)->String { return a+b; }",
            Some(ErrorCode::E2610),
        ),
        (
            "helper panic",
            "fn leaf() { panic(\"bad\"); } fn middle() { leaf(); } @effects(no_panic) fn f() { middle(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "helper allocation",
            "fn leaf() { let a=[1]; } fn middle() { leaf(); } @effects(no_alloc) fn f() { middle(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown panic",
            "fn boom() { panic(\"bad\"); } @effects(no_panic) fn f(g:fn()) { g(); } fn use_f() { f(boom); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown allocation",
            "fn grow() { let a=[1]; } @effects(no_alloc) fn f(g:fn()) { g(); } fn use_f() { f(grow); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unresolved mutable callback panic",
            "@effects(no_panic) fn f(g:&mut fn()) { g(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unused mutable callback no_panic",
            "@effects(no_panic) fn f(g:&mut fn()) {}",
            None,
        ),
        (
            "unresolved mutable callback allocation",
            "@effects(no_alloc) fn f(g:&mut fn()) { g(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unused mutable callback no_alloc",
            "@effects(no_alloc) fn f(g:&mut fn()) {}",
            None,
        ),
        (
            "foreign panic",
            "import native::foreign; @effects(no_panic) fn f() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "foreign allocation",
            "import native::foreign; @effects(no_alloc) fn f() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "foreign io promise",
            "import assumed::foreign; @effects(no_alloc) fn f() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "panic weakening",
            "open class B { @effects(no_panic,no_alloc) pub open fn f(self) {} } class C extends B { @effects(no_alloc) pub override fn f(self) {} }",
            Some(ErrorCode::E2611),
        ),
        (
            "allocation weakening",
            "open class B { @effects(no_panic,no_alloc) pub open fn f(self) {} } class C extends B { @effects(no_panic) pub override fn f(self) {} }",
            Some(ErrorCode::E2611),
        ),
        (
            "strengthening",
            "open class B { @effects(no_panic) pub open fn f(self) {} } class C extends B { @effects(no_panic,no_alloc) pub override fn f(self) {} }",
            None,
        ),
        (
            "inherited allocation",
            "interface I { @effects(no_alloc) fn f(self); } class C implements I { pub fn f(self) { let a=[1]; } }",
            Some(ErrorCode::E2610),
        ),
        (
            "dispatch allocation",
            "interface I { fn f(self); } class C implements I { pub fn f(self) { let a=[1]; } } @effects(no_alloc) fn f(i:I) { i.f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "dispatch panic",
            "interface I { fn f(self); } class C implements I { pub fn f(self) { panic(\"bad\"); } } @effects(no_panic) fn f(i:I) { i.f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unresolved dispatch",
            "interface I { fn f(self); } @effects(no_alloc) fn f(i:I) { i.f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "generic pure",
            "@effects(no_panic,no_alloc) fn f<T>(x:T)->T { return x; }",
            None,
        ),
        (
            "generic allocation",
            "@effects(no_alloc) fn f<T>(x:T) { let a=[x]; }",
            Some(ErrorCode::E2610),
        ),
        (
            "recursive pure",
            "fn a() { b(); } fn b() { a(); } @effects(no_panic,no_alloc) fn f() { a(); }",
            None,
        ),
        (
            "task allocation",
            "fn child() {} @effects(no_alloc) fn f() { spawn child(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "arithmetic allocation free",
            "@effects(no_alloc) fn f(x:i64)->i64 { return x+1; }",
            None,
        ),
    ] {
        let errors: Vec<_> = check_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        if let Some(code) = expected {
            assert!(errors.iter().any(|d| d.code == code), "{label}: {errors:?}");
            assert!(
                errors
                    .iter()
                    .all(|d| matches!(d.code, ErrorCode::E2610 | ErrorCode::E2611)),
                "{label}: {errors:?}"
            );
            if label.starts_with("helper") {
                assert!(
                    errors
                        .iter()
                        .any(|d| d.notes.iter().any(|n| n.contains("f -> middle -> leaf"))),
                    "{label}: {errors:?}"
                );
            }
        } else {
            assert!(errors.is_empty(), "{label}: {errors:?}");
        }
    }
}

#[test]
fn io_contract_graph_work_is_bounded() {
    for shape in ["chain", "fanout", "cycle"] {
        for n in [8, 32, 128, 512] {
            let mut source = String::from("fn leaf() { println(1); } ");
            for i in 0..n {
                let next = if shape == "fanout" || i == 0 {
                    "leaf".to_owned()
                } else {
                    format!("node_{}", i - 1)
                };
                source.push_str(&format!(
                    "fn node_{i}() {{ {next}(); {} }} ",
                    if shape == "cycle" && i == 0 {
                        format!("node_{}();", n - 1)
                    } else {
                        String::new()
                    }
                ));
            }
            source.push_str(&format!(
                "@effects(no_io) fn guard() {{ node_{}(); }}",
                n - 1
            ));
            CONTRACT_GRAPH_WORK.with(|v| v.set(0));
            PATH_WORK.with(|v| v.set(0));
            crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            let errors = check_source(&source);
            assert_eq!(
                errors.iter().filter(|d| d.code == ErrorCode::E2610).count(),
                1,
                "{shape} {n}: {errors:?}"
            );
            let graph = CONTRACT_GRAPH_WORK.with(|v| v.get());
            let paths = PATH_WORK.with(|v| v.get());
            let visits = crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.get());
            assert!(graph <= 12 * (n + 4), "{shape} {n} graph={graph}");
            assert!(paths <= 30 * (n + 4), "{shape} {n} paths={paths}");
            // The shared contract solve now carries panic/allocation too.
            // Bound visits per supported bit, rather than assuming three bits.
            assert!(
                visits <= 4 * CONTRACT_BITS.len() * (n + 4),
                "{shape} {n} edges={visits}"
            );
            println!(
                "io-contract shape={shape} nodes={n} graph={graph} paths={paths} edge_visits={visits}"
            );
        }
    }
}

#[test]
fn io_contract_std_resource_catalog_is_complete() {
    for module in crate::stdlib_schema::STDLIB_SCHEMA {
        match module.name {
            "fs" | "net" | "env" | "time" => {}
            // Console output is syntax, tested through its overload ABI inventory.
            "io" => {
                assert_eq!(
                    module
                        .items
                        .iter()
                        .map(|item| item.name)
                        .collect::<Vec<_>>(),
                    ["println", "print", "eprintln", "eprint"]
                );
                continue;
            }
            // Pure value modules, or callback-driven effects classified at call sites.
            "text" | "collections" | "option" | "result" | "parallel" | "path" => continue,
            other => panic!("classify external access for new standard module {other}"),
        }
        for item in module.items {
            if !matches!(
                item.kind,
                crate::stdlib_schema::StdItemKind::Function { .. }
            ) {
                continue;
            }
            let builtin = crate::semantic::intrinsics::namespace_builtin(module.name, item.name)
                .unwrap_or_else(|| panic!("unclassified {}::{}", module.name, item.name));
            assert!(
                willow_abi::runtime_symbol(builtin.runtime)
                    .unwrap()
                    .effects()
                    .contains(RuntimeEffects::MAY_IO),
                "{}::{}",
                module.name,
                item.name
            );
        }
    }
}

#[test]
fn io_contract_permission_matrix() {
    let cases = [
        (
            "defer",
            "@effects(no_io) fn f() { defer println(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "synchronization",
            "@effects(no_io) fn f(c:BlockingCell<i64>) { c.get(); }",
            None,
        ),
        ("empty", "@effects(no_io) fn f() {}", None),
        (
            "arithmetic",
            "@effects(no_io) fn f(x:i64)->i64 { return x+1; }",
            None,
        ),
        (
            "allocation",
            "@effects(no_io) fn f()->String { return 3.to_string(); }",
            None,
        ),
        (
            "print",
            "@effects(no_io) fn f() { print(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "println",
            "@effects(no_io) fn f() { println(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "stderr",
            "@effects(no_io) fn f() { eprint(1); eprintln(2); }",
            Some(ErrorCode::E2610),
        ),
        (
            "transitive",
            "fn leaf() { println(1); } fn relay() { leaf(); } @effects(no_io) fn f() { relay(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "recursive",
            "fn leaf(x:bool) { if x { leaf(false); } else { println(1); } } @effects(no_io) fn f() { leaf(true); }",
            Some(ErrorCode::E2610),
        ),
        (
            "pure helper",
            "fn leaf() {} @effects(no_io) fn f() { leaf(); }",
            None,
        ),
        (
            "unknown foreign",
            "import native::foreign; @effects(no_io) fn f() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "declared foreign",
            "import assumed::foreign; @effects(no_io) fn f() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "foreign relay",
            "import native::foreign; fn relay() { foreign(); } @effects(no_io) fn f() { relay(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "declared relay",
            "import assumed::foreign; fn relay() { foreign(); } @effects(no_io) fn f() { relay(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unused foreign",
            "import native::foreign; @effects(no_io) fn f() {}",
            None,
        ),
        (
            "callback unknown",
            "fn loud() { println(1); } @effects(no_io) fn f(cb:fn()) { cb(); } fn use_f() { f(loud); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unresolved mutable callback",
            "@effects(no_io) fn f(cb:&mut fn()) { cb(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unused mutable callback no_io",
            "@effects(no_io) fn f(cb:&mut fn()) {}",
            None,
        ),
        (
            "callback parameter with quiet argument",
            "fn quiet() {} @effects(no_io) fn f(cb:fn()) { cb(); } fn use_f() { f(quiet); }",
            None,
        ),
        (
            "constructor",
            "class C { pub init(self) { println(1); } } @effects(no_io) fn f() { let c = new C(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "method",
            "class C { pub fn out(self) { println(1); } } @effects(no_io) fn f(c:C) { c.out(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "override",
            "open class B { pub open fn out(self) {} } class C extends B { pub override fn out(self) { println(1); } } @effects(no_io) fn f(b:B) { b.out(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "interface",
            "interface I { fn out(self); } class C implements I { pub fn out(self) { println(1); } } @effects(no_io) fn f(i:I) { i.out(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "inherited obligation",
            "open class B { @effects(no_io) pub open fn out(self) {} } class C extends B { pub override fn out(self) { println(1); } }",
            Some(ErrorCode::E2610),
        ),
        (
            "combined",
            "@effects(no_io,no_block) fn f() { println(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "async body",
            "@effects(no_io) fn f() { println(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "async callee",
            "fn leaf() { println(1); } @effects(no_io) fn f() { leaf(); }",
            Some(ErrorCode::E2610),
        ),
    ];
    for (label, source, expected) in cases {
        let errors: Vec<_> = check_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        if let Some(code) = expected {
            assert!(errors.iter().any(|d| d.code == code), "{label}: {errors:?}");
            if errors
                .iter()
                .any(|d| d.code == ErrorCode::E2610 && !d.undetermined)
            {
                assert!(
                    errors.iter().any(|d| d.code == code
                        && d.labels
                            .iter()
                            .any(|label| label.message.starts_with("root operation"))),
                    "{label}: missing source witness: {errors:?}"
                );
            }
            assert!(
                errors
                    .iter()
                    .all(|d| matches!(d.code, ErrorCode::E2610 | ErrorCode::E2611)),
                "{label}: {errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{label}: {errors:?}");
        }
    }
}

#[test]
fn effect_contract_proven_wait_dominates_uncertain_value() {
    let errors = check_source(
        "fn wait() { println(1); } @effects(no_wait) fn guard() { let f = wait; f(); println(2); }",
    );
    assert!(
        errors.iter().any(|d| d.code == ErrorCode::E2610),
        "{errors:?}"
    );
    assert!(!errors.iter().any(|d| d.undetermined), "{errors:?}");
    let errors =
        check_source("fn guard() { let m = Mutex::new(0); lock m as value { println(1); } }");
    assert!(
        errors.iter().all(|d| d.severity != Severity::Error),
        "{errors:?}"
    );
}

#[test]
fn purity_spelling_inherited_work_is_linear() {
    for n in [8, 32, 128] {
        for shape in ["chain", "fanout"] {
            let mut source = String::from("open class C0 { @pure pub open fn f(self) {} }\n");
            for i in 1..n {
                let parent = if shape == "chain" { i - 1 } else { 0 };
                source.push_str(&format!("open class C{i} extends C{parent} {{ @effects(pure, pure) pub open override fn f(self) {{}} }}\n"));
            }
            OBLIGATION_WORK.with(|v| v.set(0));
            let errors = check_source(&source);
            assert!(
                errors.iter().all(|d| d.severity != Severity::Error),
                "{errors:?}"
            );
            let work = OBLIGATION_WORK.with(|v| v.get());
            assert_eq!(work, 2 * n - 1, "{shape} {n}");
            println!("purity-obligations shape={shape} classes={n} visits={work}");
        }
    }
}

#[test]
fn effect_contract_obligation_and_arity_work_bounds() {
    let declarations = "fn wait(c: BlockingCell<i64>) { c.get(); }\n";
    CONTRACT_GRAPH_WORK.with(|v| v.set(0));
    assert!(
        check_source(&format!(
            "{declarations} fn baseline(c: BlockingCell<i64>) {{ let f = wait; f(c); }}"
        ))
        .is_empty()
    );
    let baseline = CONTRACT_GRAPH_WORK.with(|v| v.get());
    for n in [8, 32, 128] {
        for shape in ["chain", "fanout"] {
            let mut source =
                String::from("open class C0 { @effects(no_wait) pub open fn f(self) {} }\n");
            for i in 1..n {
                let parent = if shape == "chain" { i - 1 } else { 0 };
                source.push_str(&format!("open class C{i} extends C{parent} {{ @effects(no_wait) pub open override fn f(self) {{}} }}\n"));
            }
            OBLIGATION_WORK.with(|v| v.set(0));
            let errors = check_source(&source);
            assert!(
                errors.iter().all(|d| d.severity != Severity::Error),
                "{errors:?}"
            );
            let work = OBLIGATION_WORK.with(|v| v.get());
            assert_eq!(work, 2 * n - 1, "{shape} {n}");
            println!("contract-obligations shape={shape} classes={n} visits={work}");
        }
        let mut source = String::from(declarations);
        for i in 0..n {
            source.push_str(&format!(
                "fn relay{i}(c: BlockingCell<i64>) {{ let f = wait; f(c); }}\n"
            ));
        }
        CONTRACT_GRAPH_WORK.with(|v| v.set(0));
        let errors = check_source(&source);
        assert!(
            errors.iter().all(|d| d.severity != Severity::Error),
            "{errors:?}"
        );
        let work = CONTRACT_GRAPH_WORK.with(|v| v.get());
        // One node and one edge per relay in each of the proven, bound and
        // open certainty graphs.
        assert!(
            work - baseline <= 6 * (n - 1),
            "{n}: {work}, baseline={baseline}"
        );
        println!("contract-arity callers={n} values={n} visits={work}");
    }
}

#[test]
fn effect_contract_polymorphic_perspectives() {
    let cases = [
        (
            "trusted blocking ABI",
            "@effects(no_wait) fn guard() { println(1); }",
            Some(ErrorCode::E2610),
        ),
        (
            "printing does not suspend",
            "@effects(no_suspend) fn guard() { print(1); }",
            None,
        ),
        (
            "blocking ABI through helper",
            "fn helper() { print(1); } @effects(no_block) fn guard() { helper(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unannotated interface implementation waits",
            "interface I { @effects(no_wait) fn f(self, c: BlockingCell<i64>); } class C implements I { pub fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            Some(ErrorCode::E2610),
        ),
        (
            "unannotated interface implementation pure",
            "interface I { @effects(no_wait) fn f(self); } class C implements I { pub fn f(self) {} }",
            None,
        ),
        (
            "override weakens",
            "open class B { @effects(no_wait) pub open fn f(self) {} } class C extends B { @effects(no_suspend) pub override fn f(self) {} }",
            Some(ErrorCode::E2611),
        ),
        (
            "override strengthens",
            "open class B { @effects(no_suspend) pub open fn f(self) {} } class C extends B { @effects(no_wait) pub override fn f(self) {} }",
            None,
        ),
        (
            "override preserves",
            "open class B { @effects(no_wait) pub open fn f(self) {} } class C extends B { @effects(no_wait) pub override fn f(self) {} }",
            None,
        ),
        (
            "omitted annotation inherits",
            "open class B { @effects(no_wait) pub open fn f(self, c: BlockingCell<i64>) {} } class C extends B { pub override fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            Some(ErrorCode::E2610),
        ),
        (
            "omitted annotation pure",
            "open class B { @effects(no_wait) pub open fn f(self) {} } class C extends B { pub override fn f(self) {} }",
            None,
        ),
        (
            "combined prohibitions preserve",
            "open class B { @effects(no_wait) pub open fn f(self) {} } class C extends B { @effects(no_suspend, no_block) pub override fn f(self) {} }",
            None,
        ),
        (
            "interface weakening",
            "interface I { @effects(no_wait) fn f(self); } class C implements I { @effects(no_block) pub fn f(self) {} }",
            Some(ErrorCode::E2611),
        ),
        (
            "deep inherited implementation",
            "interface I { @effects(no_wait) fn f(self, c: BlockingCell<i64>); } open class B { pub fn f(self, c: BlockingCell<i64>) { c.get(); } } class C extends B implements I {}",
            Some(ErrorCode::E2610),
        ),
        (
            "virtual mixture",
            "open class B { pub open fn f(self, c: BlockingCell<i64>) {} } class C extends B { pub override fn f(self, c: BlockingCell<i64>) { c.get(); } } @effects(no_wait) fn guard(b: B, c: BlockingCell<i64>) { b.f(c); }",
            Some(ErrorCode::E2610),
        ),
        (
            "virtual all pure",
            "open class B { pub open fn f(self) {} } class C extends B { pub override fn f(self) {} } @effects(no_wait) fn guard(b: B) { b.f(); }",
            None,
        ),
        (
            "interface mixture",
            "interface I { fn f(self, c: BlockingCell<i64>); } class A implements I { pub fn f(self, c: BlockingCell<i64>) {} } class B implements I { pub fn f(self, c: BlockingCell<i64>) { c.get(); } } @effects(no_wait) fn guard(i: I, c: BlockingCell<i64>) { i.f(c); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown interface target",
            "interface I { fn f(self); } @effects(no_wait) fn guard(i: I) { i.f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown function parameter",
            "fn wait() { let ch=Channel<i64>::new(); ch.recv(); } @effects(no_wait) fn guard(f: fn()) { f(); } fn use_guard() { guard(wait); }",
            Some(ErrorCode::E2610),
        ),
        (
            "uncalled function parameter",
            "@effects(no_wait) fn guard(f: fn()) { f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown helper callback",
            "fn wait() { let ch=Channel<i64>::new(); ch.recv(); } fn relay(f: fn()) { f(); } @effects(no_wait) fn guard(f: fn()) { relay(f); } fn use_guard() { guard(wait); }",
            Some(ErrorCode::E2610),
        ),
        (
            "uncalled helper callback",
            "fn wait() { let ch=Channel<i64>::new(); ch.recv(); } fn relay(f: fn()) { f(); } @effects(no_wait) fn guard(f: fn()) { relay(f); } fn elsewhere() { relay(wait); }",
            Some(ErrorCode::E2610),
        ),
        (
            "waiting named function value",
            "fn wait(c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn guard(c: BlockingCell<i64>) { let f = wait; f(c); }",
            Some(ErrorCode::E2610),
        ),
        (
            "waiting value through argument",
            "fn wait(c: BlockingCell<i64>) { c.get(); } fn relay(f: fn(BlockingCell<i64>), c: BlockingCell<i64>) { f(c); } @effects(no_wait) fn guard(c: BlockingCell<i64>) { relay(wait, c); }",
            Some(ErrorCode::E2610),
        ),
        (
            "waiting captured closure",
            "@effects(no_wait) fn guard(c: BlockingCell<i64>) { let f = || { c.get(); }; f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "closure captures waiting value",
            "fn wait(c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn guard(c: BlockingCell<i64>) { let f = wait; let g = || { f(c); }; g(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unverified ffi",
            "import native::foreign; @effects(no_wait) fn guard() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "ffi cannot prove no suspend",
            "import native::foreign; @effects(no_suspend) fn guard() { foreign(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "ffi transitive",
            "import native::foreign; fn relay() { foreign(); } @effects(no_block) fn guard() { relay(); }",
            None,
        ),
        (
            "trusted arithmetic",
            "@effects(no_wait) fn guard(n: i64) -> i64 { return n + 1; }",
            None,
        ),
        (
            "async creation",
            "fn wait() { sleep(1); } @effects(no_wait) fn guard() { spawn wait(); }",
            None,
        ),
        (
            "unannotated ffi unaffected",
            "import native::foreign; fn guard() { foreign(); }",
            None,
        ),
    ];
    for (label, source, expected) in cases {
        let errors = check_source(source);
        let codes: Vec<_> = errors
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.code)
            .collect();
        if let Some(code) = expected {
            assert!(codes.contains(&code), "{label}: {errors:?}");
            assert!(
                codes
                    .iter()
                    .all(|c| [ErrorCode::E2610, ErrorCode::E2611].contains(c)),
                "{label}: {errors:?}"
            );
            if [
                "unknown interface target",
                "unknown function parameter",
                "uncalled function parameter",
                "unknown helper callback",
                "uncalled helper callback",
            ]
            .contains(&label)
            {
                assert!(
                    errors
                        .iter()
                        .filter(|d| d.code == ErrorCode::E2610)
                        .all(|d| d.undetermined),
                    "{label}: uncertainty was reported as proof: {errors:?}"
                );
            }
        } else {
            assert!(codes.is_empty(), "{label}: {errors:?}");
        }
    }
}

#[test]
fn foreign_dispatch_certainty_survives_local_forwarding() {
    for body in [
        "foreign();",
        "relay();",
        "let f=||{foreign();};f();",
        "let f=relay;f();",
        "apply(relay);",
    ] {
        for contract in ["no_wait", "no_suspend", "no_io"] {
            for unrelated in ["", "fn other(f:fn()){f();}"] {
                let source = format!(
                    "import native::foreign; fn relay(){{foreign();}} fn apply(f:fn()){{f();}} {unrelated} @effects({contract}) fn guard(){{{body}}}"
                );
                let diagnostics = contract_errors(&source);
                let failures: Vec<_> = diagnostics
                    .iter()
                    .filter(|d| d.code == ErrorCode::E2610)
                    .collect();
                assert!(!failures.is_empty(), "{source}: {diagnostics:?}");
                assert!(
                    failures
                        .iter()
                        .all(|d| d.undetermined == (contract == "no_io")),
                    "{source}: {diagnostics:?}"
                );
            }
        }
    }
}

#[test]
fn no_wait_contract_allows_unused_callback_parameters() {
    for source in [
        "@effects(no_wait) fn guard(f: fn()) {}",
        "fn relay(f: fn()) {} @effects(no_wait) fn guard(f: fn()) { relay(f); }",
    ] {
        let errors = check_source(source);
        assert!(
            errors.iter().all(|d| d.severity != Severity::Error),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn effect_contract_generic_default_check_count_is_linear() {
    use super::super::check_decls::DEFAULT_BODY_CHECKS;
    for count in [8, 32, 128] {
        let source: String = (0..count).map(|i| format!(
                "interface I{i}<T> {{ fn leaf(self, c: BlockingCell<i64>) {{ c.get(); }} fn middle(self, c: BlockingCell<i64>) {{ self.leaf(c); }} @effects(no_wait) fn guarded(self, c: BlockingCell<i64>) {{ self.middle(c); }} }}\n"
            )).collect();
        DEFAULT_BODY_CHECKS.with(|checks| checks.set(0));
        let errors = check_source(&source);
        assert_eq!(
            errors.iter().filter(|e| e.code == ErrorCode::E2610).count(),
            count,
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .all(|e| e.severity != Severity::Error || e.code == ErrorCode::E2610),
            "{errors:?}"
        );
        let checks = DEFAULT_BODY_CHECKS.with(|checks| checks.get());
        assert_eq!(checks, 3 * count);
        println!(
            "generic-default-checks interfaces={count} bodies={} checks={checks}",
            3 * count
        );
    }
}

#[test]
fn effect_contract_unused_generic_interface_defaults() {
    let cases = [
        (
            "interface I<T> { @effects(no_wait) fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            Some("BlockingCell.get"),
        ),
        (
            "interface I<T> { @effects(no_block) fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            Some("BlockingCell.get"),
        ),
        (
            "interface I<T> { @effects(no_suspend) fn f(self, c: Channel<i64>) { c.recv(); } }",
            Some("Channel.recv"),
        ),
        (
            "fn leaf(c: BlockingCell<i64>) { c.get(); } fn middle(c: BlockingCell<i64>) { leaf(c); } interface I<T> { @effects(no_wait) fn f(self, c: BlockingCell<i64>) { middle(c); } }",
            Some("BlockingCell.get"),
        ),
        (
            "interface I<T> { fn helper(self, c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn f(self, c: BlockingCell<i64>) { self.helper(c); } }",
            Some("BlockingCell.get"),
        ),
        (
            "interface I<T> { @effects(no_wait) fn f(self, value: T) -> T { return value; } }",
            None,
        ),
        (
            "interface I<T> { @effects(no_wait) fn f(self, value: T) -> T; }",
            None,
        ),
        (
            "interface I<T> { fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            None,
        ),
    ];
    for (source, root) in cases {
        let errors = check_source(source);
        assert!(
            errors
                .iter()
                .all(|d| d.severity != Severity::Error || d.code == ErrorCode::E2610),
            "{source}: {errors:?}"
        );
        let contract_errors: Vec<_> = errors
            .iter()
            .filter(|d| d.code == ErrorCode::E2610)
            .collect();
        assert_eq!(
            contract_errors.len(),
            usize::from(root.is_some()),
            "{source}: {errors:?}"
        );
        if let Some(root) = root {
            assert!(
                contract_errors[0]
                    .labels
                    .iter()
                    .any(|l| l.message == format!("root operation `{root}`")),
                "{errors:?}"
            );
        }
    }
}

#[test]
fn effect_contract_mixed_direct_and_transitive_wait_bits() {
    for reverse in [false, true] {
        for (contract, root) in [("no_suspend", "sleep"), ("no_block", "BlockingCell.get")] {
            let body = if reverse {
                "sleep(1); c.get();"
            } else {
                "c.get(); sleep(1);"
            };
            let source = format!("@effects({contract}) fn f(c: BlockingCell<i64>) {{ {body} }}");
            let errors = check_source(&source);
            let error = errors
                .iter()
                .find(|d| d.code == ErrorCode::E2610)
                .expect("mixed async body must violate either contract");
            assert!(
                error
                    .labels
                    .iter()
                    .any(|l| l.message == format!("root operation `{root}`")),
                "{error:?}"
            );
            let body = if reverse {
                "ch.recv(); c.get();"
            } else {
                "c.get(); ch.recv();"
            };
            let root = if contract == "no_suspend" {
                "Channel.recv"
            } else {
                root
            };
            for transitive in [false, true] {
                let source = if transitive {
                    format!(
                        "fn leaf(c: BlockingCell<i64>, ch: Channel<i64>) {{ {body} }} fn middle(c: BlockingCell<i64>, ch: Channel<i64>) {{ leaf(c, ch); }} @effects({contract}) fn f(c: BlockingCell<i64>, ch: Channel<i64>) {{ middle(c, ch); }}"
                    )
                } else {
                    format!(
                        "@effects({contract}) fn f(c: BlockingCell<i64>, ch: Channel<i64>) {{ {body} }}"
                    )
                };
                let errors = check_source(&source);
                let error = errors
                    .iter()
                    .find(|d| d.code == ErrorCode::E2610)
                    .expect("mixed sync body must violate either contract");
                assert!(
                    error
                        .labels
                        .iter()
                        .any(|l| l.message == format!("root operation `{root}`")),
                    "{error:?}"
                );
                if transitive {
                    assert!(
                        error
                            .notes
                            .iter()
                            .any(|n| n.contains("f -> middle -> leaf")),
                        "{error:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn effect_contract_perspectives() {
    let cases = [
        (
            "pure method",
            "class C { @effects(no_wait) pub fn f(self) -> i64 { return 1; } }",
            false,
        ),
        (
            "async method body",
            "class C { @effects(no_wait) pub fn f(self) { sleep(1); } }",
            true,
        ),
        (
            "async method creation",
            "class C { pub fn f(self) { sleep(1); } } @effects(no_wait) fn task(c: C) { spawn c.f(); }",
            false,
        ),
        (
            "pure interface default",
            "interface I { @effects(no_wait) fn f(self) -> i64 { return 1; } }",
            false,
        ),
        (
            "generic helper wait",
            "fn a<T>(x: T, c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn f<T>(x: T, c: BlockingCell<i64>) { a(x, c); }",
            true,
        ),
        (
            "pure",
            "@effects(no_wait) fn f() -> i64 { return 1; }",
            false,
        ),
        (
            "allocation",
            "@effects(no_wait) fn f() { let a = [1, 2]; }",
            false,
        ),
        ("await", "@effects(no_wait) fn f() { sleep(1); }", true),
        ("suspend", "@effects(no_suspend) fn f() { sleep(1); }", true),
        (
            "block allows await",
            "@effects(no_block) fn f() { sleep(1); }",
            false,
        ),
        (
            "channel",
            "@effects(no_wait) fn f(c: Channel<i64>) { c.recv(); }",
            true,
        ),
        (
            "channel suspend",
            "@effects(no_suspend) fn f(c: Channel<i64>) { c.recv(); }",
            true,
        ),
        (
            "cell",
            "@effects(no_wait) fn f(c: BlockingCell<i64>) { c.get(); }",
            true,
        ),
        (
            "block cell",
            "@effects(no_block) fn f(c: BlockingCell<i64>) { c.get(); }",
            true,
        ),
        (
            "suspend allows cell",
            "@effects(no_suspend) fn f(c: BlockingCell<i64>) { c.get(); }",
            false,
        ),
        (
            "task creation",
            "fn child() { sleep(1); } @effects(no_wait) fn f() { spawn child(); }",
            false,
        ),
        (
            "async body",
            "@effects(no_wait) fn child() { sleep(1); } fn f() { spawn child(); }",
            true,
        ),
        (
            "two helpers",
            "fn a(c: BlockingCell<i64>) { c.get(); } fn b(c: BlockingCell<i64>) { a(c); } @effects(no_wait) fn f(c: BlockingCell<i64>) { b(c); }",
            true,
        ),
        (
            "recursive wait",
            "fn a(c: BlockingCell<i64>) { b(c); c.get(); } fn b(c: BlockingCell<i64>) { a(c); } @effects(no_wait) fn f(c: BlockingCell<i64>) { b(c); }",
            true,
        ),
        (
            "recursive pure",
            "fn a() { b(); } fn b() { a(); } @effects(no_wait) fn f() { a(); }",
            false,
        ),
        (
            "class method",
            "class C { @effects(no_wait) pub fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            true,
        ),
        (
            "static method",
            "class C { @effects(no_wait) pub static fn f(c: BlockingCell<i64>) { c.get(); } }",
            true,
        ),
        (
            "interface signature",
            "interface I { @effects(no_wait) fn f(self); }",
            false,
        ),
        (
            "interface default",
            "interface I { @effects(no_wait) fn f(self, c: BlockingCell<i64>) { c.get(); } }",
            true,
        ),
        (
            "multiple contracts",
            "@effects(no_block, no_suspend) fn f(c: BlockingCell<i64>) { c.get(); }",
            true,
        ),
        (
            "repeated attributes",
            "@effects(no_suspend) @effects(no_block) fn f(c: BlockingCell<i64>) { c.get(); }",
            true,
        ),
        (
            "unannotated",
            "fn f(c: BlockingCell<i64>) { c.get(); }",
            false,
        ),
        (
            "generic pure",
            "@effects(no_wait) fn f<T>(x: T) -> T { return x; }",
            false,
        ),
        (
            "generic wait",
            "@effects(no_wait) fn f<T>(x: T, c: BlockingCell<i64>) { c.get(); }",
            true,
        ),
    ];
    for (label, source, violation) in cases {
        let diagnostics = check_source(source);
        assert_eq!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E2610),
            violation,
            "{label}: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.severity != Severity::Error || d.code == ErrorCode::E2610),
            "{label}: {diagnostics:?}"
        );
    }
}

#[test]
fn effect_contract_chain_is_deterministic_and_located() {
    let source = "fn a(c: BlockingCell<i64>) { c.get(); } fn b(c: BlockingCell<i64>) { a(c); } @effects(no_wait) fn f(c: BlockingCell<i64>) { b(c); }";
    let first = check_source(source);
    let diagnostic = first.iter().find(|d| d.code == ErrorCode::E2610).unwrap();
    assert!(
            diagnostic
                .notes
                .iter()
                .any(|n| n.contains("compiler-proven")
                    && n.contains("f -> b -> a -> BlockingCell.get")),
            "{diagnostic:?}"
        );
    assert_eq!(diagnostic.labels.len(), 4);
    for _ in 0..8 {
        assert_eq!(format!("{first:?}"), format!("{:?}", check_source(source)));
    }
}

#[test]
fn effect_contract_declaration_storage_roundtrips() {
    let source = "@effects(no_wait) pub fn f<T>(x: T) -> T { return x; } class C { @effects(no_block) pub fn m(self) {} } interface I { @effects(no_suspend) fn m(self); }";
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let decoded: Program = serde_json::from_slice(&serde_json::to_vec(&program).unwrap()).unwrap();
    let contracts: Vec<_> = decoded
        .items
        .iter()
        .map(|item| match item {
            Item::Function(f) => &f.effect_contracts,
            Item::Class(c) => &c.methods[0].effect_contracts,
            Item::Interface(i) => &i.methods[0].effect_contracts,
            _ => unreachable!(),
        })
        .collect();
    for (contracts, expected) in contracts.iter().zip([
        EffectContractKind::NoWait,
        EffectContractKind::NoBlock,
        EffectContractKind::NoSuspend,
    ]) {
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].kind, expected);
        assert!(source[contracts[0].span.start..contracts[0].span.end].contains(expected.name()));
    }
}

#[test]
fn effect_contract_invalid_syntax_is_rejected() {
    for source in [
        "@effects(unknown) fn f() {}",
        "@other(no_wait) fn f() {}",
        "@effects() fn f() {}",
        "@effects(no_wait) class C {}",
        "class C { @effects(no_wait) x: i64; }",
        "fn f(x: @effects(no_wait) fn()) {}",
    ] {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (_, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(!errors.is_empty(), "{source}");
    }
}
#[test]
fn effect_contract_path_work_scales_with_nodes_and_edges() {
    use crate::compiler_db::effects::{LockEffectCause, LockEffectKind, LockEffectWitness};
    use crate::semantic::{call_graph::CallSites, effects::EffectProblem};
    for shape in ["chain", "fanout", "cycle", "many-roots"] {
        for n in [32, 128, 512, 2048] {
            let ids: Vec<_> = (0..n)
                .map(|i| FunctionId::free(format!("f{i:05}")))
                .collect();
            let mut graph = CallGraph::default();
            let mut problem = EffectProblem::new();
            for i in 0..n {
                problem = problem.body(ids[i]);
                let target = match shape {
                    "fanout" => (i > 0).then_some(ids[0]),
                    "cycle" => Some(ids[(i + 1) % n]),
                    _ => (i > 0).then(|| ids[i - 1]),
                };
                graph.merge(
                    ids[i],
                    CallSites {
                        targets: target.into_iter().collect(),
                        ..Default::default()
                    },
                );
                if i == 0 || shape == "many-roots" {
                    problem = problem.seed(
                        ids[i],
                        RuntimeEffects::MAY_BLOCK,
                        Some(EffectWitness::Lock(LockEffectWitness {
                            owner: ids[i],
                            cause: LockEffectCause {
                                is_conservative: false,
                                span: Span::dummy(),
                                operation: "BlockingCell.get".into(),
                                kind: LockEffectKind::Block,
                                lock: None,
                            },
                        })),
                    );
                }
            }
            let facts = problem.solve(&graph);
            PATH_WORK.with(|count| count.set(0));
            let paths = witness_paths(&graph, &facts, RuntimeEffects::MAY_BLOCK);
            let work = PATH_WORK.with(|count| count.get());
            let edges = graph.iter().map(|(_, s)| s.targets.len()).sum::<usize>();
            assert!(work <= 2 * n + 2 * edges, "{shape}: {n} {edges} {work}");
            assert_eq!(paths.len(), n - 1);
            println!(
                "effect-path-work shape={shape} nodes={n} edges={edges} visits={work} next_hops={}",
                paths.len()
            );
        }
    }
}

/// The parameterized summary is built once per body and instantiated once
/// per call: evaluation work grows linearly with the number of callers of
/// one higher-order function and with the depth of a forwarding chain.
#[test]
fn higher_order_summary_work_scales_linearly() {
    fn fanout(n: usize) -> String {
        let mut s = String::from("fn apply(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); }\n");
        let mut calls = String::new();
        for i in 0..n {
            s.push_str(&format!(
                "@effects(no_io) fn c{i}(x: i64) -> i64 {{ return apply(|v: i64| v + {i}, x); }}\n"
            ));
            calls.push_str(&format!("println(c{i}(1)); "));
        }
        s.push_str(&format!(
            "fn loud(x: i64) -> i64 {{ return apply(|v: i64| {{ println(v); return v; }}, x); }}\n\
             fn main() {{ {calls}println(loud(1)); }}\n"
        ));
        s
    }
    fn depth(n: usize, io: bool, reversed: bool) -> String {
        let mut s = String::from("fn h0(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); }\n");
        let indices: Vec<_> = if reversed {
            (1..n).rev().collect()
        } else {
            (1..n).collect()
        };
        for i in indices {
            s.push_str(&format!(
                "fn h{i}(f: fn(i64) -> i64, x: i64) -> i64 {{ return h{}(f, x); }}\n",
                i - 1
            ));
        }
        let lambda = if io {
            "|v: i64| { println(v); return v; }"
        } else {
            "|v: i64| v + 1"
        };
        s.push_str(&format!(
            "@effects(no_io) fn root(x: i64) -> i64 {{ return h{}({lambda}, x); }}\n\
             fn main() {{ println(root(1)); }}\n",
            n - 1
        ));
        s
    }
    let work = |source: &str| {
        use crate::semantic::array_method_effects::returns::order::{
            CALLBACK_DEPENDENCY_WORK, CALLBACK_REPLAY_WORK,
        };
        CALLBACK_DEPENDENCY_WORK.set(0);
        CALLBACK_REPLAY_WORK.set(0);
        crate::semantic::param_effects::JUDGE_WORK.with(|w| w.set(0));
        crate::semantic::param_effects::JUDGE_STATE.with(|w| w.set(0));
        crate::semantic::param_effects::JUDGE_STAGE_WORK.with(|w| w.set(0));
        crate::semantic::param_effects::JUDGE_STAGE_STATE.with(|w| w.set(0));
        let errors: Vec<_> = super::super::check::check_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        let stage_work = crate::semantic::param_effects::JUDGE_STAGE_WORK.with(|w| w.get());
        let stage_state = crate::semantic::param_effects::JUDGE_STAGE_STATE.with(|w| w.get());
        let state = crate::semantic::param_effects::JUDGE_STATE.with(|w| w.get()) + stage_state;
        println!(
            "higher-order-owner-stages work={stage_work} entries={stage_state} dependencies={} replay={}",
            CALLBACK_DEPENDENCY_WORK.get(),
            CALLBACK_REPLAY_WORK.get()
        );
        assert!(
            state <= source.len(),
            "retained entries {state} exceed source bytes {}",
            source.len()
        );
        println!(
            "higher-order-summary-state entries={state} source_bytes={}",
            source.len()
        );
        (
            crate::semantic::param_effects::JUDGE_WORK.with(|w| w.get())
                + stage_work
                + CALLBACK_DEPENDENCY_WORK.get()
                + CALLBACK_REPLAY_WORK.get(),
            errors,
        )
    };
    for shape in [
        "fanout",
        "depth",
        "depth-io",
        "depth-reversed",
        "depth-reversed-io",
    ] {
        let mut previous: Option<(usize, usize)> = None;
        for n in [8usize, 32, 128, 512] {
            let source = match shape {
                "fanout" => fanout(n),
                "depth" => depth(n, false, false),
                "depth-io" => depth(n, true, false),
                "depth-reversed" => depth(n, false, true),
                _ => depth(n, true, true),
            };
            let (w, errors) = work(&source);
            if shape.ends_with("-io") {
                assert_eq!(errors.len(), 1, "{shape} {n}: {errors:?}");
                assert!(
                    errors[0].message.contains("violated by `root`"),
                    "{errors:?}"
                );
            } else {
                assert!(errors.is_empty(), "{shape} {n}: {errors:?}");
            }
            assert!(w > 0, "{shape} {n}");
            if let Some((pn, pw)) = previous {
                // 4x the input may cost at most 4x the work plus a constant.
                assert!(w <= pw * (n / pn) + 256, "{shape}: {pn}->{pw} {n}->{w}");
            }
            println!("higher-order-summary-work shape={shape} n={n} work={w}");
            previous = Some((n, w));
        }
    }
}

fn captured_return_scaling(n: usize) {
    use crate::semantic::array_method_effects::returns::order::{
        CALLBACK_DEPENDENCY_WORK, CALLBACK_WATCH_STATE, CALLBACK_WATCH_WORK,
        CLOSED_INPUT_DELIVERIES, CLOSED_INPUT_FACTS, CLOSED_INPUT_STATE,
    };
    use crate::semantic::param_effects::{
        JUDGE_CACHE_STATE, JUDGE_STAGE_STATE, JUDGE_STAGE_WORK, JUDGE_WORK,
    };
    let parameters = (0..n)
        .map(|i| format!("q{i}: fn(i64) -> i64"))
        .collect::<Vec<_>>()
        .join(", ");
    let arguments = (0..n)
        .map(|i| format!("q{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let pures = vec!["pure"; n].join(", ");
    let mut source = format!(
        "fn pure(x: i64) -> i64 {{ return x + 1; }}\nfn pick({parameters}, i: i64) -> fn(i64) -> i64 {{\n"
    );
    for i in 0..n - 1 {
        source.push_str(&format!("if i == {i} {{ return q{i}; }}\n"));
    }
    source.push_str(&format!(
        "return q{}; }}\nfn capture({parameters}) -> fn(i64) -> i64 {{\n",
        n - 1
    ));
    for i in 0..n {
        source.push_str(&format!("let m{i} = pick({arguments}, {i});\n"));
    }
    let calls = (0..n)
        .map(|i| format!("m{i}(x)"))
        .collect::<Vec<_>>()
        .join(" + ");
    source.push_str(&format!("return |x: i64| {calls}; }}\n"));
    for i in 0..n {
        source.push_str(&format!("@effects(no_io) fn caller{i}(x: i64) -> i64 {{ let r = capture({pures}); return r(x); }}\n"));
    }
    let mut negative_arguments = vec!["pure"; n];
    negative_arguments[n - 1] = "loud";
    source.push_str(&format!("fn loud(x: i64) -> i64 {{ println(x); return x; }}\n@effects(no_io) fn bad(x: i64) -> i64 {{ let r = capture({}); return r(x); }}\n", negative_arguments.join(", ")));
    source.push_str("fn main() { println(caller0(1) + bad(1)); }\n");
    JUDGE_WORK.with(|c| c.set(0));
    JUDGE_STAGE_WORK.with(|c| c.set(0));
    JUDGE_STAGE_STATE.with(|c| c.set(0));
    JUDGE_CACHE_STATE.with(|c| c.set(0));
    crate::semantic::array_method_effects::storage::WORK.set(Default::default());
    CLOSED_INPUT_FACTS.set(0);
    CLOSED_INPUT_DELIVERIES.set(0);
    CLOSED_INPUT_STATE.set(0);
    CALLBACK_DEPENDENCY_WORK.set(0);
    CALLBACK_WATCH_WORK.set(0);
    CALLBACK_WATCH_STATE.set(0);
    let errors: Vec<_> = super::super::check::check_source(&source)
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "n={n}: {errors:?}");
    assert!(
        errors[0].message.contains("cannot be proven"),
        "n={n}: {errors:?}"
    );
    let body_work = JUDGE_WORK.with(|c| c.get());
    let stage_work = JUDGE_STAGE_WORK.with(|c| c.get());
    let state = JUDGE_STAGE_STATE.with(|c| c.get());
    let cache_state = JUDGE_CACHE_STATE.get();
    let storage = crate::semantic::array_method_effects::storage::WORK.get();
    let input_facts = CLOSED_INPUT_FACTS.get();
    let input_deliveries = CLOSED_INPUT_DELIVERIES.get();
    let input_state = CLOSED_INPUT_STATE.get();
    println!(
        "capture storage {storage:?}; closed inputs facts={input_facts} deliveries={input_deliveries} state={input_state}; dependency work={} watch={} watcher state={}",
        CALLBACK_DEPENDENCY_WORK.get(),
        CALLBACK_WATCH_WORK.get(),
        CALLBACK_WATCH_STATE.get()
    );
    // Repeated references to a named declaration must not multiply facts by
    // the number of callers. The written argument lists already cost N².
    assert!(
        input_facts <= 32 * n * n + 256,
        "n={n}: facts={input_facts}"
    );
    assert!(
        input_deliveries <= 32 * n * n + 256,
        "n={n}: deliveries={input_deliveries}"
    );
    assert!(
        input_state <= 64 * n * n + 256,
        "n={n}: input state={input_state}"
    );
    assert!(
        storage.peak <= 64 * n * n + 256,
        "n={n}: storage={storage:?}"
    );
    assert!(
        storage.links <= 256 * n * n + 1024,
        "n={n}: storage links={}",
        storage.links
    );
    assert!(
        storage.attempts <= 256 * n * n + 1024,
        "n={n}: storage attempts={}",
        storage.attempts
    );
    assert!(
        CALLBACK_DEPENDENCY_WORK.get() <= 64 * n * n + 4096,
        "n={n}: callback dependency work={}",
        CALLBACK_DEPENDENCY_WORK.get()
    );
    assert!(
        CALLBACK_WATCH_STATE.get() <= 32 * n * n + 1024,
        "n={n}: retained callback watcher state={}",
        CALLBACK_WATCH_STATE.get()
    );
    println!(
        "production-capcompose n={n} body_work={body_work} stage_work={stage_work} stage_entries={state} cache_entries={cache_state} source_bytes={}",
        source.len()
    );
    // N captured unions and N call sites each contain N input arguments.
    // Shared residual tables must not instantiate N captures at every site.
    assert!(
        stage_work <= 64 * n * n + 256,
        "n={n}: stage_work={stage_work}"
    );
    assert!(state <= 64 * n * n + 256, "n={n}: stage_entries={state}");
    assert!(
        state + cache_state <= 64 * n * n + 256,
        "n={n}: stage_entries={state} cache_entries={cache_state}"
    );
    if n == 8 {
        use crate::semantic::array_method_effects::returns::order::CALLBACK_REUSE_DISABLED;
        let prior = CALLBACK_REUSE_DISABLED.replace(true);
        let reference: Vec<_> = super::super::check::check_source(&source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        CALLBACK_REUSE_DISABLED.set(prior);
        assert_eq!(
            errors
                .iter()
                .map(|d| (&d.code, &d.message))
                .collect::<Vec<_>>(),
            reference
                .iter()
                .map(|d| (&d.code, &d.message))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn higher_order_return_capture_scaling_8() {
    captured_return_scaling(8);
}
#[test]
fn higher_order_return_capture_scaling_32() {
    captured_return_scaling(32);
}
#[test]
fn higher_order_return_capture_scaling_128() {
    captured_return_scaling(128);
}
#[test]
fn higher_order_return_capture_scaling_512() {
    captured_return_scaling(512);
}

#[test]
fn shared_pure_return_plans_match_original_effect_and_capture_checks() {
    use crate::semantic::array_method_effects::returns::order::CALLBACK_REUSE_DISABLED;
    use crate::semantic::array_method_effects::returns::order::pure_returns::DISABLED;
    struct Restore(bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            DISABLED.set(self.0);
            CALLBACK_REUSE_DISABLED.set(self.1);
        }
    }
    let check = |source: &str, disabled| {
        let _restore = Restore(
            DISABLED.replace(disabled),
            CALLBACK_REUSE_DISABLED.replace(false),
        );
        let mut errors: Vec<_> = super::super::check::check_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| format!("{:?}:{}", d.code, d.message))
            .collect();
        errors.sort();
        CALLBACK_REUSE_DISABLED.set(true);
        let mut reference: Vec<_> = super::super::check::check_source(source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| format!("{:?}:{}", d.code, d.message))
            .collect();
        reference.sort();
        assert_eq!(errors, reference, "callback dependency reuse: {source}");
        errors
    };
    for bad in [false, true] {
        for arguments in [
            "pure, other",
            "other, pure",
            "first, other",
            "first, captured",
        ] {
            for (before, after) in [
                ("", ""),
                ("let mut scratch=0; scratch=1;", "scratch=2;"),
                ("if k < 0 { panic(\"before\"); }", ""),
                ("", "if k < 0 { panic(\"after\"); }"),
                ("defer { let recovered = recover(); }", ""),
            ] {
                let other = if bad { "loud" } else { "pure" };
                let captured = if bad {
                    "|x:i64| { println(k); x+k }"
                } else {
                    "|x:i64| x+k"
                };
                let source = format!(
                    "fn pure(x:i64)->i64{{x+1}} fn loud(x:i64)->i64{{println(x);x}} \
                     fn choose(a:fn(i64)->i64,b:fn(i64)->i64,k:i64)->fn(i64)->i64{{if k==0{{return a;}}return b;}} \
                     @effects(no_io) fn checked(k:i64)->i64{{let mut answer=0;{{let first=pure;let other={other};let captured={captured};{before}let a=choose({arguments},k);let b=choose({arguments},k+1);{after}answer=a(1)+b(2);}}answer}} \
                     fn main(){{println(checked(1));}}"
                );
                let actual = check(&source, false);
                assert_eq!(actual, check(&source, true), "{source}");
                if bad {
                    assert!(
                        actual.iter().any(|s| s.contains("E2610")),
                        "{source}: {actual:?}"
                    );
                } else {
                    assert!(actual.is_empty(), "{source}: {actual:?}");
                }
            }
        }
    }
    for (arguments, bad) in [("b,b", false), ("a,b", true), ("b,a", true), ("b,c", false)] {
        for (before, after) in [
            ("", ""),
            ("b[0]=2;", "b[0]=3;"),
            ("if k<0 {panic(\"before\");}", ""),
            ("", "if k<0 {panic(\"after\");}"),
            ("defer {let recovered=recover();}", ""),
        ] {
            let source = format!(
                "fn choose(a:Array<i64>,b:Array<i64>,k:i64)->Array<i64>{{if k==0{{return a;}}return b;}} fn checked(a:Array<i64>,k:i64){{let b=[0];let c=[1];{before}let x=choose({arguments},k);let y=choose(b,b,k+1);{after}x[0]=1;y[0]=4;}}"
            );
            let actual = check(&source, false);
            assert_eq!(actual, check(&source, true), "{source}");
            if bad {
                assert!(
                    actual.iter().any(|s| s.contains("E0301")),
                    "{source}: {actual:?}"
                );
            } else {
                assert!(actual.is_empty(), "{source}: {actual:?}");
            }
        }
    }
}

#[test]
fn higher_order_recursive_return_controls() {
    let mut previous: Option<(usize, usize, usize)> = None;
    for n in [8, 32, 128, 512] {
        let mut source = String::new();
        for i in 0..n {
            source.push_str(&format!("fn b{i}(f: fn(i64) -> i64, g: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 {{ if n == 0 {{ return |x: i64| f(x) + {i}; }} return b{}(g, f, n - 1); }}\n", (i + 1) % n));
        }
        source.push_str("fn pure(x: i64) -> i64 { return x + 1; }\nfn io(x: i64) -> i64 { println(x); return x; }\n@effects(no_io) fn clean(x: i64) -> i64 { let r = b0(pure, pure, 3); return r(x); }\n@effects(no_io) fn bad(x: i64) -> i64 { let r = b0(pure, io, 3); return r(x); }\nfn main() { println(clean(1) + bad(1)); }\n");
        crate::semantic::param_effects::JUDGE_STAGE_WORK.with(|c| c.set(0));
        crate::semantic::param_effects::JUDGE_STAGE_STATE.with(|c| c.set(0));
        let errors: Vec<_> = super::super::check::check_source(&source)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "n={n}: {errors:?}");
        assert!(
            errors[0].message.contains("cannot be proven"),
            "n={n}: {errors:?}"
        );
        let work = crate::semantic::param_effects::JUDGE_STAGE_WORK.with(|c| c.get());
        let state = crate::semantic::param_effects::JUDGE_STAGE_STATE.with(|c| c.get());
        println!("production-recret n={n} stage_work={work} stage_entries={state}");
        if let Some((size, old_work, old_state)) = previous {
            assert!(
                work <= old_work * (n / size) + 256,
                "recursive stage work: {size}->{old_work}, {n}->{work}"
            );
            assert!(
                state <= old_state * (n / size) + 256,
                "recursive stage entries: {size}->{old_state}, {n}->{state}"
            );
        }
        previous = Some((n, work, state));
    }
}

#[test]
fn parameterized_evaluation_cache_reuses_and_isolates_revisions() {
    use crate::compiler_db::effects::EffectQueries;
    use crate::semantic::param_effects::JUDGE_WORK;
    use std::rc::Rc;
    let unit = crate::module::ModuleId(0);
    let parse = |source: &str| {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    };
    let run = |queries: Rc<EffectQueries>, program: &crate::parser::ast::Program| {
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        JUDGE_WORK.set(0);
        checker.check_program(program);
        (checker.errors, JUDGE_WORK.get())
    };
    let clean = "fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) } @effects(no_io) fn clean(x: i64) -> i64 { apply(|v| { v + 1 }, x) } fn main() { println(clean(1)); }";
    let loud = clean.replace("|v| { v + 1 }", "|v| { println(v); v + 1 }");
    let clean = parse(clean);
    let loud = parse(&loud);
    let accepted = Rc::new(EffectQueries::default());
    let (errors, cold) = run(Rc::clone(&accepted), &clean);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(accepted.param_evaluation(unit).is_some());
    let accepted_cache = accepted.param_evaluation(unit).unwrap();
    let candidate = Rc::new(EffectQueries::region(&accepted));
    let (errors, warm) = run(Rc::clone(&candidate), &clean);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warm < cold, "warm={warm} cold={cold}");
    let edited = Rc::new(EffectQueries::default());
    edited.reuse_from(&candidate);
    assert!(edited.param_evaluation(unit).is_some());
    let (errors, _) = run(Rc::clone(&edited), &loud);
    assert!(
        errors.iter().any(|error| error.code == ErrorCode::E2610),
        "{errors:?}"
    );
    assert!(std::sync::Arc::ptr_eq(
        &accepted_cache,
        &accepted.param_evaluation(unit).unwrap()
    ));
    let restored = Rc::new(EffectQueries::default());
    restored.reuse_from(&edited);
    assert!(restored.param_evaluation(unit).is_some());
    let (errors, _) = run(Rc::clone(&restored), &clean);
    assert!(errors.is_empty(), "{errors:?}");
    let isolated = accepted.source_precheck();
    assert!(isolated.param_evaluation(unit).is_none());
    restored.retain_units(&std::collections::HashSet::new());
    assert!(restored.param_evaluations.borrow().is_empty());
}

#[test]
fn parameterized_evaluation_cache_reuses_indexed_expression_lambdas() {
    use crate::compiler_db::{body::BodyQueries, effects::EffectQueries, ids::BodyIndex};
    use crate::semantic::param_effects::{JUDGE_CACHE_STATE, JUDGE_STAGE_WORK, JUDGE_WORK};
    use std::rc::Rc;
    let source = "fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) } @effects(no_io) fn clean(x: i64) -> i64 { apply(|v| v + 1, x) } fn main() { println(clean(1)); }";
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let unit = crate::module::UnitId::ENTRY;
    let artifacts = crate::module::artifacts::UnitArtifacts::new().unwrap();
    let mut index = BodyIndex::default();
    index.register_program(&program);
    index.register_unit(&mut program, unit);
    let bodies = Rc::new(BodyQueries::new(
        Rc::clone(&artifacts.store),
        Rc::new(index),
    ));
    let run = |effects: Rc<EffectQueries>| {
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(effects, unit);
        checker.set_body_queries(Rc::clone(&bodies));
        JUDGE_WORK.set(0);
        JUDGE_STAGE_WORK.set(0);
        JUDGE_CACHE_STATE.set(0);
        checker.check_program(&program);
        checker.finish_body_queries().unwrap();
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        (
            JUDGE_WORK.get(),
            JUDGE_STAGE_WORK.get(),
            JUDGE_CACHE_STATE.get(),
        )
    };
    let accepted = Rc::new(EffectQueries::default());
    let cold = run(Rc::clone(&accepted));
    let previous = accepted.param_evaluation(unit).expect("cold evaluation");
    let candidate = Rc::new(EffectQueries::region(&accepted));
    let warm = run(Rc::clone(&candidate));
    assert!(warm.0 < cold.0, "warm={warm:?} cold={cold:?}");
    assert!(
        warm.1 < cold.1,
        "warm stage work includes earlier evaluations: warm={warm:?} cold={cold:?}"
    );
    assert!(cold.2 > 0);
    assert_eq!(warm.2, cold.2, "unchanged cache retains the same payloads");
    assert_eq!(
        run(Rc::clone(&candidate)),
        warm,
        "warm work must not accumulate across queries"
    );
    assert!(std::sync::Arc::ptr_eq(
        &previous,
        &candidate.param_evaluation(unit).unwrap()
    ));
    assert!(std::sync::Arc::ptr_eq(
        &previous,
        &accepted.param_evaluation(unit).unwrap()
    ));
}

#[test]
fn parameterized_evaluation_cache_reuses_relocated_named_bodies() {
    use crate::compiler_db::effects::EffectQueries;
    use crate::semantic::param_effects::JUDGE_WORK;
    use std::rc::Rc;
    let source = "fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) } fn pure(x: i64) -> i64 { x + 1 } @effects(no_io) fn clean(x: i64) -> i64 { apply(pure, x) } fn main() { println(clean(1)); }";
    let run = |queries: Rc<EffectQueries>, source: &str| {
        let tokens = crate::lexer::Lexer::new(source).tokenize().expect("tokens");
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, crate::module::UnitId::ENTRY);
        JUDGE_WORK.set(0);
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        JUDGE_WORK.get()
    };
    let accepted = Rc::new(EffectQueries::default());
    let cold = run(Rc::clone(&accepted), source);
    let cache = accepted
        .param_evaluation(crate::module::UnitId::ENTRY)
        .expect("cache");
    let candidate = Rc::new(EffectQueries::region(&accepted));
    let warm = run(Rc::clone(&candidate), &format!("\n\n{source}"));
    assert!(warm < cold, "warm={warm} cold={cold}");
    assert!(std::sync::Arc::ptr_eq(
        &cache,
        &candidate
            .param_evaluation(crate::module::UnitId::ENTRY)
            .expect("reused cache")
    ));
}

#[test]
fn parameterized_recursive_return_cache_removes_and_restores_io() {
    use crate::compiler_db::effects::EffectQueries;
    use std::rc::Rc;
    let unit = crate::module::ModuleId(0);
    let source = "fn leaf(x: i64) -> i64 { println(x); return x; } fn left(f: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { if n == 0 { return |x: i64| f(x); } return right(f, n - 1); } fn right(f: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { return left(f, n); } @effects(no_io) fn clean(x: i64) -> i64 { let r = left(leaf, 2); return r(x); } fn main() { println(clean(1)); }";
    let quiet = source.replace("println(x);", "");
    let run = |queries: Rc<EffectQueries>, text: &str| {
        let tokens = crate::lexer::Lexer::new(text).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        checker.check_program(&program);
        checker.errors
    };
    let cold_quiet = run(Rc::new(EffectQueries::default()), &quiet);
    assert!(cold_quiet.is_empty(), "cold quiet: {cold_quiet:?}");
    let accepted = Rc::new(EffectQueries::default());
    let errors = run(Rc::clone(&accepted), source);
    assert!(
        errors.iter().any(|e| e.code == ErrorCode::E2610),
        "{errors:?}"
    );
    let original = accepted.param_evaluation(unit).unwrap();
    let mut previous = Rc::clone(&accepted);
    for text in [&quiet[..], source, &quiet[..]] {
        let candidate = Rc::new(EffectQueries::default());
        candidate.reuse_from(&previous);
        assert!(candidate.param_evaluation(unit).is_some());
        let errors = run(Rc::clone(&candidate), text);
        if text == source {
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2610),
                "{errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{errors:?}");
        }
        previous = candidate;
        assert!(std::sync::Arc::ptr_eq(
            &original,
            &accepted.param_evaluation(unit).unwrap()
        ));
    }
}

#[test]
fn parameterized_mixed_edit_stops_at_unchanged_answers() {
    use crate::compiler_db::effects::EffectQueries;
    use crate::semantic::param_effects::EDIT_BODY_VISITS;
    use std::rc::Rc;
    let unit = crate::module::UnitId::ENTRY;
    let source = "fn pure(x: i64) -> i64 { x } fn noisy(x: i64) -> i64 { println(x); x } fn choose(f: fn(i64) -> i64) -> fn(i64) -> i64 { return f; } fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) } @effects(no_io) fn clean(x: i64) -> i64 { apply(choose(pure), x) } fn unrelated(x: i64) -> i64 { apply(pure, x) } fn main() { println(clean(1) + unrelated(1)); }";
    let run = |queries: Rc<EffectQueries>, source: &str| {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        EDIT_BODY_VISITS.with(|v| v.borrow_mut().clear());
        checker.check_program(&program);
        (
            checker.errors,
            EDIT_BODY_VISITS.with(|v| v.borrow().clone()),
        )
    };
    let accepted = Rc::new(EffectQueries::default());
    assert!(run(Rc::clone(&accepted), source).0.is_empty());
    let changed = source.replace("return f;", "pure(1); return f;");
    let candidate = Rc::new(EffectQueries::default());
    candidate.reuse_from(&accepted);
    let (errors, visits) = run(candidate, &changed);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        !visits.is_empty(),
        "edited body must use the incremental solver"
    );
    assert!(!visits.contains_key("unrelated"), "{visits:?}");
    let candidate = Rc::new(EffectQueries::default());
    candidate.reuse_from(&accepted);
    let changed = source.replace("return f;", "return noisy;");
    assert!(
        run(Rc::new(EffectQueries::default()), &changed)
            .0
            .iter()
            .any(|e| e.code == ErrorCode::E2610),
        "cold IO control"
    );
    let (errors, visits) = run(candidate, &changed);
    assert!(
        errors.iter().any(|e| e.code == ErrorCode::E2610),
        "{errors:?}; visits={visits:?}"
    );
    assert!(!visits.is_empty());
    assert!(!visits.contains_key("unrelated"), "{visits:?}");
}

#[test]
fn parameterized_mixed_revision_cycles_match_cold_evaluation() {
    use crate::compiler_db::effects::EffectQueries;
    use crate::semantic::param_effects::{EDIT_BODY_VISITS, EDIT_NODE_RESETS};
    use std::rc::Rc;
    let unit = crate::module::UnitId::ENTRY;
    let base = "fn pure(x: i64) -> i64 { x } fn noisy(x: i64) -> i64 { println(x); x } fn left(f: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { if n == 0 { return f; } return right(f, n - 1); } fn right(f: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { return left(f, n); } fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) } @effects(no_io) fn clean(x: i64) -> i64 { let r = left(pure, 2); return apply(r, x); } fn unrelated(x: i64) -> i64 { return apply(pure, x); } fn main() { println(clean(1) + unrelated(1)); }";
    let run = |queries: Rc<EffectQueries>, source: &str| {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        EDIT_BODY_VISITS.with(|v| v.borrow_mut().clear());
        EDIT_NODE_RESETS.with(|v| v.borrow_mut().clear());
        checker.check_program(&program);
        let visits = EDIT_BODY_VISITS.with(|v| v.borrow().clone());
        EDIT_NODE_RESETS.with(|counts| {
            assert!(
                counts.borrow().values().all(|&count| count == 1),
                "{:?}",
                counts.borrow()
            );
        });
        (
            checker
                .errors
                .into_iter()
                .map(|error| error.code)
                .collect::<Vec<_>>(),
            visits,
        )
    };
    let accepted = Rc::new(EffectQueries::default());
    assert!(run(Rc::clone(&accepted), base).0.is_empty());
    let cache = accepted.param_evaluation(unit).unwrap();
    let noisy = base.replace("return f;", "return noisy;");
    let split = noisy.replace("return left(f, n);", "return pure;");
    let self_edge = base.replace("return right(f, n - 1);", "return left(f, n - 1);");
    let mut previous = Rc::clone(&accepted);
    for text in [&noisy[..], &split, base, &self_edge, &noisy, base] {
        let cold = run(Rc::new(EffectQueries::default()), text).0;
        let candidate = Rc::new(EffectQueries::default());
        candidate.reuse_from(&previous);
        let (errors, visits) = run(Rc::clone(&candidate), text);
        assert_eq!(errors, cold, "source={text}; visits={visits:?}");
        assert!(
            !visits.is_empty(),
            "semantic revision uses the mixed solver"
        );
        assert!(!visits.contains_key("unrelated"), "{visits:?}");
        assert!(std::sync::Arc::ptr_eq(
            &cache,
            &accepted.param_evaluation(unit).unwrap()
        ));
        previous = candidate;
    }
}

#[test]
fn parameterized_mixed_inventory_edits_match_cold_evaluation() {
    use crate::compiler_db::effects::EffectQueries;
    use crate::semantic::param_effects::{EDIT_BODY_VISITS, JUDGE_CACHE_STATE};
    use std::rc::Rc;
    let unit = crate::module::UnitId::ENTRY;
    let base = "fn pure(x: i64) -> i64 { x } fn choose() -> fn(i64) -> i64 { return pure; } @effects(no_io) fn clean(x: i64) -> i64 { let f = choose(); return f(x); } fn unrelated(x: i64) -> i64 { return pure(x); } fn main() { println(clean(1) + unrelated(1)); }";
    let named = format!(
        "{} fn fresh(x: i64) -> i64 {{ println(x); return x; }}",
        base.replace("return pure;", "return fresh;")
    );
    let closure = base.replace("return pure;", "return |x: i64| { println(x); return x; };");
    let run = |queries: Rc<EffectQueries>, source: &str| {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        EDIT_BODY_VISITS.with(|v| v.borrow_mut().clear());
        JUDGE_CACHE_STATE.set(0);
        checker.check_program(&program);
        (
            checker
                .errors
                .into_iter()
                .map(|error| error.code)
                .collect::<Vec<_>>(),
            EDIT_BODY_VISITS.with(|v| v.borrow().clone()),
            JUDGE_CACHE_STATE.get(),
        )
    };
    let mut previous = Rc::new(EffectQueries::default());
    assert!(run(Rc::clone(&previous), base).0.is_empty());
    for text in [&named[..], base, &closure, base, &named, &closure, base] {
        let (cold, _, cold_state) = run(Rc::new(EffectQueries::default()), text);
        let candidate = Rc::new(EffectQueries::default());
        candidate.reuse_from(&previous);
        let (errors, visits, state) = run(Rc::clone(&candidate), text);
        assert_eq!(errors, cold, "source={text}");
        assert!(!visits.is_empty(), "inventory edit used a cold solve");
        assert!(!visits.contains_key("unrelated"), "{visits:?}");
        assert!(
            state <= 3 * cold_state,
            "retained={state} cold={cold_state}"
        );
        previous = candidate;
    }
}

#[test]
fn parameterized_mixed_edit_work_tracks_affected_bodies() {
    use crate::compiler_db::effects::EffectQueries;
    use crate::semantic::param_effects::{EDIT_BODY_VISITS, JUDGE_CACHE_STATE, JUDGE_STAGE_WORK};
    use std::rc::Rc;
    let unit = crate::module::UnitId::ENTRY;
    let run = |queries: Rc<EffectQueries>, source: &str| {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        EDIT_BODY_VISITS.with(|v| v.borrow_mut().clear());
        JUDGE_STAGE_WORK.set(0);
        JUDGE_CACHE_STATE.set(0);
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        (
            EDIT_BODY_VISITS.with(|v| v.borrow().clone()),
            JUDGE_STAGE_WORK.get(),
            JUDGE_CACHE_STATE.get(),
        )
    };
    for shape in ["depth", "fanout", "unrelated"] {
        let mut previous_work = None;
        for size in [8, 32, 128, 512] {
            let mut source = String::from(
                "fn pure(x: i64) -> i64 { return x; } fn noisy(x: i64) -> i64 { println(x); return x; } fn choose(f: fn(i64) -> i64) -> fn(i64) -> i64 { return f; } fn main() {} ",
            );
            for i in 0..size {
                let callee = if shape == "depth" && i > 0 {
                    format!("wrapper_{}", i - 1)
                } else if shape == "unrelated" {
                    "pure".into()
                } else {
                    "choose".into()
                };
                if shape == "unrelated" {
                    source.push_str(&format!(
                        "fn wrapper_{i}(x: i64) -> i64 {{ return {callee}(x); }} "
                    ));
                } else {
                    source.push_str(&format!("fn wrapper_{i}(f: fn(i64) -> i64) -> fn(i64) -> i64 {{ return {callee}(f); }} "));
                }
            }
            let accepted = Rc::new(EffectQueries::default());
            let (_, _, cold_state) = run(Rc::clone(&accepted), &source);
            let candidate = Rc::new(EffectQueries::default());
            candidate.reuse_from(&accepted);
            let unchanged = source.replace("return f;", "pure(1); return f;");
            let (visits, _, _) = run(candidate, &unchanged);
            assert!(
                visits.len() == 1 && visits.values().sum::<usize>() <= 4,
                "{shape} {size}: {visits:?}"
            );
            let candidate = Rc::new(EffectQueries::default());
            candidate.reuse_from(&accepted);
            let edited = source.replace("return f;", "return noisy;");
            let (visits, work, state) = run(candidate, &edited);
            let bodies: usize = visits.values().sum();
            assert!(bodies <= 8 * size + 64, "{shape} {size}: bodies={bodies}");
            if shape == "unrelated" {
                assert_eq!(visits.len(), 1);
            }
            assert!(
                state <= 3 * cold_state,
                "{shape} {size}: state={state} cold={cold_state}"
            );
            if let Some(previous) = previous_work {
                assert!(
                    work <= 5 * previous + 256,
                    "{shape} {size}: work={work} previous={previous}"
                );
            }
            previous_work = Some(work);
            eprintln!(
                "mixed edit shape={shape} size={size} body_visits={bodies} stage_work={work} retained={state}"
            );
        }
    }
}

#[test]
fn parameterized_mixed_return_stage_edits_match_cold() {
    use crate::compiler_db::effects::EffectQueries;
    use std::rc::Rc;
    let unit = crate::module::UnitId::ENTRY;
    let run = |queries: Rc<EffectQueries>, source: &str| {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_effect_queries(queries, unit);
        checker.check_program(&program);
        checker
            .errors
            .into_iter()
            .map(|e| e.code)
            .collect::<Vec<_>>()
    };
    for (before, after) in [
        (
            r#"fn base(f: fn(i64) -> i64, g: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { return |x: i64| f(x); }
fn b(f: fn(i64) -> i64, g: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { if n == 0 { return |x: i64| f(x); } return b(g, f, n - 1); }
@effects(no_io)
fn user(x: i64) -> i64 { let r = b(|v: i64| v + 1, |v: i64| { println(v); return v; }, 3); return r(x); }
fn main() { println(user(1)); }
"#,
            r#"fn base(f: fn(i64) -> i64, g: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { return |x: i64| f(x); }
fn b(f: fn(i64) -> i64, g: fn(i64) -> i64, n: i64) -> fn(i64) -> i64 { if n == 0 { return |x: i64| f(x); } return base(f, g, n - 1); }
@effects(no_io)
fn user(x: i64) -> i64 { let r = b(|v: i64| v + 1, |v: i64| { println(v); return v; }, 3); return r(x); }
fn main() { println(user(1)); }
"#,
        ),
        (
            r#"fn mk(f: fn(i64) -> i64) -> fn(i64) -> fn(i64) -> i64 { return |a: i64| { return |x: i64| f(x + a); }; }
@effects(no_io)
fn user(x: i64) -> i64 { let r = mk(|v: i64| { println(v); return v; }); let q = r(1); return x; }
fn main() { println(user(1)); }
"#,
            r#"fn mk(f: fn(i64) -> i64) -> fn(i64) -> fn(i64) -> i64 { return |a: i64| { return |x: i64| f(x + a); }; }
@effects(no_io)
fn user(x: i64) -> i64 { let r = mk(|v: i64| { println(v); return v; }); let q = r(1); return q(x); }
fn main() { println(user(1)); }
"#,
        ),
    ] {
        let accepted = Rc::new(EffectQueries::default());
        run(Rc::clone(&accepted), before);
        let cold = run(Rc::new(EffectQueries::default()), after);
        let candidate = Rc::new(EffectQueries::default());
        candidate.reuse_from(&accepted);
        assert_eq!(run(candidate, after), cold);
    }
}

#[test]
fn immutable_callback_alias_depth_preserves_identity() {
    for depth in [8, 32, 64, 65, 128, 512] {
        for noisy in [false, true] {
            let mut source = String::from(
                "fn apply(f:fn(i64)->i64,x:i64)->i64 { f(x) } @effects(no_io) fn clean(x:i64)->i64 {",
            );
            source.push_str(if noisy {
                "let a0 = |v:i64| {println(v); v+1};"
            } else {
                "let a0 = |v:i64| v+1;"
            });
            for n in 1..depth {
                source.push_str(&format!("let a{n}=a{};", n - 1));
            }
            source.push_str(&format!("apply(a{},x) }} fn other(x:i64)->i64 {{ apply(|v:i64| {{println(v); v+2}},x) }} fn main() {{println(clean(1)+other(1));}}",depth-1));
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty());
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            let violations: Vec<_> = checker
                .errors
                .iter()
                .filter(|e| e.code == ErrorCode::E2610)
                .collect();
            assert_eq!(
                violations.len(),
                usize::from(noisy),
                "depth={depth} noisy={noisy}: {:?}",
                checker.errors
            );
        }
    }
}

#[test]
fn branching_callback_alias_depth_preserves_identity() {
    for depth in [8, 32, 64, 65, 128, 512] {
        for noisy in [false, true] {
            let mut source = String::from(
                "fn apply(f:fn(i64)->i64,x:i64)->i64 { f(x) } @effects(no_io) fn clean(x:i64)->i64 {",
            );
            source.push_str(if noisy {
                "let a0 = |v:i64| {println(v); v+1};"
            } else {
                "let a0 = |v:i64| v+1;"
            });
            for n in 1..depth {
                source.push_str(&format!("let a{n}=x > 0 ? a{} : a{};", n - 1, n - 1));
            }
            source.push_str(&format!("apply(a{},x) }} fn other(x:i64)->i64 {{ apply(|v:i64| {{println(v); v+2}},x) }} fn main() {{println(clean(1)+other(1));}}",depth-1));
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty());
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            let violations: Vec<_> = checker
                .errors
                .iter()
                .filter(|e| e.code == ErrorCode::E2610)
                .collect();
            assert_eq!(
                violations.len(),
                usize::from(noisy),
                "depth={depth} noisy={noisy}: {:?}",
                checker.errors
            );
        }
    }
}

#[test]
fn relative_io_contract_body_and_callback_controls() {
    for prefix in ["", "pub "] {
        for body in [
            "return f(x);",
            "let g = f; return g(x);",
            "return relay(f, x);",
            "let g = |v: i64| f(v); return g(x);",
        ] {
            for caller in [
                "",
                "apply(|v: i64| v, 1);",
                "apply(|v: i64| { println(v); return v; }, 1);",
            ] {
                let source = format!(
                    "fn relay(f: fn(i64)->i64, x:i64)->i64 {{ return f(x); }} @effects(no_io_except_callbacks) {prefix}fn apply(f:fn(i64)->i64,x:i64)->i64 {{ {body} }} fn main() {{ {caller} }}"
                );
                assert!(
                    contract_errors(&source).is_empty(),
                    "{source}: {:?}",
                    contract_errors(&source)
                );
                for own in [
                    format!("println(x); {body}"),
                    "let value = f(x); println(value); return value;".to_owned(),
                ] {
                    let bad = source.replace(body, &own);
                    let errors = contract_errors(&bad);
                    assert!(
                        errors.iter().any(|d| d.code == ErrorCode::E2610),
                        "{bad}: {errors:?}"
                    );
                    assert!(
                        errors
                            .iter()
                            .all(|d| !d.notes.iter().any(|n| n.contains("no_panic evidence"))),
                        "{errors:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn relative_io_contract_keeps_callsite_effects() {
    for callback in ["|v:i64|v", "|v:i64|{println(v);return v;}"] {
        let source = format!(
            "@effects(no_io_except_callbacks) pub fn apply(f:fn(i64)->i64,x:i64)->i64{{return f(x);}} @effects(no_io) fn user()->i64{{return apply({callback},1);}} fn main(){{user();}}"
        );
        assert_eq!(
            contract_errors(&source).is_empty(),
            !callback.contains("println"),
            "{source}"
        );
    }
}

#[test]
fn relative_io_contract_implication_is_directional() {
    let contract = |kind| EffectContract {
        interaction: None,
        kind,
        span: Span::dummy(),
    };
    assert!(preserves_contract(
        &[contract(EffectContractKind::NoIo)],
        EffectContractKind::NoIoExceptCallbacks
    ));
    assert!(!preserves_contract(
        &[contract(EffectContractKind::NoIoExceptCallbacks)],
        EffectContractKind::NoIo
    ));
}

#[test]
fn relative_io_contract_delegated_values_and_recursion() {
    for (params, body, valid) in [
        ("f:fn(fn(i64)->i64)->i64", "return f(|v:i64|v);", true),
        (
            "f:fn(fn(i64)->i64)->i64",
            "return f(|v:i64|{println(v);return v;});",
            false,
        ),
        (
            "f:fn(fn(i64)->i64)->i64,g:fn(i64)->i64",
            "return f(g);",
            true,
        ),
        (
            "f:fn(i64)->i64,x:i64",
            "if x==0{return f(x);}return apply(f,x-1);",
            true,
        ),
        (
            "f:fn(i64)->i64,g:fn(i64)->i64,x:i64",
            "return f(g(x));",
            true,
        ),
        ("f:fn(i64)->i64,x:i64", "let a=[f];return a[0](x);", false),
    ] {
        let source = format!(
            "import std::collections::Array; @effects(no_io_except_callbacks) pub fn apply({params})->i64{{{body}}} fn main(){{}}"
        );
        let errors = contract_errors(&source);
        assert_eq!(errors.is_empty(), valid, "{source}: {errors:?}");
    }
}

#[test]
fn relative_io_contract_scaling() {
    use crate::semantic::param_effects::{
        JUDGE_STAGE_STATE, JUDGE_STAGE_WORK, JUDGE_STATE, JUDGE_WORK,
    };
    for depth in [false, true] {
        for n in [8, 32, 128] {
            let mut source = String::new();
            for i in 0..n {
                let body = if depth && i > 0 {
                    format!("h{}(f,x)", i - 1)
                } else {
                    "f(x)".into()
                };
                source.push_str(&format!("@effects(no_io_except_callbacks) pub fn h{i}(f:fn(i64)->i64,x:i64)->i64{{return {body};}}"));
            }
            source.push_str("fn main(){}");
            JUDGE_WORK.with(|v| v.set(0));
            JUDGE_STATE.with(|v| v.set(0));
            JUDGE_STAGE_WORK.with(|v| v.set(0));
            JUDGE_STAGE_STATE.with(|v| v.set(0));
            assert!(contract_errors(&source).is_empty());
            println!(
                "relative depth={depth} n={n} work={} state={}",
                JUDGE_WORK.with(|v| v.get()) + JUDGE_STAGE_WORK.with(|v| v.get()),
                JUDGE_STATE.with(|v| v.get()) + JUDGE_STAGE_STATE.with(|v| v.get())
            );
        }
    }
}

/// Keep depth fixed while root fans out to N branches that share one callee.
/// An unrelated IO caller must not contaminate the pure root's substitutions.
#[test]
fn relative_io_contract_shared_callee_fanout() {
    use crate::semantic::param_effects::{
        JUDGE_STAGE_STATE, JUDGE_STAGE_WORK, JUDGE_STATE, JUDGE_WORK,
    };
    for io in [false, true] {
        for n in [8, 32, 128] {
            let mut source = String::from(
                "fn quiet(x:i64)->i64{return x;} fn loud(x:i64)->i64{println(x);return x;} \
                 @effects(no_io_except_callbacks) pub fn shared(f:fn(i64)->i64,x:i64)->i64{return f(x);}",
            );
            for i in 0..n {
                source.push_str(&format!(
                    "@effects(no_io_except_callbacks) pub fn branch{i}(f:fn(i64)->i64,x:i64)->i64{{return shared(f,x);}}"
                ));
            }
            source.push_str("@effects(no_io) fn root(){");
            let callback = if io { "loud" } else { "quiet" };
            for i in 0..n {
                source.push_str(&format!("branch{i}({callback},1);"));
            }
            source.push_str("} fn unrelated(){shared(loud,1);} fn main(){root();unrelated();}");
            JUDGE_WORK.with(|v| v.set(0));
            JUDGE_STATE.with(|v| v.set(0));
            JUDGE_STAGE_WORK.with(|v| v.set(0));
            JUDGE_STAGE_STATE.with(|v| v.set(0));
            let errors = contract_errors(&source);
            if io {
                assert_eq!(errors.len(), 1, "n={n}: {errors:?}");
                assert_eq!(errors[0].code, ErrorCode::E2610);
                assert!(errors[0].message.contains("`root`"), "{errors:?}");
                assert!(!errors[0].undetermined, "{errors:?}");
            } else {
                assert!(errors.is_empty(), "n={n}: {errors:?}");
            }
            println!(
                "relative shared-callee-fanout io={io} branches={n} work={} state={}",
                JUDGE_WORK.with(|v| v.get()) + JUDGE_STAGE_WORK.with(|v| v.get()),
                JUDGE_STATE.with(|v| v.get()) + JUDGE_STAGE_STATE.with(|v| v.get())
            );
        }
    }
}

#[test]
fn relative_io_contract_generic_and_method_controls() {
    for body in ["return f(x);", "println(1); return f(x);"] {
        for declaration in [
            format!(
                "@effects(no_io_except_callbacks) pub fn apply<T>(f:fn(T)->T,x:T)->T{{{body}}} fn main(){{apply(|x:i64|x,1);}}"
            ),
            format!(
                "class C{{@effects(no_io_except_callbacks) pub fn apply(self,f:fn(i64)->i64,x:i64)->i64{{{body}}}}} fn main(){{new C().apply(|v:i64|{{println(v);return v;}},1);}}"
            ),
            format!(
                "interface I{{@effects(no_io_except_callbacks) fn apply(self,f:fn(i64)->i64,x:i64)->i64;}} class C implements I{{pub fn apply(self,f:fn(i64)->i64,x:i64)->i64{{{body}}}}} fn main(){{new C().apply(|v:i64|{{println(v);return v;}},1);}}"
            ),
        ] {
            let errors = contract_errors(&declaration);
            assert_eq!(
                errors.is_empty(),
                !body.contains("println"),
                "{declaration}: {errors:?}"
            );
        }
    }
}

#[test]
fn io_category_contract_controls() {
    let cases = [
        ("no_fs_write", r#"let _ = fs::read_to_string("x");"#, false),
        ("no_fs_write", "println(1);", false),
        ("no_fs_write", r#"let _ = fs::exists("x");"#, false),
        (
            "no_fs_write",
            r#"let _ = fs::write_string("x", "y");"#,
            true,
        ),
        ("no_fs_write", r#"let _ = fs::remove_file("x");"#, true),
        (
            "no_fs_write",
            r#"let _ = fs::write_string_async("x", "y");"#,
            true,
        ),
        (
            "no_fs_write",
            r#"let _ = fs::remove_file_async("x");"#,
            true,
        ),
        (
            "no_fs_write",
            r#"let _ = fs::read_to_string_async("x");"#,
            false,
        ),
        ("no_fs_write", r#"let _ = fs::exists_async("x");"#, false),
        ("no_fs_read", r#"let _ = fs::read_to_string("x");"#, true),
        ("no_fs_read", r#"let _ = fs::exists("x");"#, true),
        (
            "no_fs_read",
            r#"let _ = fs::write_string("x", "y");"#,
            false,
        ),
        ("no_fs_write", r#"let _ = fs::temp_path("x");"#, false),
        ("no_fs_read", r#"let _ = fs::temp_path("x");"#, false),
        ("no_process", r#"let _ = fs::temp_path("x");"#, true),
        ("no_console", "println(1);", true),
        ("no_console", "eprintln(1);", true),
        (
            "no_console",
            r#"let _ = fs::write_string("x", "y");"#,
            false,
        ),
        ("no_net", "println(1);", false),
        ("no_net", r#"let _ = net::bind("127.0.0.1:0");"#, true),
        ("no_fs_write", r#"let _ = net::bind("127.0.0.1:0");"#, false),
        ("no_process", "let _ = env::args_len();", true),
        ("no_fs_write", "let _ = env::args_len();", false),
        ("no_other_io", "let _ = time::now_ns();", true),
        ("no_fs_write", "let _ = time::now_ns();", false),
        ("no_other_io", "println(1);", false),
        (
            "no_fs_write,no_console",
            r#"let _ = fs::exists("x");"#,
            false,
        ),
        ("no_fs_write,no_console", "println(1);", true),
        ("no_io", r#"let _ = fs::exists("x");"#, true),
        ("no_io", "println(1);", true),
    ];
    for (contract, body, rejected) in cases {
        for indirect in [false, true] {
            let source = if indirect {
                format!(
                    "import std::fs; fn leaf() {{ {body} }} @effects({contract}) fn guard() {{ leaf(); }} fn main() {{}}"
                )
            } else {
                format!(
                    "import std::fs; @effects({contract}) fn guard() {{ {body} }} fn main() {{}}"
                )
            };
            let errors = contract_errors(&source);
            assert_eq!(!errors.is_empty(), rejected, "{source}: {errors:?}");
            assert!(
                errors.iter().all(|e| e.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
            if rejected {
                assert!(
                    errors[0].notes.iter().any(|n| n.contains("call chain:")),
                    "{errors:?}"
                );
            }
        }
    }
}

#[test]
fn io_category_contract_equivalent_calls() {
    let forms = [
        "fn leaf(){ OP } @effects(no_fs_write) fn guard(){leaf();}",
        "fn leaf(){ OP } @effects(no_fs_write) fn guard(){let f=leaf; f();}",
        "fn apply(f:fn()){f();} fn leaf(){OP} @effects(no_fs_write) fn guard(){apply(leaf);}",
        "@effects(no_fs_write) fn guard(){let f=||{OP}; f();}",
        "fn apply(f:fn()){f();} @effects(no_fs_write) fn guard(){apply(||{OP});}",
        "fn leaf(n:i64){if n>0 {leaf(n-1);} OP} @effects(no_fs_write) fn guard(){leaf(2);}",
        "fn left(n:i64){if n>0 {right(n-1);} OP} fn right(n:i64){left(n);} @effects(no_fs_write) fn guard(){left(2);}",
        "class C {pub fn run(self){OP}} @effects(no_fs_write) fn guard(){new C().run();}",
        "fn leaf(){OP} @effects(no_fs_write) fn guard(){spawn leaf();}",
        "@effects(no_fs_write) fn guard(){println(1); OP println(2);}",
    ];
    for form in forms {
        for (operation, reject) in [
            (r#"let _ = fs::write_string("x","y");"#, true),
            (r#"let _ = fs::read_to_string("x");"#, false),
        ] {
            let source = format!(
                "import std::fs; {} fn main(){{}}",
                form.replace("OP", operation)
            );
            let errors = contract_errors(&source);
            assert_eq!(!errors.is_empty(), reject, "{source}: {errors:?}");
            assert!(
                errors.iter().all(|e| e.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn io_category_contract_unknown_boundaries() {
    for contract in [
        "no_fs_write",
        "no_fs_read",
        "no_console",
        "no_net",
        "no_process",
        "no_other_io",
    ] {
        for body in [
            "pub fn guard(f:fn()){f();} fn caller(){guard(foreign);}",
            "pub fn guard(){foreign();}",
            "pub fn guard(c: &mut I){c.run();}",
        ] {
            let import = if body.contains("foreign") {
                "import native::foreign;"
            } else {
                ""
            };
            let source = format!(
                "{import} interface I {{ fn run(self); }} @effects({contract}) {body} fn main(){{}}"
            );
            let errors = contract_errors(&source);
            assert!(!errors.is_empty(), "{source}");
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2610),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn io_category_contract_reviewed_foreign_trust() {
    let contracts = "no_fs_write,no_fs_read,no_console,no_net,no_process,no_other_io";
    let source = format!("@effects({contracts}) fn guard(){{foreign();}} fn main(){{guard();}}");
    for reviewed in [false, true] {
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let (mut native, errors) = crate::rust_module::parse(
            std::path::Path::new("native.rs"),
            "#[willow::assume(no_io)] pub fn foreign() {}",
            crate::diagnostics::FileId(1),
        );
        assert!(errors.is_empty());
        for item in &mut native.items {
            if let Item::Function(f) = item {
                f.rust_bridge.as_mut().unwrap().review_current = reviewed;
            }
        }
        program.items.extend(native.items);
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        let errors: Vec<_> = checker
            .errors
            .iter()
            .filter(|e| e.severity == Severity::Error)
            .collect();
        assert_eq!(errors.is_empty(), reviewed, "{reviewed}: {errors:?}");
        assert!(
            errors.iter().all(|e| e.code == ErrorCode::E2610),
            "{errors:?}"
        );
    }
}

#[test]
fn io_category_contract_complete_set_implication() {
    let kinds = [
        EffectContractKind::NoFsWrite,
        EffectContractKind::NoFsRead,
        EffectContractKind::NoConsole,
        EffectContractKind::NoNet,
        EffectContractKind::NoProcess,
        EffectContractKind::NoOtherIo,
    ];
    let declarations: Vec<_> = kinds
        .into_iter()
        .map(|kind| EffectContract {
            interaction: None,
            kind,
            span: Span::new(0, 0, 1, 1),
        })
        .collect();
    assert!(preserves_contract(&declarations, EffectContractKind::NoIo));
    assert!(preserves_contract(
        &declarations,
        EffectContractKind::NoIoExceptCallbacks
    ));
    assert!(!preserves_contract(
        &declarations[..5],
        EffectContractKind::NoIo
    ));
}
