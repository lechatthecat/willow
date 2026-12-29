//! Methods with their own type parameters (`fn map<U>(self, ...)`): the
//! declaration forms, inference and explicit arguments at calls, bounds,
//! override and interface rules, bound-only interfaces, and the instance
//! queue every call feeds.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

const PRELUDE: &str = "import std::collections::Array;
interface Show { fn show(self) -> String; }
interface Loud extends Show { fn shout(self) -> String; }
class N implements Loud {
    pub v: i64;
    pub init(self, v: i64) { self.v = v; }
    pub fn show(self) -> String { return \"n\"; }
    pub fn shout(self) -> String { return \"N\"; }
}
class Box<T> {
    pub value: T;
    pub init(self, value: T) { self.value = value; }
    pub fn map<U>(self, f: fn(T) -> U) -> Box<U> { return new Box(f(self.value)); }
    pub fn pair<U>(self, u: U) -> Array<U> { return [u, u]; }
    pub static fn of<U>(u: U) -> Box<U> { return new Box(u); }
}
class Util {
    pub init(self) {}
    pub fn id<U>(self, u: U) -> U { return u; }
    pub fn shown<U: Show>(self, u: U) -> String { return u.show(); }
    pub fn told<U>(self, u: U) -> String where U: Show { return u.show(); }
    pub static fn make<U>() -> Array<U> { return []; }
    pub fn empty<U>(self) -> Array<U> { return []; }
    pub fn plain(self, x: i64) -> i64 { return x; }
}
";

fn check(body: &str) -> (Vec<Diagnostic>, usize) {
    let source = format!("{PRELUDE}\n{body}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().expect("lex");
    let (mut program, parse_errors) = crate::parser::Parser::new(tokens).parse();
    if !parse_errors.is_empty() {
        return (parse_errors, 0);
    }
    // Desugaring injects interface defaults and reports default collisions,
    // as the compiler pipeline does.
    let desugared = crate::desugar::DesugarPass::run(&mut program, &mut []);
    let mut checker = crate::semantic::TypeChecker::new();
    crate::register_prelude(&mut checker).expect("prelude");
    checker.errors.extend(desugared.diagnostics);
    checker.check_program(&program);
    let mut generic_methods = 0;
    while let Some(instance) = checker.generics.pending.pop_front() {
        generic_methods += usize::from(matches!(
            instance.kind,
            crate::semantic::type_checker::generics::InstanceKind::GenericMethod
        ));
        checker.check_generic_instance(instance);
    }
    let errors = checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    (errors, generic_methods)
}

#[track_caller]
fn assert_clean(body: &str) -> usize {
    let (errors, copies) = check(body);
    assert!(errors.is_empty(), "{body}\n{errors:#?}");
    copies
}

/// Exactly one error, with `code`, whose message contains `message`.
#[track_caller]
fn assert_one(body: &str, code: ErrorCode, message: &str) -> Diagnostic {
    let (errors, _) = check(body);
    assert_eq!(errors.len(), 1, "{body}\n{errors:#?}");
    let error = errors.into_iter().next().unwrap();
    assert_eq!(error.code, code, "{error:#?}");
    assert!(error.message.contains(message), "{}", error.message);
    error
}

#[test]
fn p01_inferred_instance_method_on_generic_class() {
    let copies = assert_clean("fn main() { let b = new Box(3); println(b.map(|x| x + 1).value); }");
    assert_eq!(copies, 1);
}

#[test]
fn p02_explicit_type_arguments() {
    assert_clean(
        "fn main() { let b = new Box(3); let c = b.map<f64>(|x| 1.5); println(c.value); }",
    );
}

#[test]
fn p03_static_generic_method_inferred_and_explicit() {
    assert_clean(
        "fn main() { println(Box<i64>::of(\"s\").value); println(Box<bool>::of<i64>(9).value); let a = Util::make<i64>(); println(a.len()); }",
    );
}

#[test]
fn p04_non_generic_class_method() {
    assert_clean("fn main() { let u = new Util(); println(u.id(4)); println(u.id(\"x\")); }");
}

#[test]
fn p05_inline_and_where_bounds_met() {
    assert_clean(
        "fn main() { let u = new Util(); println(u.shown(new N(1))); println(u.told(new N(2))); }",
    );
}

#[test]
fn p06_inline_bound_not_met() {
    assert_one(
        "fn main() { let u = new Util(); println(u.shown(3)); }",
        ErrorCode::E0201,
        "method `shown`",
    );
}

#[test]
fn p07_where_bound_not_met() {
    assert_one(
        "fn main() { let u = new Util(); println(u.told(true)); }",
        ErrorCode::E0201,
        "method `told`",
    );
}

#[test]
fn p08_explicit_count_mismatch() {
    assert_one(
        "fn main() { let u = new Util(); println(u.id<i64, bool>(1)); }",
        ErrorCode::E0201,
        "method `id` takes 1 type argument(s) but 2 were supplied",
    );
}

#[test]
fn p09_type_arguments_on_non_generic_method() {
    assert_one(
        "fn main() { let u = new Util(); println(u.plain<i64>(1)); }",
        ErrorCode::E0201,
        "method `plain` does not accept type arguments",
    );
}

#[test]
fn p10_uninferable_parameter() {
    let (errors, _) = check("fn main() { let a = Util::make(); }");
    assert!(
        errors.iter().any(|d| d.code == ErrorCode::E1001),
        "{errors:#?}"
    );
}

#[test]
fn p11_method_parameter_repeats_class_parameter() {
    let (errors, _) =
        check("class C<T> { pub v: T; pub fn m<T>(self, t: T) -> T { return t; } } fn main() {}");
    assert!(
        errors.iter().any(|d| d.code == ErrorCode::E0351),
        "{errors:#?}"
    );
}

#[test]
fn p12_combined_class_and_method_parameters() {
    let copies = assert_clean(
        "fn main() { let b = new Box(2); println(b.pair(\"x\").len()); let c = new Box(true); println(c.pair(1.5).len()); }",
    );
    assert_eq!(copies, 2);
}

#[test]
fn p13_repeated_equivalent_calls_share_one_copy() {
    let calls = "println(u.id(1));".repeat(16);
    let copies = assert_clean(&format!("fn main() {{ let u = new Util(); {calls} }}"));
    assert_eq!(copies, 1);
}

#[test]
fn p14_generic_method_inside_generic_function() {
    assert_clean(
        "fn twice<T>(b: Box<T>, t: T) -> Box<T> { return b.map<T>(|x| t); } fn main() { println(twice(new Box(1), 2).value); }",
    );
}

#[test]
fn p15_generic_method_calling_generic_method() {
    let copies = assert_clean(
        "class W { pub init(self) {} pub fn a<U>(self, u: U) -> U { return self.b(u); } pub fn b<V>(self, v: V) -> V { return v; } } fn main() { let w = new W(); println(w.a(3)); }",
    );
    assert_eq!(copies, 2);
}

#[test]
fn p16_open_generic_method_rejected() {
    assert_one(
        "open class A { pub init(self) {} pub open fn m<U>(self, u: U) -> U { return u; } } fn main() {}",
        ErrorCode::E0701,
        "cannot be `open`",
    );
}

#[test]
fn p17_override_with_generic_method_rejected() {
    assert_one(
        "open class A { pub init(self) {} pub open fn m(self, x: i64) -> i64 { return x; } } class B extends A { pub init(self) { super.init(); } pub override fn m<U>(self, x: i64) -> i64 { return x; } } fn main() {}",
        ErrorCode::E0701,
        "cannot override",
    );
}

#[test]
fn p18_hiding_inherited_generic_method_rejected() {
    assert_one(
        "open class A { pub init(self) {} pub fn m<U>(self, u: U) -> U { return u; } } class B extends A { pub init(self) { super.init(); } pub fn m(self, u: i64) -> i64 { return u; } } fn main() {}",
        ErrorCode::E0701,
        "would hide method",
    );
}

#[test]
fn p19_inherited_generic_method_called_on_subclass() {
    assert_clean(
        "open class A { pub init(self) {} pub fn wrap<U>(self, u: U) -> Array<U> { return [u]; } } class B extends A { pub init(self) { super.init(); } } fn main() { let b = new B(); println(b.wrap(true).len()); }",
    );
}

const MAPPER: &str = "interface Mapper { fn apply<U>(self, f: fn(i64) -> U) -> U; }";

#[test]
fn p20_interface_requirement_alpha_equivalent_implementation() {
    assert_clean(&format!(
        "{MAPPER} class M implements Mapper {{ pub init(self) {{}} pub fn apply<V>(self, f: fn(i64) -> V) -> V {{ return f(1); }} }} fn run<X: Mapper>(m: X) -> String {{ return m.apply(|x| x.to_string()); }} fn main() {{ println(run(new M())); }}"
    ));
}

#[test]
fn p21_interface_requirement_count_mismatch() {
    assert_one(
        &format!(
            "{MAPPER} class M implements Mapper {{ pub init(self) {{}} pub fn apply(self, f: fn(i64) -> i64) -> i64 {{ return f(1); }} }} fn main() {{}}"
        ),
        ErrorCode::E0201,
        "declares 0 type parameter(s), but interface `Mapper` requires 1",
    );
}

#[test]
fn p22_implementation_bound_stronger_than_requirement() {
    assert_one(
        "interface K { fn put<U>(self, u: U) -> i64; } class M implements K { pub init(self) {} pub fn put<U: Show>(self, u: U) -> i64 { return 1; } } fn main() {}",
        ErrorCode::E0201,
        "which interface `K` does not promise",
    );
}

#[test]
fn p23_implementation_bound_weaker_than_requirement() {
    assert_clean(
        "interface K { fn put<U: Loud>(self, u: U) -> String; } class M implements K { pub init(self) {} pub fn put<U: Show>(self, u: U) -> String { return u.show(); } } fn main() {}",
    );
}

#[test]
fn p24_bound_only_interface_value_uses_rejected() {
    for (name, body) in [
        ("parameter", "fn f(m: Mapper) {}"),
        ("return", "fn f() -> Array<Mapper> { return []; }"),
        ("local", "fn f() { let m: Mapper = new M(); }"),
        ("lambda", "fn f() { let g = |m: Mapper| 1; }"),
        ("field", "class H { pub m: Mapper; }"),
    ] {
        let (errors, _) = check(&format!(
            "{MAPPER} class M implements Mapper {{ pub init(self) {{}} pub fn apply<U>(self, f: fn(i64) -> U) -> U {{ return f(1); }} }} {body} fn main() {{}}"
        ));
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E0836
                && d.message.contains("can be used only as a generic bound")),
            "{name}: {errors:#?}"
        );
    }
}

#[test]
fn p25_bound_only_inherited_through_extends() {
    let (errors, _) = check(&format!(
        "{MAPPER} interface Sub extends Mapper {{ fn tag(self) -> i64; }} fn f(s: Sub) {{}} fn g<S: Sub>(s: S) -> i64 {{ return s.tag(); }} fn main() {{}}"
    ));
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].code, ErrorCode::E0836);
}

