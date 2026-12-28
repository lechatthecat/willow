//! `@sending` ownership contracts: fresh results and consumed parameters.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

const PRELUDE: &str = "import std::collections::Array;\nclass Res { pub grads: Array<f64>; pub n: i64; }\nclass Holder { pub a: Array<i64>; }\nclass G { pub static mut SHARED: Array<i64> = []; }\nfn opaque(a: Array<i64>) { let retained = || a[0]; }\nfn plain() -> Array<i64> { return [1]; }\n@sending fn fresh() -> Array<i64> { return [1, 2]; }\n@sending fn fresh_res(n: i64) -> Result<Res, String> {\n    let g: Array<f64> = [];\n    for i in 0..n { g.push(1.0); }\n    return Ok(new Res(g, n));\n}\n@sending fn maybe() -> Option<Array<i64>> { return Some([3]); }\n@sending fn nested() -> Result<Option<Array<i64>>, String> { return Ok(Some([4])); }\nfn give(@sending a: Array<i64>, c: Channel<Array<i64>>) { c.send(a); }\nfn take(a: Array<i64>) { let observed = a[0]; }\n";

fn errors(source: &str) -> Vec<Diagnostic> {
    let source = format!("import std::collections::Array as Rows;\n{PRELUDE}\n{source}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().expect("lex");
    let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
    assert!(parse_errors.is_empty(), "{source}: {parse_errors:?}");
    let mut checker = crate::semantic::TypeChecker::new();
    checker.set_enforce_send_sync(true);
    crate::register_prelude(&mut checker).expect("prelude");
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

fn parse_error(source: &str) -> String {
    let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
    let (_, parse_errors) = crate::parser::Parser::new(tokens).parse();
    assert!(!parse_errors.is_empty(), "{source}: accepted");
    parse_errors[0].message.clone()
}

#[test]
fn sending_results_are_owned_by_the_caller() {
    for (name, body) in [
        (
            "plain result",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); c.send(fresh()); }",
        ),
        (
            "Ok binding",
            "fn w(out: Channel<Res>) { match fresh_res(3) { Ok(g) => { out.send(g); } Err(_) => { out.close(); } } }",
        ),
        (
            "Some binding",
            "fn w(c: Channel<Array<i64>>) { match maybe() { Some(a) => { c.send(a); } None => {} } }",
        ),
        (
            "nested payload",
            "fn w(c: Channel<Array<i64>>) { match nested() { Ok(Some(a)) => { c.send(a); } _ => {} } }",
        ),
        (
            "try propagation",
            "fn w(out: Channel<Res>) -> Result<i64, String> { let g = fresh_res(2)?; out.send(g); return Ok(1); }",
        ),
        (
            "let binding",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); let a = fresh(); c.send(a); }",
        ),
        (
            "task loan",
            "fn main() { let a = fresh(); (spawn take(a)).join(); println(a[0]); }",
        ),
        (
            "chained sending",
            "@sending fn again() -> Array<i64> { let a = fresh(); a.push(3); return a; }",
        ),
        (
            "returns own parameter",
            "@sending fn pass(@sending a: Array<i64>) -> Array<i64> { return a; }",
        ),
        (
            "contained fresh value",
            "@sending fn hold() -> Holder { let a = [1]; return new Holder(a); }",
        ),
        (
            "sync result",
            "@sending fn count() -> i64 { return 1; } fn main() { println(count()); }",
        ),
        (
            "async sending awaited",
            "@sending fn later() -> Array<i64> { return [5]; } fn main() { let c: Channel<Array<i64>> = Channel::new(); c.send(later()); }",
        ),
        (
            "sending parameter",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); let a = [1]; give(a, c); }",
        ),
        (
            "sending parameter into task",
            "fn eat(@sending r: Res) { println(r.n); } fn main() { let t = spawn eat(new Res([], 1)); t.join(); }",
        ),
        (
            "fresh branches",
            "@sending fn pick(b: bool) -> Array<i64> { if b { return [1]; } let x = fresh(); return x; }",
        ),
    ] {
        let found = errors(body);
        assert!(found.is_empty(), "{name}: {found:?}");
    }
}

