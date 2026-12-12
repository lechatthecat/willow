//! References into shared capture cells use the ordinary managed-place ABI.
use super::*;

macro_rules! capture_reference_case {
    ($name:ident, $source:expr, $expected:expr) => {
        #[test]
        fn $name() {
            assert_program_output($source, $expected);
            assert_output_under_gc_stress($source, $expected);
        }
    };
}

capture_reference_case!(
    repeated_and_sibling_reads,
    "fn bump(n: &mut i64) { n = n + 1; } fn main() { let mut n = 0; let read = || n; let inc = || { bump(&mut n); }; inc(); println(read()); n = 40; inc(); println(n); println(read()); }",
    "1\n41\n41\n"
);

capture_reference_case!(
    escaped_cell_and_runnable_example,
    include_str!("../../../example/mutable_capture_references.wi"),
    "1\n2\n"
);

capture_reference_case!(
    nested_environment_forwarding,
    "fn bump(n: &mut i64) { n = n + 1; } fn make() -> fn() -> fn() -> i64 { let mut n = 0; return || { return || { bump(&mut n); return n; }; }; } fn main() { let make_inner = make(); let a = make_inner(); let b = make_inner(); println(a()); gc_collect(); println(b()); println(a()); }",
    "1\n2\n3\n"
);

capture_reference_case!(
    independent_factory_cells,
    "fn bump(n: &mut i64) { n = n + 1; } fn make() -> fn() -> i64 { let mut n = 0; return || { bump(&mut n); return n; }; } fn main() { let a = make(); let b = make(); println(a()); println(a()); println(b()); }",
    "1\n2\n1\n"
);

capture_reference_case!(
    shadowed_binding_and_loop,
    "fn bump(n: &mut i64) { n = n + 1; } fn main() { let mut n = 10; let f = || { for i in 0..3 { bump(&mut n); } if true { let mut n = 100; bump(&mut n); println(n); } }; f(); println(n); }",
    "101\n13\n"
);

capture_reference_case!(
    bool_and_float_widths,
    "fn flip(n: &mut bool) { n = !n; } fn scale(n: &mut f64) { n = n * 2.0; } fn main() { let mut on = false; let mut x = 1.5; let f = || { flip(&mut on); scale(&mut x); }; f(); println(on); println(x); f(); println(on); println(x); }",
    "true\n3.0\nfalse\n6.0\n"
);

capture_reference_case!(
    string_replacement_during_collection,
    "fn replace(s: &mut String) { gc_collect(); s = s + \"!\"; gc_minor_collect(); gc_collect(); } fn make() -> fn() -> String { let mut s = \"hello\"; return || { replace(&mut s); return s; }; } fn main() { let f = make(); gc_collect(); println(f()); println(f()); }",
    "hello!\nhello!!\n"
);

capture_reference_case!(
    array_replacement_during_collection,
    "import std::collections::Array; fn replace(xs: &mut Array<String>) { gc_collect(); xs = [\"new\" + \" value\"]; gc_minor_collect(); } fn main() { let mut xs: Array<String> = [\"old\"]; let f = || { replace(&mut xs); }; gc_collect(); f(); gc_collect(); println(xs[0]); }",
    "new value\n"
);

capture_reference_case!(
    object_rebinding,
    "class Box { pub n: i64; } fn replace(x: &mut Box) { gc_collect(); x = new Box(42); gc_collect(); } fn main() { let mut x = new Box(1); let f = || { replace(&mut x); }; f(); println(x.n); }",
    "42\n"
);

capture_reference_case!(
    forwarding_and_recursion,
    "fn bump(n: &mut i64, depth: i64) { if depth > 0 { bump(&mut n, depth - 1); } n = n + 1; } fn forward(n: &mut i64) { bump(&mut n, 3); } fn main() { let mut n = 1; let f = || { forward(&mut n); }; f(); println(n); }",
    "5\n"
);

capture_reference_case!(
    instance_and_static_methods,
    "class Counter { pub fn bump(self, n: &mut i64) { n = n + 1; } pub static fn add(n: &mut i64) { n = n + 10; } } fn main() { let c = new Counter(); let mut n = 0; let f = || { c.bump(&mut n); Counter::add(&mut n); }; f(); println(n); }",
    "11\n"
);

capture_reference_case!(
    constructor_argument,
    "class Counter { pub n: i64; pub init(self, n: &mut i64) { n = n + 1; self.n = n; } } fn main() { let mut n = 1; let f = || { let c = new Counter(&mut n); return c.n; }; println(f()); println(n); }",
    "2\n2\n"
);

capture_reference_case!(
    indirect_function_argument,
    "fn bump(n: &mut i64) { n = n + 1; } fn main() { let op: fn(&mut i64) -> void = bump; let mut n = 1; let f = || { op(&mut n); }; f(); println(n); }",
    "2\n"
);

capture_reference_case!(
    indirect_closure_argument,
    "fn main() { let delta = 3; let op = |n: &mut i64| { n = n + delta; }; let mut n = 1; let f = || { op(&mut n); }; f(); println(n); }",
    "4\n"
);

capture_reference_case!(
    deferred_cell_reference,
    "fn bump(n: &mut i64) { n = n + 1; } fn main() { let mut n = 1; let f = || { defer { bump(&mut n); } n = 10; }; f(); println(n); }",
    "11\n"
);

capture_reference_case!(
    readonly_reference_observes_write,
    "fn bump(n: &mut i64) { n = n + 1; } fn read(n: &i64) -> i64 { return n; } fn main() { let mut n = 1; let reader = || read(&n); let writer = || { bump(&mut n); }; writer(); println(reader()); }",
    "2\n"
);

