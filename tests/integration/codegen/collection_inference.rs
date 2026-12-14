use super::*;

#[test]
fn map_inference_from_insert() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Map;
fn main() {
    let m = Map::new();
    println(m.len());
    m.insert("k", 3);
    println(m.get("k").unwrap());
}
"#,
    );
    assert!(ok);
    assert_eq!(out, "0\n3\n");
}

#[test]
fn map_inference_preserves_types_and_shadowing() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Map;
fn main() {
    let m = Map::new();
    if true {
        let m = Map::new();
        m.insert(7, "inner");
        println(m.get(7).unwrap());
    }
    m.insert("outer", 42);
    println(m.get("outer").unwrap());
    let n = Map::new();
    n.insert(1, "value");
    println(n.get(1).unwrap());
}
"#,
    );
    assert!(ok);
    assert_eq!(out, "inner\n42\nvalue\n");
}

#[test]
fn map_inference_rejects_conflicting_insertions() {
    for insertion in ["m.insert(1, 2);", "m.insert(\"b\", \"bad\");"] {
        let source = format!(
            r#"import std::collections::Map;
fn main() {{ let m = Map::new(); m.insert("a", 1); {insertion} }}"#
        );
        assert_compile_error_contains(&source, &["error[E0201]", "map"]);
    }
}

#[test]
fn map_inference_requires_evidence_for_empty_map() {
    assert_compile_error_contains(
        "import std::collections::Map; fn main() { let m = Map::new(); println(m.len()); }",
        &["error[E1001]", "cannot infer map key and value types"],
    );
}

#[test]
fn map_inference_works_in_async_body() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Map;
fn number() -> i64 { return 3; }
fn main() {
    let m = Map::new();
    m.insert("k", number());
    println(m.get("k").unwrap());
}
"#,
    );
    assert!(ok);
    assert_eq!(out, "3\n");
}

#[test]
fn map_inference_reports_early_content_use() {
    assert_compile_error_contains(
        r#"import std::collections::Map;
fn main() { let m = Map::new(); m.get("k"); m.insert("k", 3); }"#,
        &["error[E1001]", "before key and value types are known"],
    );
}

#[test]
fn map_inference_insertion_in_nested_scope() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Map;
fn main() {
    let m = Map::new();
    if true { m.insert("k", 3); }
    println(m.get("k").unwrap());
}
"#,
    );
    assert!(ok);
    assert_eq!(out, "3\n");
}

// empty literal arguments must retain their parameter type.
#[test]
fn contextual_empty_array_arguments() {
    let source = r#"
import std::collections::Array;
fn work(xs: Array<i64>, n: i64) -> i64 { return xs.len() + n; }
fn strings(xs: Array<String>) -> i64 { return xs.len(); }
fn make() -> Array<i64> { return []; }
fn main() {
    println(work([], 4096));
    let xs: Array<i64> = [];
    println(work(xs, 7));
    println(strings([]));
    println(work(true ? [] : [], 8));
    println(work(make(), 9));
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "contextual empty arrays must compile and run: {out}");
        assert_eq!(out, "4096\n7\n0\n8\n9\n");
    }
}

#[test]
fn contextual_empty_array_rejects_non_array_parameter() {
    assert_compile_error_contains(
        "fn work(x: i64) {} fn main() { work([]); }",
        &["error[E0201]"],
    );
}

#[test]
fn contextual_empty_array_allocation_sites_scale_linearly() {
    // The bundled `Array` methods own a fixed number of literal sites.
    let mut library_sites = None;
    for sites in [1, 8, 32, 128] {
        let mut source = String::from(
            "import std::collections::Array; \
             fn work(xs: Array<i64>) -> i64 { return xs.len(); } \
             fn batch(flag: bool) {",
        );
        for _ in 0..sites {
            source.push_str("println(work(flag ? [] : []));");
        }
        source.push_str("} fn main() { batch(true); }");
        let names = compile_and_collect_panic_events_mode(&source, &[], false);
        let allocations = names
            .iter()
            .filter(|name| *name == "array_literal_allocation")
            .count();
        let library = *library_sites.get_or_insert(allocations - sites * 2);
        assert_eq!(allocations, sites * 2 + library);
        println!("sites={sites} literal_allocations={allocations}");
    }
}

