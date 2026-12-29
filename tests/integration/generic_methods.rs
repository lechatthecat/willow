//! Methods with their own type parameters, compiled and run end to end:
//! inference and explicit arguments, static and inherited methods, bounds,
//! bound-only interfaces, generic interface defaults, lambdas, tasks and
//! calls across modules.
use super::support::*;

#[track_caller]
fn runs(source: &str, expected: &str) {
    let (output, ok) = compile_and_run(source);
    assert!(ok, "{output}");
    assert_eq!(output, expected);
}

#[test]
fn inferred_explicit_and_static_generic_methods_run() {
    runs(
        r#"import std::collections::Array;
class Box<T> {
    pub value: T;
    pub init(self, value: T) { self.value = value; }
    pub fn map<U>(self, f: fn(T) -> U) -> Box<U> {
        return new Box(f(self.value));
    }
}
class Util {
    pub init(self) {}
    pub static fn pair<A: Display, B: Display>(a: A, b: B) -> String {
        return a.to_string() + "/" + b.to_string();
    }
    pub fn first<U>(self, xs: Array<U>) -> U {
        return xs[0];
    }
}
fn main() {
    let b = new Box(3);
    let c = b.map(|x| "v" + x.to_string());
    println(c.value);
    let d = b.map<f64>(|x| 1.5);
    println(d.value);
    println(Util::pair(1, "x"));
    println(Util::pair<i64, bool>(2, true));
    let u = new Util();
    println(u.first([7, 8]));
}
"#,
        "v3\n1.5\n1/x\n2/true\n7\n",
    );
}

#[test]
fn generic_methods_compose_with_classes_inheritance_lambdas_and_tasks() {
    runs(
        r#"import std::collections::Array;
class Box<T> {
    pub value: T;
    pub init(self, value: T) { self.value = value; }
    pub fn map<U>(self, f: fn(T) -> U) -> Box<U> {
        return new Box(f(self.value));
    }
    pub fn twice<U>(&mut self, f: fn(T) -> U) -> Array<U> {
        let a = self.map<U>(f);
        return [a.value, f(self.value)];
    }
    pub fn show<U>(self, u: U) -> String where U: Display {
        return u.to_string();
    }
    pub static fn of<U>(u: U) -> Box<U> {
        return new Box(u);
    }
}
open class Base {
    pub init(self) {}
    pub fn wrap<U>(self, u: U) -> Array<U> { return [u]; }
}
class Sub extends Base {
    pub init(self) { super.init(); }
}
fn generic_use<T>(b: Box<T>, t: T) -> Box<T> {
    return b.map<T>(|x| t);
}
fn count<U>(n: i64, u: U) -> i64 {
    if n == 0 { return 0; }
    return 1 + count(n - 1, u);
}
fn later(b: Box<i64>) -> i64 {
    return b.map(|x| x + 100).value;
}
fn main() {
    let b = new Box(3);
    println(b.twice(|x| x * 10).len());
    println(b.show(2.5));
    println(Box<i64>::of("s").value);
    println(Box<bool>::of<i64>(9).value);
    let s = new Sub();
    println(s.wrap(true).len());
    println(generic_use(b, 42).value);
    let f = |k: i64| b.map(|x| x + k).value;
    println(f(5));
    let e: Box<f64> = b.map(|x| 0.5);
    println(e.value);
    let t = spawn later(b); println(t.join());
    println(count(3, b));
}
"#,
        "2\n2.5\ns\n9\n1\n42\n8\n0.5\n103\n3\n",
    );
}

#[test]
fn bound_only_interface_dispatches_through_bounds() {
    runs(
        r#"import std::collections::Array;
interface Mapper {
    fn apply<U>(self, f: fn(i64) -> U) -> U;
}
interface Sub extends Mapper { fn tag(self) -> i64; }
class Num implements Sub {
    pub v: i64;
    pub init(self, v: i64) { self.v = v; }
    pub fn apply<U>(self, f: fn(i64) -> U) -> U { return f(self.v); }
    pub fn tag(self) -> i64 { return 1; }
}
fn c<M: Sub>(m: M) -> i64 { return m.tag() + m.apply(|x| x); }
fn main() {
    println(c(new Num(4))); println(main2());
}
class Holder<M: Mapper> {
    pub m: M;
    pub init(self, m: M) { self.m = m; }
    pub fn go(self) -> String { return self.m.apply(|x| "h" + x.to_string()); }
}
fn main2() -> String { return new Holder(new Num(8)).go(); }
"#,
        "5\nh8\n",
    );
}