capture_reference_case!(
    field_and_element_referents,
    "class Box { pub n: i64; } fn bump(n: &mut i64) { n = n + 1; } fn main() { let x = new Box(1); let xs = [10]; let f = || { bump(&mut x.n); bump(&mut xs[0]); }; f(); println(x.n); println(xs[0]); }",
    "2\n11\n"
);

capture_reference_case!(
    multiple_cells_and_branch,
    "fn pair(a: &mut i64, b: &mut i64) { a = a + 1; b = b + 10; } fn main() { let mut a = 0; let mut b = 0; let f = |yes: bool| { if yes { pair(&mut a, &mut b); } }; f(false); println(a); f(true); println(a); println(b); }",
    "0\n1\n10\n"
);

capture_reference_case!(
    callable_cell_replacement,
    "fn second() -> i64 { return 42; } fn replace(f: &mut fn() -> i64) { f = second; gc_collect(); } fn first() -> i64 { return 1; } fn main() { let mut op: fn() -> i64 = first; let f = || { replace(&mut op); }; f(); println(op()); }",
    "42\n"
);

capture_reference_case!(
    same_task_suspension,
    "fn bump(n: &mut i64) { yield(); gc_collect(); n = n + 1; yield(); } fn main() { let mut n = 0; let f = || { bump(&mut n); }; f(); println(n); }",
    "1\n"
);

capture_reference_case!(
    interface_and_virtual_reference_calls,
    "interface Step { fn bump(self, n: &mut i64); } class Inc implements Step { pub fn bump(self, n: &mut i64) { n = n + 1; } } open class Base { pub open fn bump(self, n: &mut i64) { n = 0; } } class Child extends Base { pub override fn bump(self, n: &mut i64) { n = n + 10; } } fn main() { let step: Step = new Inc(); let child: Base = new Child(); let mut n = 0; let f = || { step.bump(&mut n); child.bump(&mut n); }; f(); println(n); }",
    "11\n"
);

#[test]
fn references_remain_non_values() {
    for body in [
        "return &mut n;",
        "let r = &mut n;",
        "let xs = [&mut n];",
        "let r: &mut i64 = n;",
    ] {
        let source = format!("fn main() {{ let mut n = 0; let f = || {{ {body} }}; }}");
        let (ok, stderr) = compile_with_compiler_env(&source, &PLAIN);
        assert!(!ok && stderr.contains("error"), "{source}\n{stderr}");
    }
}

#[test]
fn interface_pair_rebinding() {
    let source = dispatch_source(
        "fn replace(s: &mut Shape) { gc_collect(); s = new Rect(2, 5); gc_minor_collect(); gc_collect(); } fn main() { let mut s: Shape = new Square(3); let f = || { replace(&mut s); }; f(); println(s.area()); }",
    );
    assert_program_output(&source, "10\n");
    assert_output_under_gc_stress(&source, "10\n");
}

#[test]
fn release_cell_reference_gc() {
    let (out, ok) = compile_and_run_release(
        "fn replace(s: &mut String) { gc_collect(); s = s + \"!\"; gc_minor_collect(); } fn make() -> fn() -> String { let mut s = \"a\"; return || { replace(&mut s); return s; }; } fn main() { let f = make(); println(f()); println(f()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "a!\na!!\n");
}

#[test]
fn capture_cell_reference_survives_relocation() {
    let source = "fn replace(s: &mut String) { gc_collect(); s = s + \"!\"; gc_minor_collect(); gc_collect(); } fn make() -> fn() -> String { let mut s = \"a\"; return || { replace(&mut s); return s; }; } fn main() { let f = make(); gc_collect(); println(f()); println(f()); }";
    for mode in ["minor", "all", "relocate"] {
        let (out, ok) = compile_and_run_gc_stress_mode(source, mode);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "a!\na!!\n", "{mode}");
    }
}

#[test]
fn rejected_capture_reference_forms() {
    for (source, code) in [
        (
            "fn bump(n: &mut i64) {} fn main() { let n = 0; let f = || { bump(&mut n); }; }",
            "E1009",
        ),
        (
            "fn bump(n: &mut i64) {} fn bad(n: &mut i64) -> fn() -> void { return || { bump(&mut n); }; } fn main() {}",
            "E1009",
        ),
        (
            "fn pair(a: &mut i64, b: &mut i64) {} fn main() { let mut n = 0; let f = || { pair(&mut n, &mut n); }; }",
            "E1706",
        ),
        (
            "fn pair(a: &mut i64, b: &i64) {} fn main() { let mut n = 0; let f = || { pair(&mut n, &n); }; }",
            "E1706",
        ),
        (
            "fn bump(n: &mut i64) {} fn main() { let mut n = 0; let f = || { bump(&n); }; }",
            "E1702",
        ),
        (
            "fn bump(n: &mut f64) {} fn main() { let mut n = 0; let f = || { bump(&mut n); }; }",
            "E1705",
        ),
        (
            "fn bump(n: &mut i64) {} fn main() { let mut n = 0; let f = || { defer bump(&mut n); }; }",
            "E0905",
        ),
        (
            "fn write(n: &mut i64) { yield(); n = n + 1; } fn bad() -> Task<void> { let mut n = 0; let f = || { return spawn write(&mut n); }; return f(); } fn main() {}",
            "E1708",
        ),
        (
            "fn bump(n: &mut i64) {} fn run(f: fn() -> void) { f(); } fn main() { let mut n = 0; let f = || { bump(&mut n); }; (spawn run(f)).join(); }",
            "E2402",
        ),
    ] {
        let (ok, stderr) = compile_with_compiler_env(source, &PLAIN);
        assert!(
            !ok && stderr.contains(code),
            "expected {code}: {source}\n{stderr}"
        );
    }
}
