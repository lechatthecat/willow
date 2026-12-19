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
        ("fn f(a:Map<i64,I>,v:I) { a.insert(0,v); }", true),
        ("fn f(a:Map<i64,i64>,v:i64) { a.contains(v); }", true),
        ("fn f(c:Channel<I>,v:I) { c.send(v); }", true),
        ("fn f(c:Mutex<I>) { lock c as v {} }", true),
        ("fn f(c:RwLock<I>) { lock read c as v {} }", false),
        ("fn f(c:Mutex<i64>) { lock c as v {} }", false),
        (
            "fn f(c:Channel<I>,v:I) { select { c.send(v) => {} } }",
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
                "interface Send {{}} interface Sync extends Send {{}} interface I extends Sync {{}} enum Option<T> {{ Some(T), None }} enum Result<T,E> {{ Ok(T), Err(E) }} @effects(no_alloc) fn f(c:BlockingCell<I>,v:I) {{ {} }}",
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
        ("fn f(c:BlockingCell<I>,v:I) { c.set(v); }", true),
        ("fn f(c:BlockingRwCell<I>,v:I) { c.write(v); }", true),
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
            "fn f(c:BlockingCell<I>,v:I) { helper(c,v); } fn helper(c:BlockingCell<I>,v:I) { c.set(v); }",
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
            "@effects(no_panic) fn f(g:fn()) { g(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown allocation",
            "@effects(no_alloc) fn f(g:fn()) { g(); }",
            Some(ErrorCode::E2610),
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
                    ["println", "print", "eprintln"]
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
            "@effects(no_io) fn f(cb:fn()) { cb(); }",
            Some(ErrorCode::E2610),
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
        let mut source = String::from("fn wait(c: BlockingCell<i64>) { c.get(); }\n");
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
        assert!(work <= 5 * n + 10, "{n}: {work}");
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
            "@effects(no_wait) fn guard(f: fn()) { f(); }",
            Some(ErrorCode::E2610),
        ),
        (
            "unknown helper callback",
            "fn relay(f: fn()) { f(); } @effects(no_wait) fn guard(f: fn()) { relay(f); }",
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
                "unknown helper callback",
                "unverified ffi",
                "ffi cannot prove no suspend",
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