#[test]
fn freeze_inference_native() {
    let source = include_str!("../../../tests/regressions/freeze_inference.wi");
    for source in [
        source.to_string(),
        source.replace("fn main() {", "fn main() { yield();"),
    ] {
        for run in [compile_and_run, compile_and_run_release] {
            let (out, ok) = run(&source);
            assert!(ok, "{out}");
            assert_eq!(out, "0\n0\n0\n0\n1\n7\n42\n0\n0\n");
        }
    }
}

#[test]
fn freeze_inference_allocation_sites_scale_linearly() {
    let mut shared_array_sites = None;
    for n in [1, 8, 32, 128] {
        let mut source = String::from(
            "import std::collections::Array; import std::collections::Map; fn a(xs: FrozenArray<i64>) { println(xs.len()); } fn m(xs: FrozenMap<String, i64>) { println(xs.len()); } fn main() {",
        );
        source.push_str(&"a(Array::new().freeze()); m(Map::new().freeze());".repeat(n));
        source.push('}');
        let relocations = compile_and_collect_relocations_by_function(&source, &[], false);
        let names: Vec<_> = relocations
            .iter()
            .filter(|(owner, _)| owner != "data" && !owner.ends_with("$init$run"))
            .map(|(_, name)| name)
            .collect();
        // Allocation/copy live in shared source specializations. Callsites grow
        // linearly, but neither source body is duplicated per consumer call.
        let shared = ["willow_array_new_literal", "willow_array_copy"]
            .map(|symbol| names.iter().filter(|name| name.as_str() == symbol).count());
        assert!(shared.iter().all(|count| *count > 0));
        assert_eq!(*shared_array_sites.get_or_insert(shared), shared);
        for method in [".new", ".freeze"] {
            let count = names
                .iter()
                .filter(|name| name.contains("Array") && name.ends_with(method))
                .count();
            assert_eq!(count, n, "Array{method}/{n}");
            let adapters = relocations
                .iter()
                .filter(|(owner, name)| {
                    owner.ends_with("$init$run") && name.contains("Array") && name.ends_with(method)
                })
                .count();
            assert_eq!(
                adapters, 0,
                "unused Array{method} task adapter must not be emitted"
            );
        }
        for symbol in ["willow_map_new", "willow_map_copy"] {
            let count = names
                .iter()
                .filter(|name| {
                    name.as_str() == symbol
                        || (symbol == "willow_map_new" && name.as_str() == "willow_map_new_local")
                })
                .count();
            assert_eq!(count, n, "{symbol}/{n}");
        }
        println!(
            "freeze sites={n} shared_array_allocations={} shared_array_copies={} source_new_calls={n} source_freeze_calls={n}",
            shared[0], shared[1]
        );
    }
}

#[test]
fn empty_array_binding_task_class_string_annotations() {
    let source = r#"
import std::collections::Array;
class Item { pub value: i64; }
fn worker() -> i64 { return 7; }
fn main() {
    let mut tasks: Array<Task<i64>> = [];
    tasks.push(spawn worker());
    for task in tasks { println(task.join()); }
    let mut items: Array<Item> = [];
    items.push(new Item(9));
    for item in items { println(item.value); }
    let mut strings: Array<String> = [];
    strings.push("hello");
    for s in strings { println(s); }
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "7\n9\nhello\n");
    }
}