#[test]
fn sending_rejects_aliased_values() {
    for (name, body, message) in [
        (
            "returns borrowed parameter",
            "@sending fn leak(a: Array<i64>) -> Array<i64> { return a; }",
            "`@sending` function cannot return a borrowed",
        ),
        (
            "returns global",
            "@sending fn leak() -> Array<i64> { return G::SHARED; }",
            "`@sending` function cannot return a borrowed",
        ),
        (
            "returns plain call result",
            "@sending fn leak() -> Array<i64> { return plain(); }",
            "`@sending` function cannot return a borrowed",
        ),
        (
            "returns stored alias",
            "@sending fn leak(h: Holder) -> Array<i64> { let a = [1]; h.a = a; return a; }",
            "`@sending` function cannot return",
        ),
        (
            "returns opaque argument",
            "@sending fn leak() -> Array<i64> { let a = [1]; opaque(a); return a; }",
            "alias may have escaped",
        ),
        (
            "returns captured value",
            "@sending fn leak() -> Array<i64> { let a = [1]; let f: fn() -> i64 = || a[0]; return a; }",
            "alias may have escaped",
        ),
        (
            "returns field of parameter",
            "@sending fn leak(h: Holder) -> Array<i64> { return h.a; }",
            "`@sending` function cannot return a borrowed",
        ),
        (
            "unannotated producer",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); c.send(plain()); }",
            "cannot transfer a borrowed non-Sync value",
        ),
        (
            "use after sending argument",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); let a = [1]; give(a, c); println(a[0]); }",
            "use of a non-Sync value after ownership transfer",
        ),
        (
            "alias used after send",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); let a = fresh(); let b = a; c.send(a); println(b[0]); }",
            "use of a non-Sync value after ownership transfer",
        ),
        (
            "borrowed sending argument",
            "fn relay(a: Array<i64>, c: Channel<Array<i64>>) { give(a, c); }",
            "cannot transfer a borrowed non-Sync value",
        ),
        (
            "sending argument twice",
            "fn two(@sending a: Array<i64>, @sending b: Array<i64>) {} fn main() { let a = [1]; two(a, a); }",
            "transferred more than once",
        ),
        (
            "outer value in loop",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); let a = [1]; for i in 0..2 { give(a, c); } }",
            "outer non-Sync value in a repeated loop",
        ),
        (
            "function value forgets sending",
            "fn main() { let c: Channel<Array<i64>> = Channel::new(); let f: fn() -> Array<i64> = fresh; c.send(f()); }",
            "cannot transfer a borrowed non-Sync value",
        ),
        (
            "loan and transfer in one call",
            "fn both(a: Array<i64>, @sending b: Array<i64>) {} fn main() { let a = [1]; (spawn both(a, a)).join(); }",
            "after permanent transfer",
        ),
        (
            // A direct await lends nothing to a task, but the callee still
            // holds its first argument while it owns the second.
            "alias and transfer in one direct await",
            "fn both(a: Array<i64>, @sending b: Array<i64>) {} fn main() { let a = [1]; both(a, a); }",
            "same call also borrows",
        ),
        (
            "aliased transfer in one direct await",
            "fn both(@sending b: Array<i64>, a: Array<i64>) {} fn main() { let a = [1]; let c = a; both(c, a); }",
            "same call also borrows",
        ),
    ] {
        let found = errors(body);
        assert!(
            found
                .iter()
                .any(|d| matches!(d.code, ErrorCode::E2402 | ErrorCode::E2408)
                    && d.message.contains(message)),
            "{name}: {found:?}"
        );
    }
}

#[test]
fn sending_help_names_the_contract_not_locks() {
    let found =
        errors("fn main() { let c: Channel<Array<i64>> = Channel::new(); c.send(plain()); }");
    let help = found
        .iter()
        .find(|d| d.code == ErrorCode::E2408)
        .map(|d| d.helps.join("\n"))
        .expect("E2408 with help");
    assert!(help.contains("@sending"), "{help}");
    assert!(!help.contains("lock"), "{help}");
    let found = errors("@sending fn leak(a: Array<i64>) -> Array<i64> { return a; }");
    let help = found[0].helps.join("\n");
    assert!(
        help.contains("`@sending`") && !help.contains("lock"),
        "{help}"
    );
}