#[test]
fn generic_interface_defaults_are_inherited_and_monomorphized() {
    runs(
        r#"interface Source {
    fn get(self) -> i64;
    fn convert<U>(self, f: fn(i64) -> U) -> U { return f(self.get()); }
    fn twice<U>(self, f: fn(i64) -> U) -> String where U: Display {
        return self.convert(f).to_string() + self.convert(f).to_string();
    }
}
open class A implements Source {
    pub init(self) {}
    pub fn get(self) -> i64 { return 4; }
}
class B extends A {
    pub init(self) { super.init(); }
}
fn use_it<S: Source>(s: S) -> String { return s.convert(|x| "u" + x.to_string()); }
fn main() {
    let a = new A();
    println(a.convert(|x| x + 1));
    println(a.twice(|x| x * 2));
    let b = new B();
    println(b.convert(|x| x > 3));
    println(use_it(b));
    println(use_it(a));
}
"#,
        "5\n88\ntrue\nu4\nu4\n",
    );
}

#[test]
fn generic_method_called_from_another_module() {
    let project = TestProject::new(
        "generic_methods_modules",
        &[
            (
                "util.wi",
                r#"pub fn ident<T>(x: T) -> T { return x; }
pub class Num {
    v: i64;
    pub init(self, v: i64) { self.v = v; }
    pub fn apply<U>(self, f: fn(i64) -> U) -> U { return f(self.v); }
}
"#,
            ),
            (
                "main.wi",
                r#"import util;
fn main() {
    println(util::ident(4));
    let n = new util::Num(3);
    println(n.apply(|x| x + 1));
}
"#,
            ),
        ],
    );
    let checked = project.check("main.wi");
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let built = project.compile("main.wi");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = project.run();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "4\n4\n");
}

#[test]
fn equal_method_arguments_on_different_owner_instances_run() {
    runs(
        r#"class Box<T> {
    pub value: T;
    pub init(self, value: T) { self.value = value; }
    pub fn map<U>(self, f: fn(T) -> U) -> Box<U> { new Box(f(self.value)) }
}
fn main() {
    let a = new Box(1);
    let b = new Box("s");
    let c = new Box(true);
    println(a.map(|x| 7).value);
    println(b.map(|x| 8).value);
    println(c.map(|x| 9).map(|y| y + 1).value);
}
"#,
        "7\n8\n10\n",
    );
}

#[track_caller]
fn check_fails_with(name: &str, source: &str, needles: &[&str]) {
    let project = TestProject::new(name, &[("main.wi", source)]);
    let checked = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&checked.stderr);
    assert!(!checked.status.success(), "{stderr}");
    for needle in needles {
        assert!(stderr.contains(needle), "{needle}: {stderr}");
    }
}

#[test]
fn effect_contracts_are_checked_on_generic_methods() {
    check_fails_with(
        "generic_methods_effects",
        r#"
class Util {
    pub init(self) {}
    @effects(no_io)
    pub fn quiet<U>(self, u: U) -> U { return u; }
    @effects(no_io)
    pub fn loud<U>(self, u: U) -> U { println(1); return u; }
}
fn main() {
    let u = new Util();
    println(u.quiet(1));
    println(u.loud(2));
}
"#,
        &["E2610", "`Util::loud`"],
    );
}

#[test]
fn read_only_array_parameters_hold_in_generic_methods() {
    check_fails_with(
        "generic_methods_read_only",
        r#"
import std::collections::Array;
class Util {
    pub init(self) {}
    pub fn poke<U>(self, xs: Array<U>, u: U) { xs[0] = u; }
}
fn main() {
    let u = new Util();
    u.poke([1, 2], 5);
}
"#,
        &["E0301", "read-only array argument"],
    );
}

#[test]
fn task_sharing_rules_apply_to_generic_method_arguments() {
    check_fails_with(
        "generic_methods_send_sync",
        r#"
import std::collections::Array;
class Util {
    pub init(self) {}
    pub fn run<U>(self, u: U) -> i64 { return 1; }
}
fn go<U>(u: U) -> i64 { let x = new Util(); return x.run(u); }
fn main() {
    let xs = [1, 2];
    let t = spawn go(xs);
    println(t.join());
    let u = new Util();
    let f = || u.run(xs);
    println(f());
}
"#,
        &["E2408"],
    );
}

#[test]
fn bound_only_interface_value_use_is_reported_by_the_cli() {
    check_fails_with(
        "generic_methods_bound_only",
        r#"
interface Mapper { fn apply<U>(self, f: fn(i64) -> U) -> U; }
fn keep(m: Mapper) {}
fn main() {}
"#,
        &["E0836", "can be used only as a generic bound"],
    );
}

