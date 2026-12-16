//! Static table semantics, immutable sharing, allocation and escape perspectives.
use super::support::*;

fn output(source: &str, expected: &str) {
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn static_table_integer_widths() {
    output(
        r#"const A: FrozenArray<i8> = [-128,127]; const B: FrozenArray<u16> = [0,65535]; const C: FrozenArray<i32> = [-2147483648,2147483647]; const D: FrozenArray<u64> = [18446744073709551615]; fn main(){ println(A[0]); println(A[1]); println(B[1]); println(C[0]); println(D[0]); }"#,
        "-128\n127\n65535\n-2147483648\n18446744073709551615\n",
    );
}
#[test]
fn static_table_float_and_bool() {
    output(
        r#"const F: FrozenArray<f64> = [-1.5,2.5]; const B: FrozenArray<bool> = [true,false]; fn main(){println(F[0]+F[1]);println(B[0]);println(B[1]);}"#,
        "1.0\ntrue\nfalse\n",
    );
}
#[test]
fn static_table_characters() {
    output(
        r#"const C: FrozenArray<char> = ['a','猫']; fn main(){println(C[0]);println(C[1]);}"#,
        "a\n猫\n",
    );
}
#[test]
fn static_table_unicode_strings_and_empty() {
    output(
        r#"const S: FrozenArray<String> = ["","猫🐈"]; fn main(){println(S[0].len());println(S[1]);gc_collect();println(S[1].len());}"#,
        "0\n猫🐈\n7\n",
    );
}
#[test]
fn static_table_nested_ragged_and_empty() {
    output(
        r#"const T: FrozenArray<FrozenArray<i64>> = [[],[2,3],[4]]; fn main(){println(T[0].len());println(T[1][1]);println(T[2][0]);}"#,
        "0\n3\n4\n",
    );
}
#[test]
fn static_table_empty_top_level() {
    output(
        r#"const T: FrozenArray<String> = []; fn main(){println(T.len());for v in T {println(v);}}"#,
        "0\n",
    );
}
#[test]
fn static_table_nested_string_iteration() {
    output(
        r#"const T: FrozenArray<FrozenArray<String>> = [["a","b"],["c"]]; fn main(){for row in T {for v in row {println(v);}}}"#,
        "a\nb\nc\n",
    );
}
#[test]
fn static_table_associated_and_inherited() {
    output(
        r#"open class Base {pub const T: FrozenArray<i64> = [7,8];} class Child extends Base {} fn main(){println(Base::T[0]);println(Child::T[1]);}"#,
        "7\n8\n",
    );
}
#[test]
fn static_table_spawn_and_gc() {
    let source = r#"const T: FrozenArray<FrozenArray<String>> = [["alive"]]; fn use_table(t:FrozenArray<FrozenArray<String>>) -> String {gc_collect();return t[0][0];} fn main(){let task=spawn use_table(T);gc_collect();println(task.join());println(T[0][0]);}"#;
    let (out, ok) = compile_and_run_gc_stress_all(source);
    assert!(ok, "{out}");
    assert_eq!(out, "alive\nalive\n");
}
#[test]
fn static_table_heap_children_survive_gc() {
    output(
        r#"const T: FrozenArray<i64> = [17]; class Box {pub table:FrozenArray<i64>;} fn main(){let b=new Box(T);let values=[T];gc_collect();println(b.table[0]);println(values[0][0]);}"#,
        "17\n17\n",
    );
}
#[test]
fn static_table_pure_reads() {
    output(
        r#"const T: FrozenArray<i64> = [17]; @pure fn get(i:i64)->i64{return T[i];} fn main(){println(get(0));}"#,
        "17\n",
    );
}
#[test]
fn static_table_cross_module_import_and_alias() {
    let files = [
        (
            "tables.wi",
            r#"module tables; pub const T: FrozenArray<FrozenArray<String>> = [["imported"]]; pub class Tables {pub const A:FrozenArray<i64>=[9];}"#,
        ),
        (
            "main.wi",
            "import tables; import tables::T as Alias; fn main(){println(Alias[0][0]);println(tables::T[0][0]);}",
        ),
    ];
    let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "imported\nimported\n");
}
#[test]
fn static_table_index_mutation_rejected() {
    assert_compile_error_contains(
        "const T: FrozenArray<i64> = [1]; fn main(){T[0]=2;}",
        &["error"],
    );
}
#[test]
fn static_table_nested_mutation_rejected() {
    assert_compile_error_contains(
        "const T: FrozenArray<FrozenArray<i64>> = [[1]]; fn main(){T[0][0]=2;}",
        &["error"],
    );
}
#[test]
fn static_table_reassignment_rejected() {
    assert_compile_error_contains(
        "class C {pub const T: FrozenArray<i64> = [1];} fn main(){C::T=[2];}",
        &["immutable"],
    );
}
#[test]
fn static_table_computed_initializer_rejected() {
    assert_compile_error_contains(
        "const T: FrozenArray<i64> = [1+2]; fn main(){}",
        &["E0109", "literal"],
    );
}
#[test]
fn static_table_element_mismatch_and_overflow() {
    assert_compile_error_contains(
        "const T: FrozenArray<i64> = [true]; fn main(){}",
        &["E0201"],
    );
    assert_compile_error_contains("const T: FrozenArray<u8> = [256]; fn main(){}", &["E0052"]);
}
#[test]
fn static_table_bounds_faults() {
    for index in [-1, 2] {
        let source = format!(
            "const T: FrozenArray<i64>=[1,2]; fn get(i:i64)->i64{{return T[i];}} fn main(){{println(get({index}));}}"
        );
        let (out, ok) = compile_and_run_check_exit(&source);
        assert!(!ok, "{out}");
        assert!(out.contains("out of bounds"), "{out}");
    }
}
#[test]
fn static_table_inline_allocation_counter() {
    output(
        r#"fn get(i:i64)->i64{let a=[-21,-19,-12,-8,8,12,19,21];return a[i];} fn main(){let before=gc_total_allocated_bytes();let mut sum=0;for i in 0..1000 {sum=sum+get(i%8);}let after=gc_total_allocated_bytes();println(after-before);println(sum);}"#,
        "0\n0\n",
    );
}
#[test]
fn static_table_inline_iteration_allocation_counter() {
    output(
        r#"fn get()->i64{let a=[1,2,3];let mut sum=0;for v in a {sum=sum+v;}return sum;} fn main(){let before=gc_total_allocated_bytes();let mut sum=0;for i in 0..1000 {sum=sum+get();}let after=gc_total_allocated_bytes();println(after-before);println(sum);}"#,
        "0\n6000\n",
    );
}
#[test]
fn static_table_readonly_alias_hoisted() {
    output(
        r#"fn get()->i64{let a=[4,5];let b=a;return b[1];}fn main(){let before=gc_total_allocated_bytes();let value=get();let after=gc_total_allocated_bytes();println(after-before);println(value);}"#,
        "0\n5\n",
    );
}
#[test]
fn static_table_mutated_alias_stays_dynamic() {
    output(
        r#"fn get()->i64{let a=[4,5];let b=a;b[1]=9;return a[1];} fn main(){println(get());println(get());}"#,
        "9\n9\n",
    );
}
#[test]
fn static_table_escaping_array_stays_fresh() {
    output(
        r#"import std::collections::Array; fn get()->Array<i64>{return [4,5];} fn main(){let a=get();let b=get();a[0]=9;println(b[0]);}"#,
        "4\n",
    );
}
#[test]
fn static_table_mutating_call_stays_dynamic() {
    output(
        r#"import std::collections::Array; fn change(a: &mut Array<i64>){a[0]=9;}fn main(){let mut a=[4,5];change(&mut a);println(a[0]);}"#,
        "9\n",
    );
}
#[test]
fn static_table_example() {
    output(
        include_str!("../../example/constant_tables.wi"),
        "knight\n8\n8\n8\n2\n",
    );
}