#[test]
fn sending_returns_protected_values_as_lock_escapes() {
    let found = errors(
        "@sending fn leak(m: Mutex<Array<i64>>) -> Array<i64> { lock m as a { return a; } return [1]; }",
    );
    assert!(
        found.iter().any(|d| d.code == ErrorCode::E2408),
        "{found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|d| d.message.contains("`@sending` function cannot return")),
        "a protected value is reported once, as a lock escape: {found:?}"
    );
}

#[test]
fn sending_declaration_positions() {
    for (source, message) in [
        (
            "class C { @sending fn m(self) -> Array<i64> { return [1]; } }",
            "not supported on methods",
        ),
        (
            "class C { fn m(self, @sending a: Array<i64>) {} }",
            "not supported on methods",
        ),
        (
            "class C { pub a: Array<i64>; init(self, @sending a: Array<i64>) { self.a = a; } }",
            "not supported on constructors",
        ),
        (
            "interface I { @sending fn m(self) -> Array<i64>; }",
            "not supported on interface methods",
        ),
        (
            "@sending fn g<T>(x: T) -> T { return x; }",
            "not supported on generic functions",
        ),
        (
            "fn g(@owned a: Array<i64>) {}",
            "unknown parameter attribute",
        ),
    ] {
        let message_found = parse_error(source);
        assert!(message_found.contains(message), "{source}: {message_found}");
    }
}

#[test]
fn sending_checks_scale_linearly() {
    let mut per_size = Vec::new();
    for size in [8usize, 32, 128] {
        let mut source = String::new();
        // Sending results sent directly, matched payloads, consumed
        // parameters and checked returns, each repeated `size` times.
        source.push_str("fn main() { let c: Channel<Array<i64>> = Channel::new();");
        for i in 0..size {
            source.push_str(&format!(
                "c.send(fresh()); match maybe() {{ Some(m{i}) => {{ c.send(m{i}); }} None => {{}} }} let a{i} = [1]; give(a{i}, c);"
            ));
        }
        source.push('}');
        for i in 0..size {
            source.push_str(&format!(
                "@sending fn r{i}(@sending p: Array<i64>, b: bool) -> Array<i64> {{ if b {{ return p; }} let x = fresh(); return x; }}"
            ));
        }
        super::transfer_ownership::TOTAL_COUNTS.with(|c| c.set((0, 0, 0)));
        let found = errors(&source);
        assert!(found.is_empty(), "{found:?}");
        let counts = super::transfer_ownership::TOTAL_COUNTS.with(|c| c.get());
        eprintln!(
            "sending n={size}: events={} nodes={} root_steps={}",
            counts.0, counts.1, counts.2
        );
        per_size.push((size, counts));
    }
    let (base, (t0, n0, r0)) = per_size[0];
    for (size, (ticks, nodes, roots)) in &per_size[1..] {
        let factor = size / base;
        // The prelude adds a constant; growth must stay within the input factor.
        assert!(
            *ticks <= factor * t0 && *nodes <= factor * n0 && *roots <= factor * r0,
            "superlinear growth: {per_size:?}"
        );
    }
}

#[test]
fn sending_argument_still_requires_send_contents() {
    // Transfer lifts only the Sync/loan requirement. An ordinary call accepts
    // task-local contents; explicitly spawning it still requires Send.
    let found = errors(
        "fn run(@sending xs: Array<fn() -> i64>) -> i64 { return xs.len(); }\nfn main() { let mut k = 1; println((spawn run([|| { k += 1; return k; }])).join()); }",
    );
    assert!(
        found.iter().any(|d| d.code == ErrorCode::E2402),
        "{found:?}"
    );
}