#[test]
fn ai_queries_see_generic_methods_and_their_calls() {
    let source = "class Box<T> {\n    pub value: T;\n    pub init(self, value: T) { self.value = value; }\n    pub fn map<U>(self, f: fn(T) -> U) -> Box<U> { new Box(f(self.value)) }\n}\nfn main() {\n    let b = new Box(3);\n    println(b.map(|x| x + 1).value);\n    println(b.map<f64>(|x| 0.5).value);\n}\n";
    let path = temp_path(format!(
        "willow_generic_method_queries_{}.wi",
        unique_test_id()
    ));
    std::fs::write(&path, source).unwrap();
    let query = |command: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_willow"))
            .args([command, "Box::map", "--source", &path, "--format", "json"])
            .test_output()
            .unwrap();
        assert!(output.status.success(), "{command}: {output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let symbol = query("symbol");
    assert_eq!(
        symbol["result"]["type_display"], "fn<U>(fn(T) -> U) -> Box<U>",
        "{symbol}"
    );
    let refs = query("refs");
    let calls = refs["result"]["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["role"] == "call")
        .count();
    assert_eq!(calls, 2, "{refs}");
    let _ = std::fs::remove_file(&path);
}

const BOUNDED_SHAPES: &str = r#"pub interface Tag { fn tag(self) -> i64; }
pub interface Mapper {
    fn apply<U: Tag>(self, u: U) -> U;
    fn label<U>(self, u: U) -> String where U: Tag { return "t" + u.tag().to_string(); }
}
pub class Num implements Mapper {
    pub v: i64;
    pub init(self, v: i64) { self.v = v; }
    pub fn apply<W: Tag>(self, u: W) -> W { return u; }
}
"#;

/// An imported interface's generic methods keep their own type parameters
/// and have their bounds qualified to the declaring module, so a bound local
/// to that module resolves in the importer: in requirements, implementations,
/// inherited defaults and calls through a bound.
#[test]
fn imported_generic_interface_methods_with_module_local_bounds_run() {
    let project = TestProject::new(
        "generic_methods_bounded_modules",
        &[
            ("shapes.wi", BOUNDED_SHAPES),
            (
                "main.wi",
                r#"import shapes;
class T implements shapes::Tag {
    pub init(self) {}
    pub fn tag(self) -> i64 { return 5; }
}
class M implements shapes::Mapper {
    pub init(self) {}
    pub fn apply<V: shapes::Tag>(self, u: V) -> V { return u; }
}
fn run<X: shapes::Mapper>(m: X) -> i64 { return m.apply(new T()).tag() + 1; }
fn main() {
    println(run(new M()));
    println(run(new shapes::Num(2)));
    println(new M().label(new T()));
    println(new shapes::Num(3).apply(new T()).tag());
}
"#,
            ),
        ],
    );
    let checked = project.check("main.wi");
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let built = project.compile("main.wi");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = project.run();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "6\n6\nt5\n5\n");
}

#[test]
fn imported_interface_method_parameter_cannot_shadow_a_module_type() {
    let shapes = BOUNDED_SHAPES.replace(
        "pub interface Mapper",
        "pub class U { pub v: i64; }\npub interface Mapper",
    );
    let project = TestProject::new(
        "generic_methods_bounded_shadow",
        &[
            ("shapes.wi", shapes.as_str()),
            ("main.wi", "import shapes;\nfn main() {}\n"),
        ],
    );
    let checked = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&checked.stderr);
    assert!(!checked.status.success(), "{stderr}");
    assert!(
        stderr.contains("type parameter `U` shadows an existing type or declaration"),
        "{stderr}"
    );
    assert!(!stderr.contains("shapes::U"), "{stderr}");
}