#[test]
fn p26_bound_only_interface_as_class_bound() {
    assert_clean(&format!(
        "{MAPPER} class M implements Mapper {{ pub init(self) {{}} pub fn apply<U>(self, f: fn(i64) -> U) -> U {{ return f(2); }} }} class H<X: Mapper> {{ pub m: X; pub init(self, m: X) {{ self.m = m; }} pub fn go(self) -> i64 {{ return self.m.apply(|x| x * 3); }} }} fn main() {{ println(new H(new M()).go()); }}"
    ));
}

#[test]
fn p27_generic_interface_default_body() {
    assert_clean(
        "interface Src { fn get(self) -> i64; fn conv<U>(self, f: fn(i64) -> U) -> U { return f(self.get()); } } class S implements Src { pub init(self) {} pub fn get(self) -> i64 { return 4; } } fn main() { let s = new S(); println(s.conv(|x| x > 1)); }",
    );
}

#[test]
fn p28_generic_default_across_instantiations_rejected() {
    // One diagnostic for the inherited default; no parameter mismatch cascade.
    assert_one(
        "interface P<T> { fn put<U>(self, t: T, u: U) -> U { return u; } } open class A implements P<String> { pub init(self) {} } class B extends A implements P<i64> { pub init(self) { super.init(); } } fn main() {}",
        ErrorCode::E0701,
        "cannot implement interface `P`",
    );
}

