use super::support::*;

#[test]
fn sequence_text_values_order_ownership_and_gc() {
    let source = r#"
import std::collections::Array;
import std::sequence as seq;
import std::sequence::{map as transform, filter as keep, fold as reduce};
import std::strings::{lines as rows};
class Box { pub value: i64; }
fn nested<T>(values: Array<T>) -> i64 { let mut sequence_callback_1: fn(i64, i64) -> i64 = |a, b| a + b; let mut sequence_callback_2: fn(T) -> i64 = |v| 1;
    return seq::fold(seq::map(values, &mut sequence_callback_2), 0, &mut sequence_callback_1);
}
fn main() {
    let empty: Array<i64> = []; let mut sequence_callback_3: fn(i64) -> String = |v: i64| -> String { panic("empty map"); };
    println(transform(empty, &mut sequence_callback_3).len()); let mut sequence_callback_4: fn(i64) -> bool = |v: i64| -> bool { panic("empty filter"); };
    println(keep(empty, &mut sequence_callback_4).len()); let mut sequence_callback_5: fn(String, i64) -> String = |a: String,v: i64| -> String { panic("empty fold"); };
    println(reduce(empty, "initial", &mut sequence_callback_5));
    let visits: Array<i64> = [];
    let input = [3, 1, 2]; let mut sequence_callback_6: fn(i64) -> String = |v: i64| { visits.push(v); return v.to_string(); };
    let mapped = transform(input, &mut sequence_callback_6);
    println(mapped.join(",")); println(visits.content_equals(input));
    visits.fill(0); let mut sequence_callback_7: fn(i64) -> bool = |v: i64| { visits.push(v); return v != 1; };
    let selected = keep(input, &mut sequence_callback_7);
    println(selected.to_string());
    println(visits.slice(3, 6).content_equals(input)); let mut sequence_callback_8: fn(i64, i64) -> i64 = |a: i64,v: i64| a - v;
    println(reduce(input, 10, &mut sequence_callback_8)); let mut sequence_callback_9: fn(i64) -> bool = |v: i64| false;
    println(keep(input, &mut sequence_callback_9).len()); let mut sequence_callback_10: fn(i64) -> bool = |v: i64| true;
    let copy = keep(input, &mut sequence_callback_10); copy[0] = 99;
    println(input[0]); let mut sequence_callback_11: fn(i64) -> i64 = |v: i64| v + 1;  println(transform([7], &mut sequence_callback_11)[0]);
    let bytes: Array<u8> = [0, 255]; let mut sequence_callback_12: fn(u8) -> u8 = |v: u8| v;
    let byte_copy = seq::map(bytes, &mut sequence_callback_12);
    println(byte_copy.content_equals(bytes)); let mut sequence_callback_13: fn(u8) -> bool = |v: u8| v != 0;
    println(seq::filter(bytes, &mut sequence_callback_13).len()); let mut sequence_callback_14: fn(i64, u8) -> i64 = |a: i64,v: u8| a + 1;
    println(seq::fold(bytes, 0, &mut sequence_callback_14));
    let mut boxes = [new Box(4)]; let mut sequence_callback_15: fn(&mut Box) -> bool = |b: &mut Box| true;
    let aliases = seq::filter_mut(&mut boxes, &mut sequence_callback_15);
    aliases[0].value = 8; println(boxes[0].value); let mut sequence_callback_16: fn(&mut Box) -> Box = |b: &mut Box| b;
    let projected = seq::map_mut(&mut boxes, &mut sequence_callback_16); projected[0].value = 9;
    println(boxes[0].value); let mut sequence_callback_17: fn(String) -> Result<i64, ParseIntError> = |s: String| i64::parse(s);
    let parsed = seq::map(["12", "bad"], &mut sequence_callback_17);
    println(parsed[0].unwrap()); println(parsed[1].is_err());
    let initial: Result<i64, String> = Ok(0);
    let calls = [0]; let mut sequence_callback_18: fn(Result<i64, String>, i64) -> Result<i64, String> = |acc: Result<i64, String>,value: i64| -> Result<i64, String> {
        calls[0] = calls[0] + 1;
        let sum = acc?;
        if value == 1 { return Err("invalid"); }
        return Ok(sum + value);
    };
    let failed = seq::fold(input, initial, &mut sequence_callback_18);
    println(failed.unwrap_err()); println(calls[0]);
    println(nested(["a", "b"])); let mut sequence_callback_19: fn(f64) -> bool = |v: f64| v > 0.0;
    let positive = seq::filter([1.5, -2.0, 3.0], &mut sequence_callback_19); let mut sequence_callback_20: fn(f64, f64) -> f64 = |a: f64,v: f64| a + v;
    println(seq::fold(positive, 0.0, &mut sequence_callback_20)); let mut sequence_callback_21: fn(bool) -> bool = |v: bool| !v;
    println(seq::map([true, false], &mut sequence_callback_21).to_string()); let mut sequence_callback_22: fn(i64) -> Array<i64> = |v: i64| [v, v];
    let nested_arrays = seq::map([1, 2], &mut sequence_callback_22);
    gc_collect(); println(nested_arrays[1][1]);
    println(rows("é\r\n日本\n😀").join("|"));
}
"#;
    let expected = "0\n0\ninitial\n3,1,2\ntrue\n[3, 2]\ntrue\n4\n0\n3\n8\ntrue\n1\n2\n8\n9\n12\ntrue\ninvalid\n3\n2\n4.5\n[false, true]\n2\né|日本|😀\n";
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

#[test]
fn sequence_text_line_boundaries_match_reference() {
    let cases = [
        "",
        "a",
        "\n",
        "\r\n",
        "a\n",
        "a\r\n",
        "\n\n",
        "a\n\nb",
        "\r",
        "a\rb",
        "\r\r\n",
        "é\r\n日本\n😀",
        "\0\n\0",
        "a\u{2028}b\u{0085}c",
        "a\n\r",
    ];
    let mut source = String::from("import std::strings as s; fn main() {\n");
    for input in cases {
        let expected: Vec<_> = input.lines().collect();
        let literal = |s: &str| serde_json::to_string(s).unwrap().replace("\\u0000", "\\0");
        source.push_str(&format!(
            "if true {{ let rows = s::lines({}); if rows.len() != {} {{ panic(\"length\"); }}",
            literal(input),
            expected.len()
        ));
        for (i, row) in expected.iter().enumerate() {
            source.push_str(&format!(
                "if rows[{i}] != {} {{ panic(\"row\"); }}",
                literal(row)
            ));
        }
        source.push_str("}\n");
    }
    source.push_str("println(\"ok\"); }");
    let (out, ok) = compile_and_run(&source);
    assert!(ok, "{out}");
    assert_eq!(out, "ok\n");
}

#[test]
fn sequence_text_callbacks_can_suspend_in_current_task() {
    let source = r#"
import std::sequence as seq;
fn work() -> i64 { let mut sequence_callback_1: fn(i64) -> i64 = |v: i64| { yield(); return v * 2; };
    let values = seq::map([1, 2, 3], &mut sequence_callback_1); let mut sequence_callback_2: fn(i64) -> bool = |v: i64| { yield(); return v > 2; };
    let selected = seq::filter(values, &mut sequence_callback_2); let mut sequence_callback_3: fn(i64, i64) -> i64 = |sum: i64,v: i64| { yield(); return sum + v; };
    return seq::fold(selected, 0, &mut sequence_callback_3);
}
fn main() { let task = spawn work(); println(task.join()); }
"#;
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "10\n");
}