/// A generic class implementing a bound-only interface: its conformance
/// check queues no body of the generic method template, every instance
/// satisfies the bound, and only calls copy `apply`.
#[test]
fn generic_class_implementing_bound_only_interface_runs() {
    runs(
        r#"import std::collections::Array;
interface Mapper { fn apply<U>(self, f: fn(i64) -> U) -> U; }
class G<T> implements Mapper {
    pub t: T;
    pub init(self, t: T) { self.t = t; }
    pub fn apply<U>(self, f: fn(i64) -> U) -> U { return f(4); }
    pub fn get(self) -> T { return self.t; }
}
class H<X: Mapper> {
    pub m: X;
    pub init(self, m: X) { self.m = m; }
    pub fn go(self) -> i64 { return self.m.apply(|x| x * 10); }
}
fn run<M: Mapper>(m: M) -> String { return m.apply(|x| "r" + x.to_string()); }
fn id<X>(x: X) -> X { return x; }
class W {
    pub init(self) {}
    pub fn wrap<U>(self, u: U) -> G<U> { return new G(u); }
}
fn main() {
    println(run(new G(true)));
    println(run<G<String>>(new G("s")));
    println(new H(new G(1.5)).go());
    println(id<G<bool>>(new G(false)).get());
    let w = new W();
    let g: G<Array<i64>> = w.wrap([]);
    g.t.push(7);
    println(g.t.len());
    println(w.wrap<Array<String>>([]).t.len());
}
"#,
        "r4\nr4\n40\nfalse\n1\n0\n",
    );
}

/// A caller's private generic class instance is a type argument of a
/// provider's generic function: through inference, explicitly, through an
/// interface bound and through a bound-only interface. The argument type is
/// resolved where the caller wrote it, so the provider's file never decides
/// its visibility.
#[test]
fn caller_private_generic_class_instances_satisfy_provider_generic_functions() {
    let project = TestProject::new(
        "generic_methods_private_generic_arguments",
        &[
            (
                "shapes.wi",
                r#"pub interface Sh { fn show(self) -> String; }
pub interface Mapper { fn apply<U>(self, u: U) -> U; }
pub fn run<X: Sh>(x: X) -> String { return x.show(); }
pub fn twice<X: Mapper>(x: X) -> i64 { return x.apply(20) + x.apply(1); }
pub fn id<X>(x: X) -> X { return x; }
"#,
            ),
            (
                "main.wi",
                r#"import shapes;
class H<T> implements shapes::Sh, shapes::Mapper {
    pub v: T;
    pub init(self, v: T) { self.v = v; }
    pub fn show(self) -> String { return "h"; }
    pub fn apply<U>(self, u: U) -> U { return u; }
}
fn main() {
    println(shapes::run(new H(true)));
    println(shapes::run<H<bool>>(new H(false)));
    println(shapes::twice(new H("s")));
    println(shapes::id(new H(7)).v);
    let a: H<i64> = shapes::id(new H(8));
    println(a.v);
}
"#,
            ),
        ],
    );
    let checked = project.check("main.wi");
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let built = project.compile("main.wi");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = project.run();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "h\nh\n21\n7\n8\n");
}

#[test]
fn result_only_interface_method_parameters_follow_the_annotation_through_a_bound() {
    // `makers` declares the bound and a function inferring through it, `mk`
    // the implementing class, and `user` (no templates of its own) passes an
    // `mk::Mk` to `makers::fill`. Each unit sees `Mk` from its own side, and
    // every copy of `empty` stays callable through each of them.
    let project = TestProject::new(
        "generic_methods_result_only_bound",
        &[
            (
                "makers.wi",
                r#"import std::collections::Array;
pub interface Maker {
    fn empty<U>(self) -> Array<U>;
}
pub fn fill<M: Maker>(m: M) -> i64 {
    let a: Array<i64> = m.empty();
    let b: Array<String> = m.empty();
    a.push(4);
    b.push("x");
    b.push("y");
    return a[0] + b.len();
}
"#,
            ),
            (
                "mk.wi",
                r#"import std::collections::Array;
import makers;
pub class Mk implements makers::Maker {
    pub init(self) {}
    pub fn empty<U>(self) -> Array<U> { return []; }
}
"#,
            ),
            (
                "user.wi",
                r#"import makers;
import mk;
pub fn use_it() -> i64 { return makers::fill(new mk::Mk()); }
"#,
            ),
            (
                "main.wi",
                r#"import std::collections::Array;
import makers;
import mk;
import user;
class Local implements makers::Maker {
    pub init(self) {}
    pub fn empty<U>(self) -> Array<U> { return []; }
}
fn local<M: makers::Maker>(m: M) -> i64 {
    let c: Array<bool> = m.empty();
    c.push(true);
    return c.len();
}
fn main() {
    println(user::use_it());
    println(local(new mk::Mk()));
    println(makers::fill(new Local()) + local(new Local()));
}
"#,
            ),
        ],
    );
    let built = project.compile("main.wi");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = project.run();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "6\n1\n7\n");
}