#[test]
fn p33_generic_default_independent_of_interface_arguments_is_inherited() {
    assert_clean(
        "interface P<T> { fn put<U>(self, u: U) -> U { return u; } } open class A implements P<String> { pub init(self) {} } class B extends A implements P<i64> { pub init(self) { super.init(); } } fn main() { println(new B().put(3)); }",
    );
}

#[test]
fn p34_inherited_declared_generic_method_for_other_instantiation_rejected() {
    let errors = assert_one(
        "interface P<T> { fn put<U>(self, t: T, u: U) -> U; } open class A implements P<String> { pub init(self) {} pub fn put<U>(self, t: String, u: U) -> U { return u; } } class B extends A implements P<i64> { pub init(self) { super.init(); } } fn main() {}",
        ErrorCode::E0701,
        "inherited method `put` (from `A`) declares its own type parameters, does not match it",
    );
    assert_eq!(errors.labels.len(), 3, "{errors:#?}");
}

#[test]
fn p29_generic_method_in_lambda_and_spawned_task() {
    assert_clean(
        "fn later(b: Box<i64>) -> i64 { return b.map(|x| x + 100).value; } fn main() { let b = new Box(3); let f = |k: i64| b.map(|x| x + k).value; println(f(5)); let t = spawn later(b); println(t.join()); }",
    );
}