// the maximum inline buffer and the first old-generation
// buffer must preserve contents/roots in both optimization modes.
#[test]
fn array_literal_tlab_size_boundary_preserves_elements() {
    for length in [0, 1, 3, 509, 510, 1024] {
        let elements = std::iter::repeat_n("17", length)
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(
            "import std::collections::Array; fn make() -> Array<i64> {{ return [{elements}]; }} \
             fn main() {{ let a=make(); gc_minor_collect(); println(a.len()); {} }}",
            if length == 0 {
                String::new()
            } else {
                format!("println(a[{}]);", length - 1)
            }
        );
        for run in [compile_and_run, compile_and_run_release] {
            let (out, ok) = run(&source);
            assert!(ok, "length={length}: {out}");
            let expected = if length == 0 {
                "0\n".to_string()
            } else {
                format!("{length}\n17\n")
            };
            assert_eq!(out, expected);
        }
    }
}

#[test]
fn enum_array_payload_native() {
    let source = include_str!("../../../tests/regressions/enum_array_payload.wi");
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "0\n1\n0\n0\n0\n0\n0\n");
    }
}

#[test]
fn enum_array_payload_module() {
    let files = [
        (
            "bags.wi",
            "module bags; import std::collections::Array; pub enum Bag { Items(Array<i64>), None } pub fn make() -> Bag { let b = Bag::Items([]); return b; }",
        ),
        (
            "main.wi",
            "import bags; fn main() { let b = bags::make(); match b { bags::Bag::Items(xs) => println(xs.len()), bags::Bag::None => println(-1) } let c = bags::Bag::Items([]); match c { bags::Bag::Items(xs) => println(xs.len()), bags::Bag::None => println(-1) } }",
        ),
    ];
    let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "0\n0\n");
}

#[test]
fn enum_array_payload_uninferred_diagnostic() {
    assert_compile_error_contains(
        "import std::collections::Array; enum Bag<T> { Items(Array<T>) } fn main() { let x = Bag::Items([]); }",
        &["error[E0201]", "type argument for `T` must be a value type"],
    );
}

#[test]
fn enum_array_payload_allocation_scaling() {
    let mut library_sites = None;
    for sites in [1, 8, 32, 128] {
        let mut source = String::from(
            "import std::collections::Array; enum Bag { Items(Array<i64>) } fn main() {",
        );
        for index in 0..sites {
            source.push_str(&format!("let b{index} = Bag::Items([]);"));
        }
        source.push('}');
        let names = compile_and_collect_panic_events_mode(&source, &[], false);
        let allocations = names
            .iter()
            .filter(|name| *name == "array_literal_allocation")
            .count();
        let library = *library_sites.get_or_insert(allocations - sites);
        assert_eq!(allocations, sites + library);
        println!("enum sites={sites} array allocations={allocations}");
    }
}

#[test]
fn enum_array_payload_deep_scaling() {
    for depth in [1, 8, 32, 128] {
        let source = format!(
            "import std::collections::Array; enum Tree {{ Leaf(Array<i64>), Split(Tree) }} fn main() {{ let t = {}Tree::Leaf([]){}; }}",
            "Tree::Split(".repeat(depth),
            ")".repeat(depth)
        );
        let names = compile_and_collect_relocation_targets_all(&source, &[]);
        let allocations = names
            .iter()
            .filter(|name| *name == "willow_array_new_literal")
            .count();
        assert_eq!(allocations, 1);
        println!("enum depth={depth} array allocations={allocations}");
    }
}

#[test]
fn empty_arrays_later_use_native() {
    let source = include_str!("../../../example/empty_array_inference.wi");
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "7\n0\n9\n42\n0\nhello\n");
    }
}

#[test]
fn empty_arrays_later_use_allocation_scaling() {
    let mut shared_sites = None;
    for n in [1, 8, 32, 128] {
        let mut source = String::from("import std::collections::Array; fn main() {");
        for i in 0..n {
            source.push_str(&format!(
                "let xs{i} = []; xs{i}.push(1); println(xs{i}[0]);"
            ));
        }
        source.push('}');
        let names = compile_and_collect_panic_events_mode(&source, &[], false);
        let allocations = names
            .iter()
            .filter(|name| *name == "array_literal_allocation")
            .count();
        let shared = *shared_sites.get_or_insert(allocations - n);
        assert_eq!(allocations, n + shared);
        eprintln!("inferred empty arrays={n} literal_allocations={allocations}");
    }
}