#[test]
fn sequence_text_callback_panics_propagate() {
    for call in [
        " let mut sequence_callback_1: fn(i64) -> i64 = |v: i64| -> i64 { panic(\"callback sentinel\"); }; seq::map([1], &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64) -> bool = |v: i64| -> bool { panic(\"callback sentinel\"); }; seq::filter([1], &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64, i64) -> i64 = |a: i64,v: i64| -> i64 { panic(\"callback sentinel\"); }; seq::fold([1], 0, &mut sequence_callback_1)",
    ] {
        let source = format!(
            "import std::sequence as seq; fn main() {{ defer {{ if let Some(info) = recover() {{ println(info.message); }} }} {call}; panic(\"callback did not panic\"); }}"
        );
        let (out, ok) = compile_and_run(&source);
        assert!(ok, "{out}");
        assert_eq!(out, "callback sentinel\n");
    }
}

#[test]
fn sequence_text_imports_and_effect_checks() {
    let files = [
        (
            "helper.wi",
            "import std::sequence as s; import std::strings as t; pub fn run() -> i64 { let mut sequence_callback_1: fn(i64, i64) -> i64 = |a: i64,b: i64| a + b; let mut sequence_callback_2: fn(i64) -> bool = |v: i64| v > 0; let mut sequence_callback_3: fn(String) -> i64 = |v: String| v.len();    return s::fold(s::filter(s::map(t::lines(\"a\\nb\"), &mut sequence_callback_3), &mut sequence_callback_2), 0, &mut sequence_callback_1); }",
        ),
        (
            "main.wi",
            "import helper; fn main() { println(helper::run()); }",
        ),
        ("std/sequence.wi", "must not be loaded"),
    ];
    let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
    let (out, ok) = compile_and_run(
        r#"
import std::strings::lines;
@effects(no_io, no_wait) fn pure() -> i64 { return lines("a\nb").len(); }
fn main() { let m = Mutex<i64>::new(0); lock m as mut v { v = pure(); } println(pure()); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
    for call in [
        " let mut sequence_callback_1: fn(i64) -> i64 = |v: i64| { println(v); return v; }; s::map([1], &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64) -> bool = |v: i64| { println(v); return true; }; s::filter([1], &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64, i64) -> i64 = |a: i64,v: i64| { println(v); return a; }; s::fold([1], 0, &mut sequence_callback_1)",
    ] {
        let source = format!(
            "import std::sequence as s; @effects(no_io) fn bad() {{ {call}; }} fn main() {{ bad(); }}"
        );
        let err = compile_error_stderr(&source);
        assert!(err.contains("error[") && err.contains("no_io"), "{err}");
    }
    for call in [
        " let mut sequence_callback_1: fn(i64) -> i64 = |v: i64| { yield(); return v; }; s::map([1], &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64) -> bool = |v: i64| { yield(); return true; }; s::filter([1], &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64, i64) -> i64 = |a: i64,v: i64| { yield(); return a; }; s::fold([1], 0, &mut sequence_callback_1)",
    ] {
        let source = format!(
            "import std::sequence as s; fn main() {{ let m = Mutex<i64>::new(0); lock m as mut v {{ {call}; }} }}"
        );
        let err = compile_error_stderr(&source);
        assert!(err.contains("error["), "{err}");
    }
    for source in [
        "import std::sequence::map; fn main() { let mut sequence_callback_1: fn(String) -> String = |v: String| v;  map([1], &mut sequence_callback_1); }",
        "import std::sequence::filter; fn main() { let mut sequence_callback_1: fn(i64) -> i64 = |v: i64| v;  filter([1], &mut sequence_callback_1); }",
        "import std::sequence::fold; fn main() { let mut sequence_callback_1: fn(i64, i64) -> bool = |a: i64,v: i64| true;  fold([1], 0, &mut sequence_callback_1); }",
        "import std::strings::lines; fn main() { lines(1); }",
    ] {
        assert!(compile_error_stderr(source).contains("error["));
    }
}

#[test]
fn sequence_text_report_success_and_errors() {
    let example = include_str!("../../example/expense_report.wi");
    let (out, ok) = compile_and_run(example);
    assert!(ok, "{out}");
    assert_eq!(out, "Expense report\ncount=3\ntotal=400\n");
    let mut source = example.replace("fn main()", "fn demo()");
    source.push_str(
        r#"
fn main() {
    let input = fs::temp_path("expense_test_input");
    let output = fs::temp_path("expense_test_output");
    defer { fs::remove_file(input); fs::remove_file(output); }
    println(report(input, output).unwrap_err());
    fs::write_string(output, "unchanged").unwrap();
    fs::write_string(input, "bad").unwrap();
    println(report(input, output).unwrap_err());
    println(fs::read_to_string(output).unwrap());
    fs::write_string(input, "9223372036854775807\n1").unwrap();
    println(report(input, output).unwrap_err());
    fs::write_string(input, "").unwrap();
    println(report(input, output).unwrap());
    print(fs::read_to_string(output).unwrap());
    println(report(input, path::join(output, "child")).unwrap_err());
}

"#,
    );
    let (out, ok) = compile_and_run(&source);
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "cannot read input\ninvalid integer\nunchanged\ntotal overflow\n0\nExpense report\ncount=0\ntotal=0\ncannot write output\n"
    );
}

#[test]
fn sequence_text_operation_counts_scale_linearly() {
    // Instrument the actual shipped line scanner, not an algorithm model.
    let scanner = include_str!("../../std/strings.wi")
        .split("// Mutable text accumulator.")
        .next()
        .unwrap();
    let mut source = scanner
        .replace(
            "import std::text;",
            "import std::text;\nimport std::sequence as seq;",
        )
        .replace(
            "lines(text: String)",
            "lines(text: String, stats: &mut Counts)",
        )
        .replace("text.byte_at(cursor)", "observe(text, cursor, &mut stats)")
        .replace(
            "text.byte_at(end - 1)",
            "observe(text, end - 1, &mut stats)",
        )
        .replace(
            "text.slice(start, end)",
            "copy_range(text, start, end, &mut stats)",
        )
        .replace(
            "text.slice(start, text.len())",
            "copy_range(text, start, text.len(), &mut stats)",
        );
    assert_eq!(source.matches("observe(").count(), 2);
    assert_eq!(source.matches("copy_range(").count(), 2);
    source.push_str(r#"
class Counts { pub reads: i64; pub bytes: i64; pub slices: i64; }
fn observe(text: String, index: i64, stats: &mut Counts) -> i64 {
    stats.reads = stats.reads + 1;
    return text.byte_at(index);
}
fn copy_range(text: String, start: i64, end: i64, stats: &mut Counts) -> String {
    stats.bytes = stats.bytes + end - start;
    stats.slices = stats.slices + 1;
    return text.slice(start, end);
}
fn main() {
    for n in [0, 1, 32, 128, 512, 8192] {
        let values = Array<i64>::with_len(n, 1);
        let calls = [0]; let mut sequence_callback_1: fn(i64) -> i64 = |v: i64| { calls[0] = calls[0] + 1; return v + 1; };
        let mapped = seq::map(values, &mut sequence_callback_1);
        if calls[0] != n || mapped.len() != n { panic("map work"); }
        for selected in [true, false] {
            calls[0] = 0; let mut sequence_callback_2: fn(i64) -> bool = |v: i64| { calls[0] = calls[0] + 1; return selected; };
            let filtered = seq::filter(values, &mut sequence_callback_2);
            if calls[0] != n { panic("filter work"); }
            if selected && filtered.len() != n { panic("filter all"); }
            if !selected && filtered.len() != 0 { panic("filter none"); }
        }
        calls[0] = 0; let mut sequence_callback_3: fn(i64, i64) -> i64 = |a: i64,v: i64| { calls[0] = calls[0] + 1; return a + v; };
        let sum = seq::fold(values, 0, &mut sequence_callback_3);
        if calls[0] != n || sum != n { panic("fold work"); }
        for text in ["x".repeat(n), "\n".repeat(n), "é\r\n".repeat(n), "日本😀".repeat(n), "\r".repeat(n)] {
            let mut stats = new Counts(0, 0, 0);
            let rows = lines(text, &mut stats);
            if stats.reads < text.len() || stats.reads > text.len() + rows.len() { panic("scanner work"); }
            if stats.bytes > text.len() || stats.slices != rows.len() { panic("copy work"); }
            println(format("{} {} {} {} {}", n, text.len(), stats.reads, stats.bytes, stats.slices));
        }
    }
}
"#);
    let (out, ok) = compile_and_run(&source);
    assert!(ok, "{out}");
    assert_eq!(out.lines().count(), 30);
    eprintln!("sequence/text counts (n, bytes, reads, copied, slices):\n{out}");
}

#[test]
fn sequence_text_semantic_cli_sees_each_public_api() {
    let source = "import std::sequence as s;\nimport std::strings as t;\nfn main() {\n let rows = t::lines(\"a\\nb\"); let mut sequence_callback_1: fn(String) -> i64 = |v: String| v.len(); \n let mapped = s::map(rows, &mut sequence_callback_1); let mut sequence_callback_2: fn(i64) -> bool = |v: i64| v > 0; \n let kept = s::filter(mapped, &mut sequence_callback_2); let mut sequence_callback_3: fn(i64, i64) -> i64 = |a: i64,b: i64| a + b; \n println(s::fold(kept, 0, &mut sequence_callback_3));\n}\n";
    let path = temp_path(format!("willow_sequence_queries_{}.wi", unique_test_id()));
    fs::write(&path, source).unwrap();
    for (name, module) in [
        ("map", "sequence"),
        ("filter", "sequence"),
        ("fold", "sequence"),
        ("lines", "strings"),
    ] {
        for command in ["symbol", "refs", "effects"] {
            let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                .args([
                    command, name, "--source", &path, "--format", "json", "--all",
                ])
                .test_output()
                .unwrap();
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            // The higher-order functions call their callback parameter: a
            // bounded indirect call keeps their effect status incomplete.
            let callback = command == "effects" && module == "sequence";
            if callback {
                let reasons: Vec<_> = result["result"]["effects"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|e| e["unknown_reasons"].as_array().unwrap())
                    .collect();
                assert!(!reasons.is_empty(), "{result}");
                assert!(
                    reasons.iter().all(|r| r["code"] == "indirect-call"),
                    "{result}"
                );
            }
            assert_eq!(
                output.status.code(),
                Some(i32::from(callback)),
                "{command} {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                result["status"],
                if callback { "incomplete" } else { "ok" },
                "{result}"
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains(&format!("<std>/{module}.wi")),
                "{result}"
            );
        }
        let call = source.find(&format!("::{name}(")).unwrap() + 2;
        let line = source[..call].bytes().filter(|b| *b == b'\n').count() + 1;
        let column = call - source[..call].rfind('\n').unwrap();
        let selector = format!("{path}:{line}:{column}");
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["type", &selector, "--source", &path, "--format", "json"])
            .test_output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["status"], "ok", "{result}");
        let display = result["result"]["type_display"].as_str().unwrap();
        if name == "lines" {
            assert_eq!(display, "Array<String>");
        } else {
            assert!(display.starts_with("fn("), "{result}");
        }
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn sequence_mutable_elements_preserve_permissions_aliases_and_linear_work() {
    let source = r#"
import std::collections::Array;
import std::sequence as seq;
class Box { pub value: i64; }
fn main() {
    for n in [0, 1, 8, 64] {
        let mut values: Array<Box> = [];
        let mut i = 0;
        while i < n { values.push(new Box(i)); i = i + 1; }
        let visits: Array<i64> = []; let mut sequence_callback_1: fn(&mut Box) -> Box = |v: &mut Box| {
            visits.push(v.value); yield(); v.value = v.value + 1; return v;
        };
        let mapped = seq::map_mut(&mut values, &mut sequence_callback_1);
        if visits.len() != n || mapped.len() != n { panic("map count"); }
        i = 0;
        while i < n {
            if visits[i] != i || values[i].value != i + 1 { panic("map order/alias"); }
            i = i + 1;
        }
        while visits.len() > 0 { visits.pop(); } let mut sequence_callback_2: fn(&mut Box) -> bool = |v: &mut Box| {
            visits.push(v.value); yield(); return true;
        };
        let selected = seq::filter_mut(&mut values, &mut sequence_callback_2);
        if visits.len() != n || selected.len() != n { panic("filter count"); }
        while visits.len() > 0 { visits.pop(); } let mut sequence_callback_3: fn(&mut Box) -> bool = |v: &mut Box| {
            visits.push(v.value); return false;
        };
        let none = seq::filter_mut(&mut values, &mut sequence_callback_3);
        if visits.len() != n || none.len() != 0 { panic("filter none"); }
        while visits.len() > 0 { visits.pop(); } let mut sequence_callback_4: fn(i64, &mut Box) -> i64 = |sum: i64,v: &mut Box| {
            visits.push(v.value); yield(); v.value = v.value + 1; return sum + v.value;
        };
        let sum = seq::fold_mut(&mut values, 0, &mut sequence_callback_4);
        if visits.len() != n || sum != n * (n + 3) / 2 { panic("fold count"); }
        gc_collect();
        if n > 0 {
            selected[0].value = 80;
            if values[0].value != 80 || mapped[0].value != 80 { panic("shallow aliases"); }
            selected[0] = new Box(90);
            if values[0].value != 80 { panic("independent slots"); }
        }
        println(n);
    }
}
"#;
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "0\n1\n8\n64\n");
    }
}