#[test]
fn p30_expected_type_drives_inference() {
    // Only the declared result decides `U`: the empty literal binds nothing,
    // so without the expected type the call is uninferable, exactly as for a
    // generic function (`let h: Box<Array<i64>> = wrap([])`).
    let copies = assert_clean(
        "class W { pub init(self) {} pub fn wrap<U>(self, u: U) -> Box<U> { return new Box(u); } } fn main() { let w = new W(); let g: Box<Array<i64>> = w.wrap([]); let s: Box<Array<String>> = new W().wrap([]); g.value.push(1); println(g.value.len() + s.value.len()); }",
    );
    assert_eq!(copies, 2);
    let (errors, _) = check(
        "class W { pub init(self) {} pub fn wrap<U>(self, u: U) -> Box<U> { return new Box(u); } } fn main() { let w = new W(); let g = w.wrap([]); }",
    );
    assert!(
        errors.iter().any(|d| d.code == ErrorCode::E1001),
        "{errors:#?}"
    );
}

#[test]
fn p30c_result_only_parameter_bound_from_the_expected_type() {
    // No argument mentions `U`: the annotation alone decides it, for an
    // instance call, a static call, a generic class receiver and a generic
    // function through the same signature core. Two element types, two
    // copies of `empty`.
    let copies = assert_clean(
        "fn none<T>() -> Array<T> { return []; } fn main() { let u = new Util(); let a: Array<i64> = u.empty(); let b: Array<String> = u.empty(); let c: Array<bool> = Util::make(); let d: Array<f64> = none(); let e: Box<Array<i64>> = Box<i64>::of(u.empty()); a.push(1); b.push(\"x\"); c.push(true); d.push(1.5); println(a.len() + b.len() + c.len() + d.len() + e.value.len()); }",
    );
    // `empty<i64>`, `empty<String>`, `make<bool>`, `of<Array<i64>>`.
    assert_eq!(copies, 4);
    // Without the annotation nothing decides `U`.
    assert_one(
        "fn main() { let u = new Util(); let a = u.empty(); }",
        ErrorCode::E1001,
        "cannot infer",
    );
    // An expected type the result cannot match keeps the E1001.
    assert_one(
        "fn main() { let u = new Util(); let a: i64 = u.empty(); }",
        ErrorCode::E1001,
        "cannot infer",
    );
    // Arguments win over the expected type: `id(1)` binds `U = i64`, so the
    // `String` annotation is an ordinary mismatch, not a rebinding.
    let (errors, _) = check("fn main() { let u = new Util(); let s: String = u.id(1); }");
    assert!(
        errors.iter().all(|d| d.code != ErrorCode::E1001) && !errors.is_empty(),
        "{errors:#?}"
    );
}

#[test]
fn generic_interface_results_preserve_actual_storage_provenance() {
    assert_clean(
        "interface Maker {fn empty<U>(self)->Array<U>;} class Mk implements Maker {pub init(self) {} pub fn empty<U>(self)->Array<U> {return [];}} fn fill<M:Maker>(m:M) {let a:Array<i64> =m.empty(); a.push(1);} fn main() {fill(new Mk());}",
    );
    let (errors, _) = check(
        "interface Maker {fn values(self)->Array<i64>;} class Mk implements Maker {pub data:Array<i64>;pub fn values(self)->Array<i64>{return self.data;}} fn fill<M:Maker>(m:M){let a=m.values();a.push(1);} fn main(){fill(new Mk([0]));}",
    );
    assert!(
        errors.iter().any(|e| e.code == ErrorCode::E0301),
        "{errors:?}"
    );
}