#[test]
fn empty_arrays_later_use_aliases_and_value_branches() {
    let source = r#"
import std::collections::Array;
fn take<T>(xs: Array<T>, value: T) -> i64 { return xs.len(); }
fn set(xs: &mut Array<i64>) { xs = [17]; }
fn main() {
    let xs = [];
    let ys = xs;
    let zs = ys;
    println(zs.len());
    if true { let xs = [true]; ys.push(4); println(xs[0]); }
    println(xs[0]);
    let mut a = true ? [] : [];
    a = [];
    a.push("text");
    println(a[0]);
    let mut b = [];
    let c = match true { true => [], false => [] };
    b = c;
    c.push(9);
    println(b[0]);
    let read = || xs[0];
    println(read());
    let generic = [];
    println(take(generic, 1));
    let mut referenced = [];
    set(&mut referenced);
    println(referenced[0]);
    let mut branches = [];
    branches = true ? [] : [1];
    println(branches.len());
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "0\ntrue\n4\ntext\n9\n4\n0\n17\n0\n");
    }
}

#[test]
fn empty_arrays_resolution_native() {
    let source = r#"
import std::collections::Array;
fn value(xs: &mut Array<i64>) -> i64 { xs.push(7); return 9; }
fn index(xs: &mut Array<i64>) -> i64 { xs.push(11); return 0; }
fn items(xs: Array<i64>) -> Array<i64> { return [13]; }
fn replace(xs: &mut Array<i64>) -> Array<i64> { xs.push(2); return [3]; }
fn main() {
    let mut pushed = [];
    pushed.push(value(&mut pushed));
    println(pushed[0]); println(pushed[1]);
    let mut indexed = [];
    println(indexed[index(&mut indexed)]);
    let mut assigned = [];
    assigned[0] = value(&mut assigned);
    println(assigned[0]);
    let mut replaced = [];
    replaced = replace(&mut replaced);
    println(replaced[0]);
    let branch = [];
    let chosen = true ? branch : items(branch);
    println(chosen.len());
    let matched = [];
    let chosen_match = match true { true => matched, false => items(matched) };
    println(chosen_match.len());
    let nested = [];
    let groups = [nested, items(nested)];
    nested.push(5);
    gc_minor_collect();
    println(groups[0][0]); println(groups[1][0]);
    let annotated = [];
    let known: Array<Array<i64>> = [annotated];
    annotated.push(17);
    println(known[0][0]);
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "7\n9\n11\n9\n3\n0\n0\n5\n13\n17\n");
    }
}

#[test]
fn empty_arrays_resolution_conflicts_are_source_errors() {
    for body in [
        "let mut xs = []; xs = value(xs);",
        "let xs = []; let ys = true ? xs : value(xs);",
        "let xs = []; let ys = true ? value(xs) : xs;",
        "let xs = []; let ys = match true { true => xs, false => value(xs) };",
        "let xs = []; let ys = match true { true => value(xs), false => xs };",
        "let xs = []; let ys = [xs, value(xs)];",
        "let xs = []; let ys = [value(xs), xs];",
        "let xs = []; let ys = true ? (true ? xs : []) : value(xs);",
        "let xs = []; xs.push(scalar(xs));",
        "let xs = []; xs[0] = scalar(xs);",
    ] {
        let source = format!(
            "import std::collections::Array; fn value(xs: Array<i64>) -> Array<bool> {{ return [true]; }} fn scalar(xs: Array<i64>) -> bool {{ return true; }} fn main() {{ {body} }}"
        );
        let error = compile_error_stderr(&source);
        assert!(
            error.contains("error[E0201]")
                || error.contains("error[E0201]")
                || error.contains("error[E0201]"),
            "{body}: {error}"
        );
        assert!(
            !error.contains("E0800") && !error.contains("panicked"),
            "{error}"
        );
    }
}

