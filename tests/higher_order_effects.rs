#![allow(clippy::unwrap_used, reason = "Regression fixtures fail loudly")]
use willow_compiler::{
    CompilerOptions, CompilerSession,
    ai::{QueryRequest, QuerySession, Snapshot},
    diagnostics::HumanEmitter,
};

fn snapshot(source: &str, label: &str) -> Snapshot {
    let dir = std::env::temp_dir().join(format!("willow-hof-{}-{label}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.wi");
    std::fs::write(&path, source).unwrap();
    let snapshot =
        CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .analysis_with_emitter(&mut HumanEmitter)
            .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    snapshot
}
fn effects(snapshot: &Snapshot, name: &str) -> serde_json::Value {
    let id = &snapshot
        .functions
        .iter()
        .find(|f| f.name == name)
        .unwrap()
        .id;
    QuerySession::new(snapshot.clone())
        .unwrap()
        .query(QueryRequest::Effects {
            revision: snapshot.revision.clone(),
            function: id.clone(),
        })["result"]
        .take()
}

#[test]
fn higher_order_known_arguments_and_evidence() {
    let s = snapshot(
        r#"
pub fn apply(f: fn(f64) -> f64, x: f64) -> f64 { return f(x); }
pub fn generic<T>(x: T, f: fn(T) -> T) -> T { return f(x); }
fn square(x: f64) -> f64 { return x * x; }
pub fn pure() -> f64 { return apply(|x: f64| x * x, 2.0); }
pub fn named() -> f64 { return apply(square, 2.0); }
pub fn captured() -> f64 { let offset = 2.0; return apply(|x: f64| x + offset, 2.0); }
pub fn generic_pure() -> f64 { return generic(2.0, |x: f64| x * x); }
pub fn panics() -> f64 { return apply(|x: f64| { panic("oops"); return x; }, 2.0); }
pub fn unknown(f: fn(f64) -> f64) -> f64 { return apply(f, 2.0); }
fn main() { pure(); named(); captured(); generic_pure(); }
"#,
        "basic",
    );
    for name in ["pure", "named", "captured", "generic_pure"] {
        let r = effects(&s, name);
        assert_eq!(r["effects"][5]["state"], "none", "{name}: {r}");
        assert_eq!(r["status"], "ok", "{name}: {r}");
    }
    for name in ["apply", "unknown"] {
        let r = effects(&s, name);
        assert_ne!(r["effects"][5]["state"], "none", "{name}: {r}");
    }
    let r = effects(&s, "panics");
    assert_eq!(r["effects"][5]["state"], "may", "{r}");
    let caller = &s.functions.iter().find(|f| f.name == "panics").unwrap().id;
    let hof = &s.functions.iter().find(|f| f.name == "apply").unwrap().id;
    let evidence = r["effect_evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["effect"] == 32)
        .unwrap();
    let chain = evidence["call_chain"].as_array().unwrap();
    assert_eq!(chain[0], *caller);
    assert_eq!(chain[1], *hof);
    assert_eq!(chain.len(), 3, "{r}");
    let impact = s
        .impact(
            std::slice::from_ref(caller),
            willow_compiler::ai::Direction::Callees,
            Default::default(),
            None,
        )
        .unwrap();
    let root = impact.nodes.iter().find(|node| &node.id == caller).unwrap();
    assert_eq!(serde_json::to_value(&root.effects).unwrap(), r["effects"]);
    let mut cached = QuerySession::new(s.clone()).unwrap();
    for name in ["pure", "panics", "pure"] {
        let function = s
            .functions
            .iter()
            .find(|f| f.name == name)
            .unwrap()
            .id
            .clone();
        let actual = cached.query(QueryRequest::Effects {
            revision: s.revision.clone(),
            function,
        });
        assert_eq!(actual["result"], effects(&s, name));
    }
    // The operation lies in the callback, so the evidence locates it, not the
    // state of the caller.
    assert_eq!(r["effects"][5]["evidence_kind"], "compiler-proven", "{r}");
    assert!(
        evidence["witness"]["cause"]["location"]["start"]
            .as_u64()
            .unwrap()
            > 0
    );
}

/// A callback that itself receives a function value is bounded by the values
/// of that type in the program, exactly as `@effects` contracts judge it.
/// `operation` is the function's own operation the same bound covers, if any.
fn assert_bounded(name: &str, r: &serde_json::Value, bit: usize, operation: Option<&str>) {
    assert_eq!(r["status"], "incomplete", "{name}: {r}");
    let state = &r["effects"][bit];
    assert_eq!(state["state"], "may", "{name}: {r}");
    assert_eq!(state["evidence_kind"], "conservative-bound", "{name}: {r}");
    assert_eq!(
        state["witness"]["operation"].as_str(),
        operation,
        "{name}: {r}"
    );
}

#[test]
fn higher_order_composition_and_fail_closed_perspectives() {
    let s = snapshot(
        r#"
pub fn apply(f: fn(f64) -> f64, x: f64) -> f64 { return f(x); }
pub fn wrapper(f: fn(f64) -> f64, x: f64) -> f64 { return apply(f, x); }
pub fn twice(f: fn(f64) -> f64, x: f64) -> f64 { return apply(f, apply(f, x)); }
pub fn two(f: fn(f64) -> f64, g: fn(f64) -> f64) -> f64 { return g(f(2.0)); }
pub fn alias_hof(f: fn(f64) -> f64) -> f64 { let g = f; return g(2.0); }
pub fn recur(f: fn(f64) -> f64, again: bool) -> f64 { if again { return recur(f, false); } return f(2.0); }
class Runner { pub fn run(self, f: fn(f64) -> f64) -> f64 { return f(2.0); } }
fn square(x: f64) -> f64 { return x * x; }
pub fn forwarding() -> f64 { return wrapper(square, 2.0); }
pub fn nested() -> f64 { return apply(square, apply(square, 2.0)); }
pub fn repeated() -> f64 { return twice(square, 2.0); }
pub fn aliases() -> f64 { let f = square; let g = f; return apply(g, 2.0); }
pub fn hof_value() -> f64 { let h = apply; return h(square, 2.0); }
pub fn parameter_alias() -> f64 { return alias_hof(square); }
pub fn multiple() -> f64 { return two(square, |x: f64| x + 1.0); }
pub fn method(r: Runner) -> f64 { return r.run(square); }
pub fn recursion() -> f64 { return recur(square, true); }
pub fn allocate() -> f64 { return apply(|x: f64| { let a = [x]; return x; }, 2.0); }
pub fn suspension() -> f64 { let c = Channel<f64>::with_capacity(1); return apply(|x: f64| c.recv(), 2.0); }
pub fn own_panic(f: fn(f64) -> f64) -> f64 { panic("own"); return f(2.0); }
pub fn preserves_own_panic() -> f64 { return own_panic(square); }
pub fn mixed_unknown(g: fn(f64) -> f64) -> f64 { return two(square, g); }
pub fn reassigned(g: fn(f64) -> f64) -> f64 { let mut f: fn(f64) -> f64 = g; f = square; return apply(f, 2.0); }
pub fn shadow(g: fn(f64) -> f64) -> f64 { let f = square; if true { let f = g; apply(f, 2.0); } return apply(f, 2.0); }
pub fn unknown_body(f: fn(f64) -> f64, g: fn(f64) -> f64) -> f64 { return f(g(2.0)); }
fn main() { forwarding(); nested(); repeated(); aliases(); parameter_alias(); multiple(); recursion(); }
"#,
        "composition",
    );
    for name in [
        "forwarding",
        "nested",
        "repeated",
        "aliases",
        "hof_value",
        "parameter_alias",
        "multiple",
        "method",
        "recursion",
    ] {
        let r = effects(&s, name);
        assert_eq!(r["effects"][5]["state"], "none", "{name}: {r}");
        assert_eq!(r["status"], "ok", "{name}: {r}");
    }
    for (name, bit) in [
        ("allocate", 0),
        ("suspension", 2),
        ("preserves_own_panic", 5),
    ] {
        let r = effects(&s, name);
        assert_eq!(r["effects"][bit]["state"], "may", "{name}: {r}");
    }
    for name in ["mixed_unknown", "reassigned", "shadow", "unknown_body"] {
        let r = effects(&s, name);
        assert_ne!(r["effects"][5]["state"], "none", "{name}: {r}");
        assert_ne!(r["status"], "ok", "{name}: {r}");
    }
    let saved: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    assert_eq!(effects(&s, "forwarding"), effects(&saved, "forwarding"));
}

#[test]
fn higher_order_imports_generics_and_cli_names() {
    let dir = std::env::temp_dir().join(format!("willow-hof-imports-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.wi");
    std::fs::write(
        dir.join("ops.wi"),
        r#"module ops;
pub fn fold<T>(x: T, f: fn(T) -> T) -> T { return f(x); }
pub fn apply(f: fn(f64) -> f64) -> f64 { return f(2.0); }
pub class Runner { pub fn run(self, f: fn(f64) -> f64) -> f64 { return f(2.0); } }
pub fn invoke(f: fn(fn(f64) -> f64) -> f64, g: fn(f64) -> f64) -> f64 { return f(g); }
"#,
    )
    .unwrap();
    std::fs::write(
        &main,
        r#"import ops::{fold, apply, invoke, Runner};
pub fn imported_callback() -> f64 { return invoke(|h| h(2.0), |x: f64| x * x); }
pub fn imported_generic() -> f64 { return fold(2.0, |x: f64| x * x); }
pub fn imported_plain() -> f64 { return apply(|x: f64| x * x); }
pub fn imported_method(r: Runner) -> f64 { return r.run(|x: f64| x * x); }
pub fn imported_panic() -> f64 { return fold(2.0, |x: f64| { panic("bad"); return x; }); }
fn main() { imported_generic(); imported_plain(); }
"#,
    )
    .unwrap();
    let s = CompilerSession::new(main.to_str().unwrap(), "", &CompilerOptions::debug(), None)
        .analysis_with_emitter(&mut HumanEmitter)
        .unwrap();
    for name in ["imported_generic", "imported_plain", "imported_method"] {
        let r = effects(&s, name);
        assert_eq!(r["effects"][5]["state"], "none", "{name}: {r}");
        assert_eq!(r["status"], "ok", "{name}: {r}");
    }
    // The exported `apply` may receive any function of this type, so the
    // function value passed on inside `invoke` has no closed bound.
    let r = effects(&s, "imported_callback");
    assert_eq!(r["effects"][5]["state"], "unknown", "{r}");
    assert_ne!(r["status"], "ok", "{r}");
    let mut direct = willow_compiler::ai::direct::DirectSession::new(s).unwrap();
    let r = direct
        .query("effects", "main::imported_panic", &Default::default(), true)
        .unwrap();
    assert_eq!(r["effects"][5]["state"], "may", "{r}");
    assert!(!r.to_string().contains("$hof"), "{r}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn higher_order_runnable_fold_example() {
    let s = snapshot(
        include_str!("../example/higher_order_effects.wi"),
        "fold-example",
    );
    for name in ["energy", "scaled_energy"] {
        let r = effects(&s, name);
        assert_eq!(r["effects"][5]["state"], "none", "{name}: {r}");
        assert_eq!(r["status"], "ok", "{name}: {r}");
    }
    let checked = effects(&s, "checked_energy");
    assert_eq!(checked["effects"][5]["state"], "may", "{checked}");
}

#[test]
fn higher_order_nested_array_operations_and_generic_method() {
    let s = snapshot(
        r#"
import std::collections::Array;
import std::sequence::{map, fold};
class Box<T> { pub value: T; pub fn apply(self, f: fn(T) -> T) -> T { return f(self.value); } }
pub fn generic_method(b: Box<f64>) -> f64 { return b.apply(|x: f64| x * x); }
pub fn nested_arrays(xs: Array<f64>) -> Array<f64> {
    let mut combine: fn(f64, f64) -> f64 = |a: f64, x: f64| a + x * x;
    let mut double: fn(f64) -> f64 = |x: f64| x * 2.0;
    return map([fold(xs, 0.0, &mut combine)], &mut double);
}
fn main() { generic_method(new Box<f64>(2.0)); nested_arrays([1.0, 2.0]); }
"#,
        "arrays-method",
    );
    let r = effects(&s, "generic_method");
    assert_eq!(r["effects"][5]["state"], "none", "{r}");
    assert_eq!(r["status"], "ok", "{r}");
    // `map` and `fold` take their callback by reference from another module, so
    // no closed set of values bounds the calls inside them.
    let r = effects(&s, "nested_arrays");
    assert_ne!(r["status"], "ok", "{r}");
    assert_eq!(r["effects"][1]["state"], "unknown", "{r}");
    let allocation = &r["effects"][0];
    assert_eq!(allocation["evidence_kind"], "compiler-proven", "{r}");
    assert_eq!(
        allocation["unknown_reasons"][0]["code"], "indirect-call",
        "{r}"
    );
}

#[test]
fn higher_order_callback_function_arguments() {
    let s = snapshot(
        r#"
pub fn invoke(f: fn(fn(f64) -> f64) -> f64, g: fn(f64) -> f64) -> f64 { return f(g); }
fn square(x: f64) -> f64 { return x * x; }
pub fn named_callback(h: fn(f64) -> f64) -> f64 { return h(2.0); }
pub fn generic_invoke<T>(f: fn(fn(T) -> T) -> T, g: fn(T) -> T) -> T { return f(g); }
class Caller { pub fn invoke(self, f: fn(fn(f64) -> f64) -> f64, g: fn(f64) -> f64) -> f64 { return f(g); } }
pub fn combined(f: fn(fn(f64) -> f64) -> f64, g: fn(f64) -> f64) -> f64 {
    let x = invoke(named_callback, square);
    return f(g) + x;
}
pub fn combined_callback() -> f64 { return combined(named_callback, square); }
pub fn generic_callback() -> f64 { return generic_invoke(named_callback, square); }
pub fn method_callback(c: Caller) -> f64 { return c.invoke(named_callback, square); }
pub fn inferred() -> f64 { return invoke(|h| h(2.0), square); }
pub fn typed() -> f64 { return invoke(|h: fn(f64) -> f64| h(2.0), square); }
pub fn named() -> f64 { return invoke(named_callback, square); }
pub fn ignored() -> f64 { return invoke(|h| 2.0, square); }
pub fn callback_panic() -> f64 { return invoke(|h| { panic("callback"); return h(2.0); }, square); }
pub fn argument_panic() -> f64 { return invoke(named_callback, |x: f64| { panic("argument"); return x; }); }
pub fn argument_allocate() -> f64 { return invoke(|h| h(2.0), |x: f64| { let xs = [x]; return x; }); }
pub fn argument_suspend() -> f64 { let c = Channel<f64>::with_capacity(1); return invoke(|h| h(2.0), |x: f64| c.recv()); }
pub fn captured_callback() -> f64 { let offset = 1.0; return invoke(|h| h(offset), square); }
pub fn unknown_argument(g: fn(f64) -> f64) -> f64 { return invoke(named_callback, g); }
pub fn unknown_callback(f: fn(fn(f64) -> f64) -> f64) -> f64 { return invoke(f, square); }
fn main() { inferred(); typed(); named(); ignored(); captured_callback(); }
"#,
        "callback-arguments",
    );
    // The callback never calls its argument.
    let r = effects(&s, "ignored");
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(r["effects"][5]["state"], "none", "{r}");
    for name in [
        "inferred",
        "typed",
        "named",
        "captured_callback",
        "generic_callback",
        "method_callback",
        "combined_callback",
        "argument_panic",
        "named_callback",
    ] {
        assert_bounded(name, &effects(&s, name), 5, None);
    }
    let r = effects(&s, "argument_allocate");
    assert_bounded("argument_allocate", &r, 0, Some("lambda-environment"));
    let r = effects(&s, "argument_suspend");
    assert_bounded("argument_suspend", &r, 2, None);
    // The callback's own operation needs no function value to be reached.
    let r = effects(&s, "callback_panic");
    assert_eq!(r["effects"][5]["state"], "may", "{r}");
    assert_eq!(r["effects"][5]["evidence_kind"], "compiler-proven", "{r}");
    assert_eq!(effects(&s, "invoke")["status"], "incomplete");
    for name in ["unknown_argument", "unknown_callback"] {
        let r = effects(&s, name);
        assert_eq!(r["status"], "unknown", "{name}: {r}");
        assert_ne!(r["effects"][5]["state"], "none", "{name}: {r}");
    }
    let panic = effects(&s, "argument_panic");
    let evidence = panic["effect_evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["effect"] == 32)
        .unwrap();
    // The bound comes from the indirect call that receives the value.
    let operation = &evidence["witness"]["cause"]["operation"];
    assert_eq!(operation, "indirect-call", "{panic}");
    let chain = evidence["call_chain"].as_array().unwrap();
    for (i, name) in ["argument_panic", "invoke"].iter().enumerate() {
        let id = &s.functions.iter().find(|f| f.name == *name).unwrap().id;
        assert_eq!(chain[i], *id, "{panic}");
    }
    let saved: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    assert_eq!(
        effects(&s, "argument_panic"),
        effects(&saved, "argument_panic")
    );
}