#[test]
fn imported_generic_method_signatures_keep_collection_spellings() {
    // The caller does not import `Array`: the provider's `Array<U>` result
    // is its own spelling, as for a nongeneric method returning `Array<i64>`.
    let project = TestProject::new(
        "generic_methods_imported_collection_results",
        &[
            (
                "mk.wi",
                r#"import std::collections::Array;
pub class Mk {
    pub init(self) {}
    pub fn nums(self) -> Array<i64> { return [1, 2]; }
    pub fn empty<U>(self) -> Array<U> { return []; }
    pub fn pair<U>(self, a: U, b: U) -> Array<U> { return [a, b]; }
}
"#,
            ),
            (
                "main.wi",
                r#"import mk;
fn main() {
    let m = new mk::Mk();
    let d = m.empty<i64>();
    d.push(3);
    let p = m.pair("a", "b");
    println(d.len() + m.nums().len() + p.len());
    println(p[1]);
}
"#,
            ),
        ],
    );
    let built = project.compile("main.wi");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = project.run();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "5\nb\n");
}

#[test]
fn cloned_default_lambdas_keep_concrete_values_and_effects_in_both_orders() {
    let declarations = r#"
interface Source {
    fn get(self) -> i64;
    fn convert<U>(self, f: fn(i64) -> U) -> U {
        let nested = |x: i64| f(x);
        return nested(self.get());
    }
}
class A implements Source { pub fn get(self) -> i64 { return 1; } }
class B implements Source { pub fn get(self) -> i64 { return 2; } }
fn label<S: Source>(s: S) -> String {
    return s.convert(|x| { let inner = |n: i64| "v" + n.to_string(); return inner(x); });
}
@effects(no_io)
fn quiet<S: Source>(s: S) -> String { return label(s); }
"#;
    for (first, second, expected) in [("A", "B", "v1\nv2\n"), ("B", "A", "v2\nv1\n")] {
        let main = format!(
            "fn main() {{ println(quiet(new {first}())); println(quiet(new {second}())); }}"
        );
        runs(&format!("{declarations}\n{main}"), expected);
        let noisy = declarations.replace("return 2;", "println(2); return 2;");
        check_fails_with(
            "cloned_default_lambda_effects",
            &format!("{noisy}\n{main}"),
            &["E2610", "B::get"],
        );
    }
}

#[test]
fn concrete_callback_targets_keep_effects_in_both_instance_orders() {
    let declarations = r#"
class A { pub value: i64; }
class B { pub value: i64; }
class Slot<T> {
    pub value: T;
    pub fn apply<U>(self, f: fn(T) -> U) -> U { return f(self.value); }
}
fn first(a: A) -> i64 { return a.value; }
fn second(b: B) -> i64 { println("side"); return b.value; }
@effects(no_io)
fn quiet() -> i64 { return new Slot(new A(11)).apply(first); }
fn loud() -> i64 { return new Slot(new B(22)).apply(second); }
"#;
    for (calls, expected) in [
        ("println(quiet()); println(loud());", "11\nside\n22\n"),
        ("println(loud()); println(quiet());", "side\n22\n11\n"),
    ] {
        let main = format!("fn main() {{ {calls} }}");
        runs(&format!("{declarations}\n{main}"), expected);
        let rejected = declarations.replace("fn loud()", "@effects(no_io) fn loud()");
        check_fails_with(
            "concrete_callback_effects",
            &format!("{rejected}\n{main}"),
            &["E2610", "second"],
        );
    }
}

#[test]
fn generic_method_result_capabilities_are_checked_after_instantiation() {
    for imported in [false, true] {
        for (result, accepted) in [("[1]", true), ("self.row", false)] {
            for (mode, argument) in [("", "m"), ("&", "&m")] {
                let provider = format!(
                    "import std::collections::Array;pub interface Read{{fn rows(self)->Array<i64>;}}pub class Item implements Read{{pub row:Array<i64>;pub fn rows(self)->Array<i64>{{{result}}}}}pub fn modify<T:Read>(x:{mode}T){{let a=x.rows();a[0]=2;}}"
                );
                let main = format!("fn main(){{let m=new Item([1]);modify({argument});}}");
                let local = format!("{provider}{main}");
                let imported_main = format!("import provider::{{Item,modify}};{main}");
                let files = if imported {
                    vec![
                        ("provider.wi", provider.as_str()),
                        ("main.wi", imported_main.as_str()),
                    ]
                } else {
                    vec![("main.wi", local.as_str())]
                };
                let project = TestProject::new("generic_result_capabilities", &files);
                let output = project.check("main.wi");
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.success(),
                    accepted,
                    "imported={imported} mode={mode} result={result}: {stderr}"
                );
                if !accepted {
                    assert!(stderr.contains("E0301"), "{stderr}");
                }
            }
        }
    }
}