#[test]
fn empty_arrays_resolution_nested_ambiguity_is_a_source_error() {
    for body in [
        "let xs = []; let ys = [xs]; xs.push(7);",
        "let xs = []; let ys = [[xs]]; xs.push(7);",
        "let ys = [[]];",
    ] {
        let error = compile_error_stderr(&format!(
            "import std::collections::Array; fn main() {{ {body} }}"
        ));
        assert!(
            error.contains("E1001") && error.contains("nested array element type"),
            "{error}"
        );
        assert!(
            !error.contains("E0800") && !error.contains("panicked"),
            "{error}"
        );
    }
}

#[test]
fn empty_arrays_boundaries_source_diagnostics() {
    let mut bodies = Vec::new();
    for receiver in [
        "(true ? xs : xs)",
        "(match true { true => xs, false => xs })",
    ] {
        bodies.push(format!("let y = {receiver}[0];"));
        bodies.push(format!("for y in {receiver} {{}}"));
    }
    for value in [
        "Option::Some(xs)",
        "Wrap::Value(xs)",
        "Option::Some(Option::Some(xs))",
    ] {
        bodies.push(format!("let y = {value};"));
    }
    for body in bodies {
        let source = format!(
            "import std::collections::Array; import std::option::Option; enum Wrap<T> {{ Value(T) }} fn main() {{ let xs = []; {body} xs.push(1); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(error.contains("E1001"), "{body}: {error}");
        assert!(error.contains("annotate"), "{body}: {error}");
        assert!(
            !error.contains("E0800") && !error.contains("panicked"),
            "{body}: {error}"
        );
    }
}

#[test]
fn empty_arrays_boundaries_generic_native() {
    let source = r#"
import std::collections::Array;
import std::option::Option;
fn val(xs: &mut Array<i64>) -> i64 { xs.push(7); return 1; }
fn take<T>(xs: &mut Array<T>, x: T) { xs.push(x); }
fn reverse<T>(x: T, xs: &mut Array<T>) { xs.push(x); }
fn shared<T>(xs: &Array<T>, x: T) { println(xs.len()); }
fn shared_reverse<T>(x: T, xs: &Array<T>) { println(xs.len()); }
fn mutable<T>(xs: &mut Array<T>, x: T) { xs.push(x); }
fn mutable_reverse<T>(x: T, xs: &mut Array<T>) { xs.push(x); }
fn main() {
    let mut a = []; take(&mut a, val(&mut a)); println(a[1]);
    let mut b = []; reverse(val(&mut b), &mut b); println(b[1]);
    let mut c = []; shared(&c, val(&mut c)); println(c[0]);
    let mut d = []; shared_reverse(val(&mut d), &d); println(d[0]);
    let mut e = []; mutable(&mut e, val(&mut e)); println(e[1]);
    let mut f = []; mutable_reverse(val(&mut f), &mut f); println(f[1]);
    println((true ? a : a)[0]);
    println((match true { true => a, false => a })[0]);
    for x in (true ? a : a) { println(x); }
    for x in (match true { true => a, false => a }) { println(x); }
    let xs = [];
    let y: Option<Array<i64>> = Option::Some(xs);
    xs.push(9);
    match y { Option::Some(values) => println(values[0]), Option::None => println(0) }
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "1\n1\n1\n7\n1\n7\n1\n1\n7\n7\n7\n1\n7\n1\n9\n");
    }
}

#[test]
fn empty_arrays_boundaries_generic_conflicts() {
    for mode in ["", "&", "&mut "] {
        for reverse in [false, true] {
            let formal = format!("xs: {mode}Array<T>");
            let params = if reverse {
                format!("x: T, {formal}")
            } else {
                format!("{formal}, x: T")
            };
            let arg = if mode.is_empty() { "xs" } else { "&xs" };
            let args = if reverse {
                format!("val(xs), {arg}")
            } else {
                format!("{arg}, val(xs)")
            };
            let source = format!(
                "import std::collections::Array; fn take<T>({params}) {{}} fn val(xs: Array<i64>) -> bool {{ return true; }} fn main() {{ let mut xs = []; take({args}); }}"
            );
            let error = compile_error_stderr(&source);
            assert!(error.contains("E0201"), "{error}");
            assert!(
                !error.contains("E0800") && !error.contains("panicked"),
                "{error}"
            );
        }
    }
}