#[test]
fn sequence_mutable_callbacks_preserve_panic_and_effect_checks() {
    for call in [
        " let mut sequence_callback_1: fn(&mut i64) -> i64 = |v: &mut i64| -> i64 { panic(\"callback sentinel\"); }; seq::map_mut(&mut values, &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(&mut i64) -> bool = |v: &mut i64| -> bool { panic(\"callback sentinel\"); }; seq::filter_mut(&mut values, &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64, &mut i64) -> i64 = |a: i64,v: &mut i64| -> i64 { panic(\"callback sentinel\"); }; seq::fold_mut(&mut values, 0, &mut sequence_callback_1)",
    ] {
        let source = format!(
            "import std::sequence as seq; fn main() {{ let mut values = [1]; defer {{ if let Some(info) = recover() {{ println(info.message); }} }} {call}; panic(\"callback did not panic\"); }}"
        );
        let (out, ok) = compile_and_run(&source);
        assert!(ok, "{out}");
        assert_eq!(out, "callback sentinel\n");
    }
    for call in [
        " let mut sequence_callback_1: fn(&mut i64) -> i64 = |v: &mut i64| { println(v); return v; }; s::map_mut(&mut values, &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(&mut i64) -> bool = |v: &mut i64| { println(v); return true; }; s::filter_mut(&mut values, &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64, &mut i64) -> i64 = |a: i64,v: &mut i64| { println(v); return a; }; s::fold_mut(&mut values, 0, &mut sequence_callback_1)",
    ] {
        let source = format!(
            "import std::sequence as s; @effects(no_io) fn bad() {{ let mut values = [1]; {call}; }} fn main() {{ bad(); }}"
        );
        let err = compile_error_stderr(&source);
        assert!(err.contains("error[") && err.contains("no_io"), "{err}");
    }
}

#[test]
fn sequence_mutable_variants_cannot_upgrade_readonly_inputs() {
    for call in [
        " let mut sequence_callback_1: fn(&mut i64) -> i64 = |v: &mut i64| v; s::map_mut(&mut values, &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(&mut i64) -> bool = |v: &mut i64| true; s::filter_mut(&mut values, &mut sequence_callback_1)",
        " let mut sequence_callback_1: fn(i64, &mut i64) -> i64 = |a: i64,v: &mut i64| a + v; s::fold_mut(&mut values, 0, &mut sequence_callback_1)",
    ] {
        let source = format!(
            "import std::collections::Array; import std::sequence as s; fn bad(values: Array<i64>) {{ {call}; }} fn main() {{ bad([1]); }}"
        );
        let err = compile_error_stderr(&source);
        assert!(err.contains("E0301"), "{err}");
    }
}