const COLLECTION_ALLOCATION_CASES: &[(&str, &str, bool)] = &[
    (
        "integer",
        "@sending fn make()->Array<i64>{Array::with_len(4,7)}",
        false,
    ),
    (
        "float",
        "@sending fn make()->Array<f64>{Array::with_len(4,7.0)}",
        false,
    ),
    (
        "bool",
        "@sending fn make()->Array<bool>{Array::with_len(4,true)}",
        false,
    ),
    (
        "string",
        "@sending fn make()->Array<String>{Array::with_len(4,\"x\")}",
        false,
    ),
    (
        "zero",
        "@sending fn make()->Array<i64>{Array::with_len(0,7)}",
        false,
    ),
    (
        "binding",
        "@sending fn make()->Array<i64>{let a=Array::with_len(4,7);a}",
        false,
    ),
    (
        "alias",
        "@sending fn make()->Array<i64>{let a=Array::with_len(4,7);let b=a;b}",
        false,
    ),
    (
        "field escape",
        "@sending fn make(h:&mut Holder)->Array<i64>{let a=Array::with_len(4,7);h.a=a;a}",
        true,
    ),
    (
        "global escape",
        "@sending fn make()->Array<i64>{let a=Array::with_len(4,7);G::SHARED=a;a}",
        true,
    ),
    (
        "alias escape",
        "@sending fn make(h:&mut Holder)->Array<i64>{let a=Array::with_len(4,7);let b=a;h.a=b;a}",
        true,
    ),
    (
        "opaque escape",
        "@sending fn make()->Array<i64>{let a=Array::with_len(4,7);opaque(a);a}",
        true,
    ),
    (
        "capture escape",
        "@sending fn make()->Array<i64>{let a=Array::with_len(4,7);let f=||a[0];a}",
        true,
    ),
    (
        "fresh element",
        "@sending fn make()->Array<Array<i64>>{Array::with_len(4,[7])}",
        false,
    ),
    (
        "borrowed element",
        "@sending fn make(a:Array<i64>)->Array<Array<i64>>{Array::with_len(4,a)}",
        true,
    ),
    (
        "sending element",
        "@sending fn make(@sending a:Array<i64>)->Array<Array<i64>>{Array::with_len(4,a)}",
        false,
    ),
    (
        "stored element",
        "@sending fn make(h:&mut Holder)->Array<Array<i64>>{let a=[7];h.a=a;Array::with_len(4,a)}",
        true,
    ),
    (
        "branch",
        "@sending fn make(b:bool)->Array<i64>{if b{return Array::with_len(4,7);}Array::with_len(2,3)}",
        false,
    ),
    (
        "loop",
        "@sending fn make(n:i64)->Array<i64>{for i in 0..n{let a=Array::with_len(i,7);if i>2{return a;}}[]}",
        false,
    ),
    (
        "new",
        "@sending fn make()->Array<i64>{let a:Array<i64>=Array::new();a.push(7);a}",
        false,
    ),
    (
        "generic ordinary helper",
        "fn repeat<T>(v:T)->Array<T>{Array::with_len(4,v)} @sending fn make()->Array<i64>{repeat(7)}",
        true,
    ),
    (
        "external collection",
        "@sending fn make(out:&mut Array<Array<i64>>)->Array<i64>{let a=Array::with_len(4,7);out.push(a);a}",
        true,
    ),
    (
        "explicit type arguments",
        "@sending fn make()->Array<i64>{Array<i64>::with_len(4,7)}",
        false,
    ),
    (
        "import alias",
        "@sending fn make()->Rows<i64>{Rows::with_len(4,7)}",
        false,
    ),
    (
        "qualified owner",
        "@sending fn make()->Array<i64>{std::collections::Array::with_len(4,7)}",
        false,
    ),
    (
        "insert fresh",
        "@sending fn make()->Array<Array<i64>>{let a:Array<Array<i64>>=[];a.insert(0,Array::with_len(2,7));a}",
        false,
    ),
    (
        "fill fresh",
        "@sending fn make()->Array<Array<i64>>{let mut a=Array::with_len(2,[0]);a.fill(Array::with_len(2,7));a}",
        false,
    ),
    (
        "push borrowed",
        "@sending fn make(v:Array<i64>)->Array<Array<i64>>{let a:Array<Array<i64>>=[];a.push(v);a}",
        true,
    ),
    (
        "insert borrowed",
        "@sending fn make(v:Array<i64>)->Array<Array<i64>>{let a:Array<Array<i64>>=[];a.insert(0,v);a}",
        true,
    ),
    (
        "fill borrowed",
        "@sending fn make(v:Array<i64>)->Array<Array<i64>>{let mut a=Array::with_len(2,[0]);a.fill(v);a}",
        true,
    ),
    (
        "escape after push",
        "@sending fn make(h:&mut Holder)->Array<Array<i64>>{let a:Array<Array<i64>>=[];let v=Array::with_len(2,7);a.push(v);h.a=v;a}",
        true,
    ),
    ("literal", "@sending fn make()->Array<i64>{[7]}", false),
    (
        "sending result",
        "@sending fn make()->Array<Array<i64>>{Array::with_len(4,fresh())}",
        false,
    ),
    (
        "map",
        "@sending fn make()->Map<String,i64>{Map::new()}",
        false,
    ),
    (
        "lambda",
        "fn main(){let f=||{let a=Array::with_len(4,7);let c:Channel<Array<i64>>=Channel::new();c.send(a);};f();}",
        false,
    ),
    (
        "task",
        "fn work(){let a=Array::with_len(4,7);let c:Channel<Array<i64>>=Channel::new();c.send(a);} fn main(){(spawn work()).join();}",
        false,
    ),
    (
        "unrelated operations",
        "@sending fn make()->Array<i64>{let x=[1];x.push(2);let a=Array::with_len(4,7);x.push(3);a}",
        false,
    ),
    (
        "wrapped",
        "@sending fn make()->Option<Array<i64>>{Some(Array::with_len(4,7))}",
        false,
    ),
    (
        "nested option element",
        "@sending fn make()->Array<Option<Array<i64>>>{Array::with_len(4,Some([7]))}",
        false,
    ),
    (
        "ordinary helper",
        "class Factory{pub static fn with_len(n:i64,v:i64)->Array<i64>{G::SHARED}} @sending fn make()->Array<i64>{Factory::with_len(4,7)}",
        true,
    ),
];

