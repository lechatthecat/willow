#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use willow_compiler::{
    CompilerOptions, CompilerSession,
    ai::{QueryRequest, QuerySession, Snapshot},
    diagnostics::HumanEmitter,
};

fn analyze(source: &str, label: &str) -> Option<Snapshot> {
    let directory = std::env::temp_dir().join(format!(
        "willow-function-flow-{}-{label}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("main.wi");
    std::fs::write(&path, source).unwrap();
    let snapshot =
        CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .analysis_with_emitter(&mut HumanEmitter)
            .ok();
    std::fs::remove_dir_all(directory).unwrap();
    snapshot
}

fn accepts(source: &str, label: &str) -> bool {
    analyze(source, label).is_some()
}

fn effects(source: &str, label: &str, name: &str) -> serde_json::Value {
    let snapshot = analyze(source, label).unwrap();
    let function = snapshot
        .functions
        .iter()
        .find(|f| f.name == name)
        .unwrap()
        .id
        .clone();
    let revision = snapshot.revision.clone();
    QuerySession::new(snapshot)
        .unwrap()
        .query(QueryRequest::Effects { revision, function })["result"]
        .take()
}
#[test]
fn function_flow_query_uses_reaching_targets() {
    let source = "fn safe(x:i64)->i64 { return x; } fn slow(x:i64)->i64 { let c=Channel<i64>::new(); return c.recv(); } fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { let unused=slow; apply(safe); }";
    let result = effects(source, "precise", "apply");
    assert_eq!(
        result["bounds"]["runtime"].as_u64().unwrap() & 6,
        0,
        "{result}"
    );
    for effect in result["effects"].as_array().unwrap() {
        assert!(
            effect["unknown_reasons"].as_array().unwrap().is_empty(),
            "{result}"
        );
    }
}
#[test]
fn function_flow_query_preserves_waiting_witness() {
    let source = "fn slow(x:i64)->i64 { let c=Channel<i64>::new(); return c.recv(); } fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { apply(slow); }";
    let result = effects(source, "wait", "apply");
    assert_ne!(
        result["bounds"]["runtime"].as_u64().unwrap() & 6,
        0,
        "{result}"
    );
}
#[test]
fn function_flow_query_explains_external_fallback() {
    let source = "pub class Holder { pub f:fn(i64)->i64; } fn safe(x:i64)->i64 { return x; } pub fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { let h=new Holder(safe); apply(h.f); }";
    let result = effects(source, "external", "apply");
    assert_eq!(result["effects"][1]["state"], "unknown", "{result}");
    assert!(
        result["effects"][1]["unknown_reasons"]
            .to_string()
            .contains("function-flow-external-escape"),
        "{result}"
    );
    // Exporting a function does not hide the callback its callers pass.
    let source = "fn safe(x:i64)->i64 { return x; } pub fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { apply(safe); }";
    let result = effects(source, "exported", "apply");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["bounds"]["runtime"], 0, "{result}");
}
#[test]
fn function_flow_query_explains_candidate_limit() {
    let mut source = String::new();
    for i in 0..40 {
        source.push_str(&format!("fn f{i}(x:i64)->i64 {{ return x; }}\n"));
    }
    source.push_str("fn main() { let mut f=f0;");
    for i in 1..40 {
        source.push_str(&format!("f=f{i};"));
    }
    source.push_str("f(0); }");
    let result = effects(&source, "limit", "main");
    assert!(
        result.to_string().contains("function-flow-candidate-limit"),
        "{result}"
    );
}
#[test]
fn function_flow_query_explains_depth_limit() {
    // The effect judgment resolves a chain that starts at a named function, so
    // the chain starts at escaped public storage.
    let mut source = "pub class Holder { pub f:fn(i64)->i64; } fn safe(x:i64)->i64 { return x; } fn read(h:Holder)->i64 { let cb0=h.f;".to_owned();
    for i in 1..100 {
        source.push_str(&format!("let cb{i}=cb{};", i - 1));
    }
    source.push_str("return cb99(1); } fn main() { read(new Holder(safe)); }");
    let result = effects(&source, "depth", "read");
    assert!(
        result["effects"]
            .to_string()
            .contains("function-flow-depth-limit"),
        "{result}"
    );
}
#[test]
fn function_flow_query_unresolved_values_report_unknown_io() {
    // The effects report must agree with an `@effects(no_io)` contract. A value
    // read from escaped public storage has no named callee: I/O is unknown,
    // with the indirect call and the flow fallback as the reason. The effect
    // judgment resolves a long alias chain and the arguments of an exported
    // function, so those calls stay none. An I/O function used as a value
    // elsewhere in the program changes neither answer.
    let noisy = "fn noisy(x:i64)->i64 { println(x); return x; }";
    let mut deep = "fn deep(x:i64)->i64 { let cb0=safe;".to_owned();
    for i in 1..100 {
        deep.push_str(&format!("let cb{i}=cb{};", i - 1));
    }
    deep.push_str("let h=new Box(cb99); let g=h.f; return g(x); }");
    let shapes = [
        (
            "storage",
            Some("function-flow-unknown-storage"),
            "other",
            "fn apply(f:fn(i64)->i64, x:i64)->i64 { return f(x); } pub class Holder { pub f:fn(i64)->i64; } fn other(h:Holder, x:i64)->i64 { return apply(h.f, x); }".to_owned(),
            "other(new Holder(|v:i64| v), 1)",
        ),
        (
            "depth",
            None,
            "deep",
            format!("fn safe(x:i64)->i64 {{ return x; }} class Box {{ pub f:fn(i64)->i64; }} {deep}"),
            "deep(1)",
        ),
        (
            "public-root",
            None,
            "relay",
            "pub fn relay(f:fn(i64)->i64, x:i64)->i64 { return f(x); }".to_owned(),
            "relay(|v:i64| v + 1, 1)",
        ),
        (
            "resolved-control",
            None,
            "relay",
            "fn relay(f:fn(i64)->i64, x:i64)->i64 { return f(x); }".to_owned(),
            "relay(|v:i64| v + 1, 1)",
        ),
    ];
    for (label, reason, subject, items, call) in shapes {
        for (valued, io) in [("", false), ("let z=noisy; println(z(2));", true)] {
            let source = format!("{noisy} {items} fn main() {{ {valued} println({call}); }}");
            let result = effects(&source, &format!("{label}-{io}"), subject);
            let effect = result["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|effect| effect["effect"] == 64)
                .cloned();
            let state = effect
                .as_ref()
                .map_or("none", |effect| effect["state"].as_str().unwrap());
            match reason {
                Some(reason) => {
                    assert_eq!(state, "unknown", "{label}-{io}: {result}");
                    let reasons = effect.unwrap()["unknown_reasons"].to_string();
                    assert!(reasons.contains("indirect-call"), "{label}-{io}: {result}");
                    assert!(reasons.contains(reason), "{label}-{io}: {result}");
                }
                None => assert_eq!(state, "none", "{label}-{io}: {result}"),
            }
            let declaration = format!("fn {subject}(");
            assert_eq!(source.matches(&declaration).count(), 1, "{label}");
            let contract = if source.contains(&format!("pub {declaration}")) {
                source.replace(
                    &format!("pub {declaration}"),
                    &format!("@effects(no_io) pub {declaration}"),
                )
            } else {
                source.replace(&declaration, &format!("@effects(no_io) {declaration}"))
            };
            assert_eq!(
                accepts(&contract, &format!("{label}-{io}-contract")),
                reason.is_none(),
                "{label}-{io}"
            );
        }
    }
}
#[test]
fn function_flow_query_explains_storage_fallback() {
    let source = "pub class Holder { pub f:fn(i64)->i64; } fn safe(x:i64)->i64 { return x; } fn read(h:Holder)->i64 { let f=h.f; return f(1); } fn main() { read(new Holder(safe)); }";
    let result = effects(source, "storage", "read");
    assert!(
        result["effects"]
            .to_string()
            .contains("function-flow-unknown-storage"),
        "{result}"
    );
}

#[test]
fn function_flow_query_storage_write_paths() {
    let prelude = "fn safe(x:i64)->i64 { return x; } fn slow(x:i64)->i64 { let c=Channel<i64>::new(); return c.recv(); }";
    for (label, helper, body) in STORAGE_CASES {
        for target in ["safe", "slow"] {
            let source = format!("{prelude} {helper} fn run()->i64 {{ let unused=slow; {body} return f(1); }} fn main() {{ run(); }}").replace("TARGET",target);
            let result = effects(&source, &format!("{label}-{target}"), "run");
            assert_eq!(
                result["bounds"]["runtime"].as_u64().unwrap() & 6 != 0,
                target == "slow",
                "{label}-{target}: {result}"
            );
            if target == "slow" {
                assert!(
                    result["effects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|effect| !effect["witness"].is_null()),
                    "{label}: {result}"
                );
            }
        }
    }
}

#[test]
fn function_flow_query_catalog_collection_receiver_is_precise() {
    // Array::slice is summarized by the standard-library storage catalog, so
    // the slice result holds only the receiver's elements: `slow` is never
    // stored and cannot be called through `f`.
    let source = "fn safe(x:i64)->i64 { return x; } fn slow(x:i64)->i64 { let c=Channel<i64>::new(); return c.recv(); } fn run()->i64 { let unused=slow; let a=[safe]; let b=a.slice(0,1); let f=b[0]; return f(1); } fn main() { run(); }";
    let result = effects(source, "collection-catalog", "run");
    assert!(
        !result.to_string().contains("function-flow-unknown-storage"),
        "{result}"
    );
    assert_eq!(
        result["bounds"]["runtime"].as_u64().unwrap() & 6,
        0,
        "{result}"
    );
    let slow = source.replace("let a=[safe];", "let a=[slow];");
    let result = effects(&slow, "collection-catalog-slow", "run");
    assert_ne!(
        result["bounds"]["runtime"].as_u64().unwrap() & 6,
        0,
        "{result}"
    );
}

const STORAGE_CASES: &[(&str, &str, &str)] = &[
    (
        "array-reference",
        "fn replace(f:&mut fn(i64)->i64) { f=TARGET; }",
        "let a=[safe]; replace(&mut a[0]); let f=a[0];",
    ),
    (
        "super-constructor",
        "open class Base { pub f:fn(i64)->i64; pub init(self,f:fn(i64)->i64) { self.f=f; } } class Child extends Base { pub init(self,f:fn(i64)->i64) { super.init(f); } }",
        "let a=new Base(safe); let b=new Child(TARGET); let f=b.f;",
    ),
    (
        "push-return",
        "fn make()->fn(i64)->i64 { let a=[safe]; a.push(TARGET); return a[1]; }",
        "let f=make();",
    ),
    (
        "push-alias",
        "",
        "let a=[safe]; let b=a; b.push(TARGET); let f=a[1];",
    ),
    (
        "insert",
        "",
        "let a=[safe]; a.insert(0,TARGET); let f=a[0];",
    ),
    ("fill", "", "let a=[safe]; a.fill(TARGET); let f=a[0];"),
    ("pop", "", "let a=[safe]; a.push(TARGET); let f=a.pop();"),
    (
        "remove",
        "",
        "let a=[safe]; a.push(TARGET); let f=a.remove(1);",
    ),
];

#[test]
fn function_flow_storage_writes_lock_rejections_and_safe_controls() {
    use willow_compiler::diagnostics::{
        Diagnostic, DiagnosticEmitter, ErrorCode, Severity, source_map::SourceLookup,
    };
    #[derive(Default)]
    struct Capture(Vec<Diagnostic>);
    impl DiagnosticEmitter for Capture {
        fn emit(&mut self, diagnostic: &Diagnostic, _: &dyn SourceLookup) -> std::io::Result<()> {
            self.0.push(diagnostic.clone());
            Ok(())
        }
    }
    for (label, helper, body) in STORAGE_CASES {
        for target in ["safe", "slow"] {
            let source = format!("fn safe(x:i64)->i64 {{ return x; }} fn slow(x:i64)->i64 {{ let c=Channel<i64>::new(); return c.recv(); }} {helper} fn run()->i64 {{ let unused=slow; {body} return f(1); }} fn main() {{ let m=Mutex::new(0); lock m as v {{ run(); }} }}").replace("TARGET",target);
            let directory = std::env::temp_dir().join(format!(
                "willow-flow-lock-{}-{label}-{target}",
                std::process::id()
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join("main.wi");
            std::fs::write(&path, &source).unwrap();
            let mut diagnostics = Capture::default();
            let result =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .analysis_with_emitter(&mut diagnostics);
            std::fs::remove_dir_all(directory).unwrap();
            let errors: Vec<_> = diagnostics
                .0
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            if target == "safe" {
                assert!(result.is_ok() && errors.is_empty(), "{label}: {errors:#?}");
            } else {
                assert!(
                    errors
                        .iter()
                        .any(|d| d.code == ErrorCode::E2604 && d.labels.len() >= 2),
                    "{label}: {errors:#?}"
                );
                assert!(
                    errors.iter().all(|d| d.code == ErrorCode::E2604),
                    "{label}: {errors:#?}"
                );
            }
        }
    }
}

#[test]
fn function_flow_query_collection_storage_is_not_invocation() {
    let source = "fn safe(x:i64)->i64 { return x; } fn slow(x:i64)->i64 { let c=Channel<i64>::new(); return c.recv(); } fn run()->i64 { let a=[safe]; a.push(slow); return 1; } fn main() { let m=Mutex::new(0); lock m as v { run(); } }";
    let result = effects(source, "store-only", "run");
    assert_eq!(
        result["bounds"]["runtime"].as_u64().unwrap() & 6,
        0,
        "{result}"
    );
}
