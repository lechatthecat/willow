//! Interface bounds on type parameters through the CLI: diagnostics, runnable
//! programs, bounds across modules, effect contracts on instances, and the
//! semantic queries (type, refs, rename) over bounded call sites.
use super::support::*;

const SHOW: &str = "import std::collections::Array;
interface Show { fn show(self) -> String; }
class N implements Show { pub v: i64; pub init(self, v: i64) { self.v = v; } pub fn show(self) -> String { return \"n\"; } }
class Plain { pub init(self) {} }
";

fn check_stderr(name: &str, body: &str) -> String {
    let project = TestProject::new(name, &[("main.wi", &format!("{SHOW}{body}"))]);
    let output = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{stderr}");
    stderr
}

fn willow(args: &[&str]) -> (String, String, bool) {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(args)
        .test_output()
        .unwrap();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

#[test]
fn inline_and_where_bounds_check_and_run() {
    for body in [
        "fn join<T: Show>(xs: Array<T>) -> String { let mut s = \"\"; for x in xs { s = s + x.show(); } return s; }\nfn main() { println(join([new N(1), new N(2)])); }\n",
        "fn join<T>(xs: Array<T>) -> String where T: Show { let mut s = \"\"; for x in xs { s = s + x.show(); } return s; }\nfn main() { println(join([new N(1), new N(2)])); }\n",
    ] {
        let (out, ok) = compile_and_run(&format!("{SHOW}{body}"));
        assert!(ok, "{body}");
        assert_eq!(out, "nn\n");
    }
}

#[test]
fn unsatisfied_bound_names_interface_and_missing_method() {
    let stderr = check_stderr(
        "bound_unsatisfied",
        "fn join<T: Show>(x: T) -> String { return x.show(); }\nfn main() { println(join(new Plain())); }\n",
    );
    assert_eq!(stderr.matches("error[").count(), 1, "{stderr}");
    assert!(
        stderr.contains(
            "error[E0201]: `Plain` does not implement `Show`, required by bound `T: Show` of function `join`"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("`Plain` has no method `fn show(self) -> String` required by `Show`"),
        "{stderr}"
    );
    assert!(stderr.contains("class Plain implements Show"), "{stderr}");
    assert!(!stderr.contains("bounds are not supported"), "{stderr}");
}

#[test]
fn method_call_on_unbounded_parameter_suggests_a_bound() {
    let stderr = check_stderr(
        "bound_method_call",
        "fn join<T>(x: T) -> String { return x.show(); }\nfn main() { println(join(new N(1))); }\n",
    );
    assert!(
        stderr.contains("error[E0350]: type parameter `T` has no method `show`"),
        "{stderr}"
    );
    assert!(stderr.contains("`<T: Show>`"), "{stderr}");
    assert!(stderr.contains("`show: fn(T) -> String`"), "{stderr}");
}

#[test]
fn generic_bounds_example_runs() {
    let (out, ok) = compile_and_run(include_str!("../../example/generic_bounds.wi"));
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "9\npear\nv1.10\n1 4 5 \napple fig pear \nv1.9 v1.10 v2.0 \nc 3\nv0.7\n"
    );
}

#[test]
fn generic_interface_alternatives_example_runs() {
    let (out, ok) = compile_and_run(include_str!(
        "../../example/generic_interface_alternatives.wi"
    ));
    assert!(ok, "{out}");
    assert_eq!(out, "(1,2) willow \n(3,4) \n10 20 30 \n");
}

const ORD: &str = "module ord;
pub interface Rank<T> { fn rank(self, other: T) -> i64; }
pub interface Label { fn label(self) -> String; }
";

const ALGO: &str = "module algo;
import ord::Rank;
import ord;
pub fn top<T: Rank<T>>(a: T, b: T) -> T {
    if a.rank(b) >= 0 { return a; }
    return b;
}
pub fn biggest<T: Comparable<T>>(a: T, b: T) -> T {
    if a.compare_to(b) >= 0 { return a; }
    return b;
}
pub fn tag<T: ord::Label>(x: T) -> String { return \"[\" + x.label() + \"]\"; }
pub class Keeper<T: Rank<T>> {
    pub best: T;
    pub init(self, first: T) { self.best = first; }
    pub fn offer(&mut self, x: T) { self.best = top(self.best, x); }
}
pub enum Maybe<T: ord::Label> { Some(T), None }
";

#[test]
fn bounds_work_across_modules() {
    let project = TestProject::new(
        "bounds_modules",
        &[
            ("ord.wi", ORD),
            ("algo.wi", ALGO),
            (
                "main.wi",
                "import ord::Rank;
import ord::Label;
import algo::top;
import algo::biggest;
import algo::tag;
import algo::Keeper;
import algo::Maybe;
class Item implements Rank<Item>, Label {
    pub v: i64;
    pub init(self, v: i64) { self.v = v; }
    pub fn rank(self, other: Item) -> i64 { return self.v - other.v; }
    pub fn label(self) -> String { return \"item\"; }
}
fn main() {
    println(top(new Item(2), new Item(7)).v);
    println(biggest(\"a\", \"q\"), biggest(3, 1));
    println(tag(new Item(1)));
    let k = new Keeper<Item>(new Item(4));
    k.offer(new Item(9));
    k.offer(new Item(1));
    println(k.best.v);
    let m = Maybe::Some(new Item(1));
    println(match m { Maybe::Some(x) => x.label(), Maybe::None => \"none\" });
}
",
            ),
        ],
    );
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let run = project.run();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "7\nq 3\n[item]\n9\nitem\n"
    );
}

#[test]
fn imported_bounds_reject_unsatisfying_arguments() {
    let project = TestProject::new(
        "bounds_modules_bad",
        &[
            ("ord.wi", ORD),
            ("algo.wi", ALGO),
            (
                "main.wi",
                "import algo::top;
import algo::Keeper;
import algo::Maybe;
fn main() {
    println(top(1, 2));
    let k = new Keeper<String>(\"a\");
    let m = Maybe::Some(3);
    let n: Maybe<bool> = Maybe::None;
}
",
            ),
        ],
    );
    let output = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    for expected in [
        "`i64` does not implement `ord::Rank<i64>`",
        "`String` does not implement `ord::Rank<String>`",
        "`i64` does not implement `ord::Label`, required by bound `T: ord::Label` of enum `algo::Maybe`",
        "`bool` does not implement `ord::Label`",
    ] {
        assert!(stderr.contains(expected), "{expected}\n{stderr}");
    }
    assert_eq!(stderr.matches("error[").count(), 4, "{stderr}");
}

const EFFECTS: &str = "interface Rank<T> { fn rank(self, o: T) -> i64; }
class A implements Rank<A> { pub v: i64; pub init(self, v: i64) { self.v = v; } pub fn rank(self, o: A) -> i64 { return self.v - o.v; } }
class Loud implements Rank<Loud> { pub init(self) {} pub fn rank(self, o: Loud) -> i64 { println(\"io\"); return 0; } }
fn top<T: Rank<T>>(a: T, b: T) -> T { if a.rank(b) >= 0 { return a; } return b; }
";

#[test]
fn effect_contracts_judge_each_instance_through_its_concrete_method() {
    let quiet = format!(
        "{EFFECTS}@effects(no_io)\nfn quiet(a: A, b: A) -> A {{ return top(a, b); }}\nfn main() {{ println(quiet(new A(1), new A(2)).v); }}\n"
    );
    let (out, ok) = compile_and_run(&quiet);
    assert!(ok);
    assert_eq!(out, "2\n");

    let project = TestProject::new(
        "bounds_effects",
        &[(
            "main.wi",
            &format!(
                "{EFFECTS}@effects(no_io)\nfn loud(a: Loud, b: Loud) -> Loud {{ return top(a, b); }}\nfn main() {{ loud(new Loud(), new Loud()); }}\n"
            ),
        )],
    );
    let output = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("Loud::rank"), "{stderr}");
    assert!(!stderr.contains("unresolved call target"), "{stderr}");
}

#[test]
fn semantic_queries_show_and_follow_bounds() {
    let path = temp_path(format!("willow_bound_queries_{}.wi", unique_test_id()));
    std::fs::write(
        &path,
        format!("{EFFECTS}fn main() {{ println(top(new A(1), new A(2)).v); }}\n"),
    )
    .unwrap();
    let stem = std::path::Path::new(&path)
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let (out, err, ok) = willow(&["type", "top", "--source", &path]);
    assert!(ok, "{err}");
    assert!(out.contains("Type: fn<T: Rank<T>>(T, T) -> T"), "{out}");

    let method = format!("{stem}::Rank::rank");
    let (out, err, ok) = willow(&["refs", &method, "--kind", "method", "--source", &path]);
    assert!(ok, "{err}");
    assert!(out.contains(":4:") && out.contains("call"), "{out}");

    let (out, err, ok) = willow(&[
        "rename",
        &method,
        "order",
        "--kind",
        "method",
        "--dry-run",
        "--diff",
        "--source",
        &path,
    ]);
    assert!(ok, "{err}");
    assert!(
        out.contains("+fn top<T: Rank<T>>(a: T, b: T) -> T { if a.order(b)"),
        "{out}"
    );
    assert!(out.contains("0 unresolved"), "{out}");

    let interface = format!("{stem}::Rank");
    let (out, err, ok) = willow(&[
        "rename",
        &interface,
        "Order",
        "--kind",
        "interface",
        "--dry-run",
        "--diff",
        "--source",
        &path,
    ]);
    assert!(ok, "{err}");
    assert!(out.contains("+fn top<T: Order<T>>"), "{out}");
    let _ = std::fs::remove_file(&path);
}