#[test]
fn empty_arrays_dependencies_native() {
    let source = r#"
import std::collections::Array;
fn val(xs: &mut Array<i64>) -> i64 { xs.push(7); return 0; }
fn take<T>(xs: &mut Array<T>, x: T) { xs.push(x); }
fn reverse<T>(x: T, xs: &mut Array<T>) { xs.push(x); }
fn main() {
    let len_values = [];
    println(((true ? len_values : len_values).len() == 0 ? len_values : len_values).len());
    (match true { true => len_values, false => len_values }).push(8);
    println(len_values[0]);
    let xs = [];
    true ? xs : xs;
    match true { true => xs, false => xs };
    xs.push(1);
    println(xs[0]);
    let mut indexed = [];
    println((true ? indexed : indexed)[val(&mut indexed)]);
    let mut matched = [];
    println((match true { true => matched, false => matched })[val(&mut matched)]);
    let mut assigned = [];
    (true ? assigned : assigned)[val(&mut assigned)] = 2;
    println(assigned[0]);
    let mut stored = [];
    (match true { true => stored, false => stored })[0] = val(&mut stored);
    println(stored[0]);
    let a = []; let mut selected_a = true ? a : a; take(&mut selected_a, 3); println(a[0]);
    let b = []; let mut selected_b = match true { true => b, false => b }; reverse(4, &mut selected_b); println(b[0]);
    let mut c = []; let mut selected_c = match true { true => c, false => c }; take(&mut selected_c, val(&mut c)); println(c[1]);
    let mut d = []; let mut selected_d = true ? d : d; reverse(val(&mut d), &mut selected_d); println(d[1]);
    let left = []; let right = [];
    true ? left : right;
    left.push(5); right.push(6);
    println(right[0]);
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "0\n8\n1\n7\n7\n2\n0\n3\n4\n0\n0\n6\n");
    }
}

#[test]
fn empty_arrays_dependencies_source_errors() {
    for expr in [
        "[]",
        "[].len()",
        "(true ? [] : []).len()",
        "true ? [] : []",
        "match true { true => [], false => [] }",
        "true ? (true ? [] : []) : []",
    ] {
        let error = compile_error_stderr(&format!("fn main() {{ {expr}; }}"));
        assert!(
            error.contains("E1001") && error.contains("annotate"),
            "{expr}: {error}"
        );
        assert!(
            !error.contains("E0800") && !error.contains("panicked"),
            "{error}"
        );
    }
    for expr in ["true ? xs : xs", "match true { true => xs, false => xs }"] {
        for reversed in [false, true] {
            let params = if reversed {
                "x: T, xs: Array<T>"
            } else {
                "xs: Array<T>, x: T"
            };
            let args = if reversed {
                format!("val(xs), {expr}")
            } else {
                format!("{expr}, val(xs)")
            };
            let error = compile_error_stderr(&format!(
                "import std::collections::Array; fn take<T>({params}) {{}} fn val(xs: Array<i64>) -> bool {{ return true; }} fn main() {{ let xs = []; take({args}); }}"
            ));
            assert!(error.contains("E0201"), "{error}");
            assert!(
                !error.contains("E0800") && !error.contains("panicked"),
                "{error}"
            );
        }
    }
}