#[test]
fn p30e_result_only_parameter_through_an_interface_bound() {
    // Inside the generic function only the bound's signature is known: the
    // annotation alone decides `U` there, and each concrete instance then
    // calls the class copy with the same binding.
    let copies = assert_clean(
        "interface Maker { fn empty<U>(self) -> Array<U>; } class Mk implements Maker { pub init(self) {} pub fn empty<U>(self) -> Array<U> { return []; } } fn fill<M: Maker>(m: M) -> i64 { let a: Array<i64> = m.empty(); let b: Array<String> = m.empty(); return a.len() + b.len(); } fn main() { println(fill(new Mk())); }",
    );
    // Read the arrays: an interface signature does not promise fresh storage.
    // Method copies `Mk.empty<i64>` and `Mk.empty<String>`.
    assert_eq!(copies, 2);
    assert_one(
        "interface Maker { fn empty<U>(self) -> Array<U>; } fn fill<M: Maker>(m: M) { let a = m.empty(); }",
        ErrorCode::E1001,
        "cannot infer",
    );
}

#[test]
fn p30d_explicit_arguments_decide_a_result_only_method_parameter() {
    let copies = assert_clean(
        "fn main() { let u = new Util(); let a = u.empty<i64>(); let b = Util::make<String>(); let c: Array<i64> = u.empty<i64>(); a.push(1); b.push(\"y\"); println(a.len() + b.len() + c.len()); }",
    );
    // `empty<i64>` once (explicit and annotated calls share it), `make<String>`.
    assert_eq!(copies, 2);
}

#[test]
fn p30b_explicit_arguments_decide_a_result_only_parameter() {
    let copies = assert_clean(
        "class W { pub init(self) {} pub fn wrap<U>(self, u: U) -> Box<U> { return new Box(u); } } fn main() { let w = new W(); let g = w.wrap<Array<i64>>([]); g.value.push(1); println(g.value.len()); }",
    );
    assert_eq!(copies, 1);
}

#[test]
fn p31_verified_generic_method_rejected() {
    let (errors, _) = check(
        "class V { pub init(self) {} @verified pub fn m<U>(self, u: U) -> U { return u; } } fn main() {}",
    );
    assert!(
        errors.iter().any(|d| d.code == ErrorCode::E2631),
        "{errors:#?}"
    );
}

#[test]
fn p32_unrelated_operations_around_generic_calls_stay_clean() {
    assert_clean(
        "fn main() { let a = 1 + 2; let u = new Util(); let b = u.id(a) * 2; println(u.plain(b)); let c = new Box(b); println(c.value + u.id(c).value); }",
    );
}

#[test]
fn p35_interface_method_parameter_shadowing_a_type_rejected() {
    assert_one(
        "interface K { fn put<N>(self, n: N) -> i64; } fn main() {}",
        ErrorCode::E0201,
        "type parameter `N` shadows an existing type or declaration",
    );
}

#[test]
fn p36_generic_class_implements_bound_only_interface() {
    // The class instance's conformance check must not request the generic
    // method template as an ordinary method body; only calls copy it.
    let copies = assert_clean(&format!(
        "{MAPPER} class G<T> implements Mapper {{ pub t: T; pub init(self, t: T) {{ self.t = t; }} pub fn apply<U>(self, f: fn(i64) -> U) -> U {{ return f(4); }} pub fn get(self) -> T {{ return self.t; }} }} fn run<X: Mapper>(m: X) -> String {{ return m.apply(|x| x.to_string()); }} class H<X: Mapper> {{ pub m: X; pub init(self, m: X) {{ self.m = m; }} }} fn main() {{ println(run(new G(true))); println(run<G<String>>(new G(\"s\"))); println(new G(1).get()); println(run(new H(new G(2)).m)); }}"
    ));
    // `apply<String>` on each of `G<bool>`, `G<String>` and `G<i64>`.
    assert_eq!(copies, 3);
}