#[test]
fn static_table_inline_nested_allocation_counter() {
    output(
        r#"fn get()->i64{let a=[[1,2],[3]];return a[0][1]+a[1][0];} fn main(){let before=gc_total_allocated_bytes();let n=get();let after=gc_total_allocated_bytes();println(after-before);println(n);}"#,
        "0\n5\n",
    );
}
#[test]
fn static_table_inline_strings_no_cold_allocation() {
    output(
        r#"fn get()->String{let a=["static","text"];return a[1];} fn main(){let before=gc_total_allocated_bytes();let n=get();let after=gc_total_allocated_bytes();println(after-before);println(n);}"#,
        "0\ntext\n",
    );
}
#[test]
fn static_table_nested_alias_mutation_stays_dynamic() {
    output(
        r#"fn get()->i64{let a=[[1,2],[3]];let b=a[0];b[1]=9;return a[0][1];}fn main(){println(get());println(get());}"#,
        "9\n9\n",
    );
}
#[test]
fn static_table_nested_escaped_child_stays_dynamic() {
    output(
        r#"import std::collections::Array; fn get()->Array<i64>{let a=[[1,2],[3]];return a[0];}fn main(){let a=get();let b=get();a[0]=7;println(b[0]);}"#,
        "1\n",
    );
}
#[test]
fn static_table_no_alloc_effect() {
    output(
        r#"const T:FrozenArray<String>=["static"]; @effects(no_alloc) fn get()->String{return T[0];}fn main(){println(get());}"#,
        "static\n",
    );
}
#[test]
fn static_table_task_result_and_closure() {
    output(
        r#"const T:FrozenArray<i64>=[9]; fn get()->FrozenArray<i64>{return T;} fn main(){let task=spawn get();let result=task.join();let f=|i:i64|->i64{return result[i];};gc_collect();println(f(0));}"#,
        "9\n",
    );
}

#[test]
fn static_table_associated_pure_and_early_initializer() {
    output(
        r#"class C {pub static first:i64=C::T[0];pub const T:FrozenArray<i64>=[8];} @pure fn get()->i64{return C::T[0];}fn main(){println(C::first);println(get());}"#,
        "8\n8\n",
    );
}

#[test]
fn static_table_effect_contract_requires_method() {
    assert_compile_error_contains(
        "class C {@pure const T:FrozenArray<i64>=[1];}fn main(){}",
        &["effect contracts require a method"],
    );
}

#[test]
fn static_table_imported_associated_pure() {
    for (import, name) in [
        ("import flat::Tables;", "Tables"),
        ("import flat::Tables as Alias;", "Alias"),
    ] {
        let main = format!(
            "{import} @pure fn get()->i64{{return {name}::T[0];}}fn main(){{println(get());}}"
        );
        let files = [
            (
                "flat.wi",
                "module flat; pub class Tables {pub const T:FrozenArray<i64>=[3];}",
            ),
            ("main.wi", main.as_str()),
        ];
        let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
        assert!(ok, "{out}");
        assert_eq!(out, "3\n");
    }
}
#[test]
fn static_table_runtime_elements_suggest_freeze() {
    for source in [
        "fn main(){let n=3;let x:FrozenArray<i64>=[n];}",
        "fn use_table(x:FrozenArray<i64>){}fn main(){let n=3;use_table([n]);}",
        "fn value()->i64{return 3;}class C{pub static x:FrozenArray<i64>=[value()];}fn main(){}",
    ] {
        assert_compile_error_contains(source, &["E0201", "runtime elements", ".freeze()"]);
    }
}