#[test]
fn empty_arrays_provenance_source_errors() {
    let error = compile_error_stderr(
        "import std::collections::Array; fn make() -> Array<void> { return []; } fn main() { let xs = make(); xs.push(1); }",
    );
    assert!(
        error.contains("E0201") && error.contains("annotate"),
        "{error}"
    );
    assert!(
        !error.contains("E0800") && !error.contains("panicked"),
        "{error}"
    );
    for (body, code) in [
        ("defer match true { true => [], false => [] };", "E1001"),
        (
            "defer match true { true => (true ? [] : []), false => [] };",
            "E1001",
        ),
        ("let xs: Array<void> = [];", "E0201"),
        ("let xs: Array<void> = []; xs[0] = println(1);", "E0201"),
    ] {
        let error = compile_error_stderr(&format!(
            "import std::collections::Array; fn main() {{ {body} }}"
        ));
        assert!(
            error.contains(code) && error.contains("annotate"),
            "{error}"
        );
        assert!(
            !error.contains("E0800") && !error.contains("panicked"),
            "{error}"
        );
    }
    for body in [
        "let xs = []; xs[0] = println(1); xs.push(1);",
        "[][0] = println(1);",
        "let xs = []; (true ? xs : [])[0] = noop(); xs.push(1);",
        "let xs = []; (match true { true => xs, false => [] })[0] = noop(); xs.push(1);",
        "let xs = [println(1)]; xs.push(1);",
        "let xs = true ? [noop()] : []; xs.push(1);",
        "let xs = match true { true => [], false => [noop()] }; xs.push(1);",
        "let xs = [1, noop()];",
        "let xs = [noop(), 1];",
        "let xs = [[noop()]];",
        "let xs: Array<i64> = [noop()];",
    ] {
        let error = compile_error_stderr(&format!(
            "import std::collections::Array; fn noop() {{}} fn main() {{ {body} }}"
        ));
        assert!(
            error.contains("E0201") && error.contains("void"),
            "{body}: {error}"
        );
        assert!(
            !error.contains("E0800") && !error.contains("panicked"),
            "{body}: {error}"
        );
    }
}

#[test]
fn empty_arrays_provenance_deferred_native() {
    let source = r#"
import std::collections::Array;
fn noop() {}
fn main() {
    let xs = [];
    defer match true { true => xs, false => [] };
    defer match false { true => (true ? xs : []), false => xs };
    xs.push(7);
    println(xs[0]);
    let functions = [noop];
    functions.push(|| {});
    let f = functions[0];
    f();
    println(functions.len());
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "7\n2\n");
    }
}

#[test]
fn empty_arrays_origins_source_errors() {
    for value in [
        "make()",
        "true ? [] : make()",
        "true ? make() : []",
        "match true { true => [], false => make() }",
        "match true { true => make(), false => [] }",
        "true ? [1] : make()",
    ] {
        for body in [
            format!("let xs = {value}; xs.push(1);"),
            format!("let mut xs = []; xs = {value}; xs.push(1);"),
            format!("take({value});"),
            format!("generic({value}, 1);"),
        ] {
            let error = compile_error_stderr(&format!(
                "import std::collections::Array; fn make() -> Array<void> {{ return []; }} fn take(xs: Array<i64>) {{}} fn generic<T>(xs: Array<T>, x: T) {{}} fn main() {{ {body} }}"
            ));
            assert!(
                error.contains("E0201") && error.contains("annotate"),
                "{body}: {error}"
            );
            assert!(
                !error.contains("E0800") && !error.contains("panicked"),
                "{body}: {error}"
            );
        }
    }
}

#[test]
fn empty_arrays_origins_callable_native() {
    let source = r#"
import std::collections::Array;
fn work() -> i64 { return 1; }
fn take(xs: Array<fn() -> i64>) { println(xs.len()); }
fn main() {
    let xs = [];
    if false { xs[0] = work; }
    take(xs);
    xs.push(work);
    let n = 7;
    xs.push(|| n);
    xs[0] = work;
    take(xs);
    let first = xs[0]; let second = xs[1];
    println(first()); println(second());
    let ys = [];
    if false { (true ? ys : ys)[0] = work; }
    take(ys);
    let typed: Array<i64> = Array::new();
    typed.push(9); println(typed[0]);
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "0\n2\n1\n7\n0\n9\n");
    }
}