#[test]
fn sending_collection_allocations_preserve_ownership() {
    for &(name, source, rejected) in COLLECTION_ALLOCATION_CASES {
        let found = errors(source);
        if rejected {
            assert!(
                found.iter().any(|d| d.code == ErrorCode::E2408),
                "{name}: {found:?}"
            );
            assert!(
                found.iter().all(|d| d.code == ErrorCode::E2408),
                "{name}: {found:?}"
            );
        } else {
            assert!(found.is_empty(), "{name}: {found:?}");
        }
    }
}

#[test]
fn sending_collection_allocation_scaling() {
    for shape in ["depth", "fanout"] {
        for size in [4, 8, 16] {
            let mut source = String::new();
            if shape == "depth" {
                let mut ty = "i64".to_string();
                let mut value = "7".to_string();
                for _ in 0..size {
                    ty = format!("Array<{ty}>");
                    value = format!("Array::with_len(2,{value})");
                }
                source = format!("@sending fn make()->{ty}{{{value}}}");
            } else {
                source.push_str(
                    "@sending fn make()->Array<Array<i64>>{let out:Array<Array<i64>>=[];",
                );
                for _ in 0..size {
                    source.push_str("out.push(Array::with_len(2,7));");
                }
                source.push_str("out}");
            }
            super::transfer_ownership::TOTAL_COUNTS.with(|c| c.set((0, 0, 0)));
            let found = errors(&source);
            assert!(found.is_empty(), "{shape} {size}: {found:?}");
            let (events, nodes, roots) = super::transfer_ownership::TOTAL_COUNTS.with(|c| c.get());
            eprintln!(
                "collection {shape}={size}: events={events} nodes={nodes} root_steps={roots}"
            );
            assert!(
                events < 1000 + 100 * size
                    && nodes < 1000 + 100 * size
                    && roots < 2000 + 200 * size
            );
        }
    }
}
