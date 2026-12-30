#![allow(
    clippy::unwrap_used,
    reason = "Integration fixtures fail immediately on compilation or debugger errors"
)]
//! Native debug metadata and explicit live debugger acceptance.
use gimli::{AttributeValue, Reader};
use object::{Object, ObjectSection, ObjectSymbol};
use std::{fs, path::PathBuf, process::Command};

struct Build {
    dir: PathBuf,
    binary: PathBuf,
}
impl Build {
    fn new(source: &str, mode: &[&str]) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "willow-native-debug-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let input = dir.join("debug source.wi");
        fs::write(&input, source).unwrap();
        let binary = dir.join(if cfg!(windows) {
            "program.exe"
        } else {
            "program"
        });
        let build = Self { dir, binary };
        let result = Command::new(env!("CARGO_BIN_EXE_willow"))
            .arg("build")
            .arg(input)
            .arg("-o")
            .arg(&build.binary)
            .args(mode)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        build
    }
    fn bytes(&self) -> Vec<u8> {
        let dsym = PathBuf::from(format!(
            "{}.dSYM/Contents/Resources/DWARF/{}",
            self.binary.display(),
            self.binary.file_name().unwrap().to_string_lossy()
        ));
        fs::read(if dsym.is_file() {
            dsym
        } else {
            self.binary.clone()
        })
        .unwrap()
    }
    fn output(&self) -> String {
        let result = Command::new(&self.binary).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }
}
impl Drop for Build {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Default, Debug)]
struct Info {
    functions: Vec<String>,
    variables: Vec<(String, bool)>,
    lines: Vec<u64>,
    line_addresses: Vec<u64>,
    frames: bool,
    frame_locations: Vec<(String, Vec<(u64, u64)>)>,
    function_ranges: Vec<(String, Vec<(u64, u64)>)>,
    locations: Vec<(String, Vec<u8>)>,
    scopes: Vec<Vec<(u64, u64)>>,
}

fn inspect(bytes: &[u8]) -> Info {
    let object = object::File::parse(bytes).unwrap();
    let dwarf = gimli::Dwarf::load(|id| {
        let data = object
            .section_by_name(id.name())
            .or_else(|| object.section_by_name(&id.name().replacen('.', "__", 1)))
            .map(|s| s.data().unwrap())
            .unwrap_or_default();
        Ok::<_, gimli::Error>(gimli::EndianSlice::new(data, gimli::LittleEndian))
    })
    .unwrap();
    let mut info = Info {
        frames: object
            .section_by_name(".debug_frame")
            .or_else(|| object.section_by_name("__debug_frame"))
            .is_some(),
        ..Default::default()
    };
    let mut units = dwarf.units();
    while let Some(header) = units.next().unwrap() {
        let unit = dwarf.unit(header).unwrap();
        let mut entries = unit.entries();
        let root = entries.next_dfs().unwrap().unwrap();
        let producer = root.attr_value(gimli::DW_AT_producer);
        if producer
            .and_then(|value| dwarf.attr_string(&unit, value).ok())
            .is_none_or(|reader| reader.to_slice().unwrap().as_ref() != b"Willow")
        {
            continue;
        }
        while let Some(entry) = entries.next_dfs().unwrap() {
            if entry.tag() == gimli::DW_TAG_lexical_block {
                let mut ranges = dwarf.die_ranges(&unit, entry).unwrap();
                let mut scope = Vec::new();
                while let Some(range) = ranges.next().unwrap() {
                    scope.push((range.begin, range.end));
                }
                info.scopes.push(scope);
            }
            let Some(name) = entry.attr_value(gimli::DW_AT_name) else {
                continue;
            };
            let name = dwarf
                .attr_string(&unit, name)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if entry.tag() == gimli::DW_TAG_subprogram {
                let mut ranges = dwarf.die_ranges(&unit, entry).unwrap();
                let mut addresses = Vec::new();
                while let Some(range) = ranges.next().unwrap() {
                    addresses.push((range.begin, range.end));
                }
                info.function_ranges.push((name.clone(), addresses));
                if let Some(value) = entry.attr_value(gimli::DW_AT_frame_base)
                    && let Some(mut locations) = dwarf.attr_locations(&unit, value).unwrap()
                {
                    let mut ranges = Vec::new();
                    while let Some(location) = locations.next().unwrap() {
                        ranges.push((location.range.begin, location.range.end));
                    }
                    info.frame_locations.push((name.clone(), ranges));
                }
                info.functions.push(name);
            } else if matches!(
                entry.tag(),
                gimli::DW_TAG_variable | gimli::DW_TAG_formal_parameter
            ) {
                let has_location = matches!(
                    entry.attr_value(gimli::DW_AT_location),
                    Some(AttributeValue::LocationListsRef(_)) | Some(AttributeValue::Exprloc(_))
                );
                if let Some(AttributeValue::Exprloc(expr)) = entry.attr_value(gimli::DW_AT_location)
                {
                    info.locations
                        .push((name.clone(), expr.0.to_slice().unwrap().into_owned()));
                }
                info.variables.push((name, has_location));
            }
        }
        if let Some(program) = unit.line_program {
            let mut rows = program.rows();
            while let Some((_, row)) = rows.next_row().unwrap() {
                if !row.end_sequence()
                    && let Some(line) = row.line()
                {
                    info.lines.push(line.get());
                    info.line_addresses.push(row.address());
                }
            }
        }
    }
    info
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn debug_dwarf_covers_parameters_locals_lines_and_native_execution() {
    let source = include_str!("../example/debug_session.wi");
    let build = Build::new(source, &["--debug"]);
    assert_eq!(build.output(), "6\n");
    let info = inspect(&build.bytes());
    assert!(
        info.functions.iter().any(|name| name == "twice"),
        "{info:?}"
    );
    assert!(info.functions.iter().any(|name| name == "main"), "{info:?}");
    for name in ["value", "doubled", "count"] {
        assert!(info.variables.contains(&(name.into(), true)), "{info:?}");
    }
    assert!(info.lines.contains(&7), "{info:?}");
    assert!(info.lines.contains(&8), "{info:?}");
    assert!(
        info.lines.contains(&3),
        "return expression lost its source position: {info:?}"
    );
    assert!(info.frames, "native unwind information missing");
    let sidecar = fs::read_to_string(format!("{}.wsmap", build.binary.display())).unwrap();
    assert!(sidecar.contains("function name=twice"));
    assert!(sidecar.contains("statement kind=let line=7"));
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn release_omits_willow_dwarf_but_release_debug_retains_it() {
    let source = "fn main() { println(42); }";
    let release = Build::new(source, &["--release"]);
    assert_eq!(release.output(), "42\n");
    assert!(inspect(&release.bytes()).functions.is_empty());
    assert!(!PathBuf::from(format!("{}.wsmap", release.binary.display())).exists());
    let debug = Build::new(source, &["--release", "--debug-info"]);
    assert_eq!(debug.output(), "42\n");
    assert!(
        inspect(&debug.bytes())
            .functions
            .iter()
            .any(|name| name == "main")
    );
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn branches_loops_defer_and_shadowed_bindings_keep_behavior() {
    let source = "fn sum(n: i64) -> i64 {\nlet mut total = 0;\nlet mut i = 0;\nwhile i < n {\nif i == 2 { let total = 10; println(total); }\ntotal = total + i;\ni = i + 1;\n}\ndefer { println(99); }\nreturn total;\n}\nfn main() { println(sum(4)); }\n";
    let build = Build::new(source, &["--debug"]);
    assert_eq!(build.output(), "10\n99\n6\n");
    let info = inspect(&build.bytes());
    assert!(
        info.variables
            .iter()
            .any(|(name, location)| name == "total" && *location),
        "{info:?}"
    );
    assert_eq!(
        info.variables
            .iter()
            .filter(|(name, _)| name == "total")
            .count(),
        2,
        "{info:?}"
    );
    assert!(
        !info.variables.iter().any(|(name, _)| name.contains('$')),
        "{info:?}"
    );
    assert!(info.lines.contains(&6), "{info:?}");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn immediate_assignments_and_return_operands_retain_source_lines() {
    let build = Build::new(
        "fn choose(flag: bool) -> i64 {\nlet mut value = 1;\nprintln(value);\nvalue = 2;\nprintln(value);\nif flag { return value; }\nreturn 7;\n}\nfn main() { println(choose(true)); }\n",
        &["--debug"],
    );
    assert_eq!(build.output(), "1\n2\n2\n");
    let info = inspect(&build.bytes());
    for line in [4, 6, 7] {
        assert!(info.lines.contains(&line), "line {line}: {info:?}");
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn independent_defer_locals_keep_distinct_declarations() {
    let build = Build::new(
        "fn main() {\ndefer { let x = 1; println(x); }\ndefer { let x = 2.5; println(x); }\n}\n",
        &["--debug"],
    );
    assert_eq!(build.output(), "2.5\n1\n");
    let info = inspect(&build.bytes());
    assert_eq!(
        info.variables
            .iter()
            .filter(|(name, _)| name.split('$').next() == Some("x"))
            .count(),
        2,
        "{info:?}"
    );
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn dead_reassignment_cannot_report_an_aliased_old_value() {
    let build = Build::new(
        "fn main() {\nlet mut x = 1;\nlet y = x;\nx = 2;\nprintln(y);\n}\n",
        &["--debug"],
    );
    assert_eq!(build.output(), "1\n");
    let info = inspect(&build.bytes());
    assert!(
        info.variables.contains(&("x".into(), true)),
        "stale x location: {info:?}"
    );
    assert!(info.variables.contains(&("y".into(), true)), "{info:?}");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn scalar_types_and_heap_backed_locals_do_not_fabricate_locations() {
    let source = "fn values(n: i64, x: f64, ok: bool) {\nlet text = \"hi\";\nprintln(n); println(x); println(ok); println(text);\n}\nfn main() { values(-7, 1.5, true); }\n";
    let build = Build::new(source, &["--debug"]);
    assert_eq!(build.output(), "-7\n1.5\ntrue\nhi\n");
    let info = inspect(&build.bytes());
    for name in ["n", "x", "ok"] {
        assert!(info.variables.contains(&(name.into(), true)), "{info:?}");
    }
    // The location refers to the actual GC-updated root, not an SSA copy.
    assert!(info.variables.contains(&("text".into(), true)), "{info:?}");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn debug_storage_has_bounded_generated_code_overhead() {
    let build = Build::new(include_str!("../example/debug_session.wi"), &["--debug"]);
    let without = build
        .dir
        .join(if cfg!(windows) { "plain.exe" } else { "plain" });
    let mut options = willow_compiler::CompilerOptions::debug();
    options.target.emit_debug_info = false;
    options.target.emit_source_map = false;
    willow_compiler::compile(
        build.dir.join("debug source.wi").to_str().unwrap(),
        without.to_str().unwrap(),
        &options,
        None,
    )
    .unwrap();
    let sizes = |bytes: &[u8]| {
        let object = object::File::parse(bytes).unwrap();
        let mut sizes: Vec<_> = object
            .symbols()
            .filter_map(|symbol| {
                let name = symbol.name().ok()?.trim_start_matches('_');
                matches!(name, "twice" | "willow_user_main")
                    .then(|| (name.to_string(), symbol.size()))
            })
            .collect();
        sizes.sort();
        sizes
    };
    let with = sizes(&fs::read(&build.binary).unwrap());
    let without = sizes(&fs::read(without).unwrap());
    assert_eq!(with.len(), 2);
    for ((name, debug_size), (plain_name, plain_size)) in with.iter().zip(&without) {
        assert_eq!(name, plain_name);
        assert!(
            *debug_size >= *plain_size && *debug_size <= *plain_size + 256,
            "{with:?} versus {without:?}"
        );
    }
    eprintln!("Generated symbol sizes with debug storage {with:?}; without {without:?}");
}

#[cfg(unix)]
#[test]
fn debug_cli_preserves_exit_status_arguments_and_cleans_artifacts() {
    use std::os::unix::fs::PermissionsExt;
    let build = Build::new("fn main() { let count = 3; println(count); }", &["--debug"]);
    let tools = build.dir.join("tools");
    fs::create_dir(&tools).unwrap();
    let fake = tools.join("gdb");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$WILLOW_DEBUG_CAPTURE\"\nwhile [ $# -gt 0 ]; do\n if [ \"$1\" = --command ]; then shift; cat \"$1\" > \"$WILLOW_DEBUG_SCRIPT\"; fi\n shift\ndone\nexit 23\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let capture = build.dir.join("arguments");
    let script = build.dir.join("script");
    let path = std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args([
            "--debugger",
            "gdb",
            "--batch",
            "--command",
            "print count",
            "--",
            "a b",
            "--flag",
        ])
        .env("PATH", path)
        .env("WILLOW_DEBUG_CAPTURE", &capture)
        .env("WILLOW_DEBUG_SCRIPT", &script)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let arguments = fs::read_to_string(capture).unwrap();
    let args: Vec<_> = arguments.lines().collect();
    assert!(args.ends_with(&["a b", "--flag"]));
    let executable = PathBuf::from(args[args.iter().position(|arg| *arg == "--args").unwrap() + 1]);
    assert!(
        !executable.parent().unwrap().exists(),
        "debug artifacts leaked"
    );
    let commands = fs::read_to_string(script).unwrap();
    assert!(
        commands.contains("debug source.wi\":1\nrun\nprint count\n"),
        "{commands}"
    );
}

#[test]
#[ignore = "requires a host with GDB and permission to trace child processes"]
fn native_gdb_break_step_next_continue_backtrace_locals_and_print() {
    let build = Build::new(include_str!("../example/debug_session.wi"), &["--debug"]);
    // Assertions run in the debugger so each command is checked at its own
    // stop. A later successful command must not hide an earlier wrong frame,
    // source line, unavailable value, or inferior-startup failure.
    let commands = [
        r##"python
import gdb
import os
def check_stop(marker, names, line):
    frame = gdb.selected_frame()
    sal = frame.find_sal()
    assert frame.name() in names, (marker, frame.name())
    assert sal.symtab is not None, marker
    assert os.path.basename(sal.symtab.fullname()) == "debug source.wi", (marker, sal.symtab.fullname())
    assert sal.line == line, (marker, sal.line)
    print("WILLOW_CHECK:" + marker)
def check_value(name, expected):
    value = gdb.parse_and_eval(name)
    assert not value.is_optimized_out, name
    assert int(value) == expected, (name, str(value), expected)
check_stop("entry", ("main", "willow_user_main"), 7)
end"##,
        "step",
        r##"python
check_stop("step", ("main", "willow_user_main"), 8)
check_value("count", 3)
assert "count = 3" in gdb.execute("locals", to_string=True)
print("WILLOW_CHECK:locals")
end"##,
        "break twice",
        "continue",
        r##"python
check_stop("breakpoint", ("twice",), 2)
check_value("value", 3)
caller = gdb.selected_frame().older()
assert caller is not None
assert caller.name() in ("main", "willow_user_main"), caller.name()
assert caller.find_sal().line == 8, caller.find_sal().line
trace = gdb.execute("backtrace", to_string=True)
assert "#0" in trace and "#1" in trace and "twice" in trace, trace
print(trace)
print("WILLOW_CHECK:caller-and-parameter")
end"##,
        "next",
        r##"python
check_stop("next", ("twice",), 3)
check_value("doubled", 6)
end"##,
        "finish",
        r##"python
# A return can stop on the call instruction or the following source line.
assert gdb.selected_frame().name() in ("main", "willow_user_main")
assert gdb.selected_frame().find_sal().line in (8, 9)
if gdb.selected_frame().find_sal().line == 8:
    gdb.execute("next")
check_stop("return", ("main", "willow_user_main"), 9)
check_value("count", 6)
end"##,
        "continue",
        r##"python
assert len(gdb.selected_inferior().threads()) == 0
print("WILLOW_CHECK:exit")
end"##,
    ];
    let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
    command
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args(["--debugger", "gdb", "--batch"]);
    for instruction in commands {
        command.args(["--command", instruction]);
    }
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    for marker in [
        "entry",
        "step",
        "locals",
        "breakpoint",
        "caller-and-parameter",
        "next",
        "return",
        "exit",
    ] {
        assert!(
            output.contains(&format!("WILLOW_CHECK:{marker}")),
            "{output}"
        );
    }
    assert!(output.contains("exited normally"), "{output}");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn rooted_reference_aggregate_and_scope_debug_storage() {
    let build = Build::new(include_str!("../example/debug_storage.wi"), &["--debug"]);
    assert_eq!(build.output(), "hello world!\n11\n7\nhello world!\n5\n");
    let info = inspect(&build.bytes());
    for name in ["text", "count", "pair", "total"] {
        assert!(info.variables.contains(&(name.into(), true)), "{info:?}");
    }
    assert!(info.scopes.len() >= 2, "{info:?}");
    assert!(
        info.scopes.iter().all(|ranges| !ranges.is_empty()),
        "{info:?}"
    );
    assert_eq!(
        info.variables
            .iter()
            .filter(|(name, _)| name == "total")
            .count(),
        2
    );
    assert!(!info.variables.iter().any(|(name, _)| name.contains('$')));
}

const ASYNC_DEBUG_SOURCE: &str = "fn worker(seed: i64) -> i64 {\nlet mut kept = seed + 10;\nlet greeting = \"hello\" + \" async\";\nsleep(1);\nkept = kept + 1;\ngc_collect();\nprintln(greeting);\nreturn kept;\n}\nfn main() { println(worker(2)); }\n";

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn async_frame_debug_locations_survive_resume_and_gc() {
    let source = ASYNC_DEBUG_SOURCE;
    let build = Build::new(source, &["--debug"]);
    assert_eq!(build.output(), "hello async\n13\n");
    let info = inspect(&build.bytes());
    for name in ["seed", "kept", "greeting"] {
        assert!(info.variables.contains(&(name.into(), true)), "{info:?}");
    }
}

// Evaluate the emitted DWARF, not a second implementation of its formulas.
// This proves indirection follows mutation/relocation; it is not native tracing.
fn evaluated_address(bytes: &[u8], relocated_base: u64) -> u64 {
    let expr = gimli::Expression(gimli::EndianSlice::new(bytes, gimli::LittleEndian));
    let mut evaluation = expr.evaluation(gimli::Encoding {
        format: gimli::Format::Dwarf32,
        version: 4,
        address_size: 8,
    });
    let mut state = evaluation.evaluate().unwrap();
    loop {
        state = match state {
            gimli::EvaluationResult::Complete => break,
            gimli::EvaluationResult::RequiresFrameBase => {
                evaluation.resume_with_frame_base(0x1000).unwrap()
            }
            gimli::EvaluationResult::RequiresMemory { address, size, .. } => {
                assert_eq!(size, 8);
                let value = match address {
                    0x1000..0x2000 => 0x2000, // debug table points to actual slot/cell
                    0x2000 => relocated_base, // collector-updated reference-cell base
                    0x2008 => 16,             // reference-cell byte offset
                    _ => panic!("unexpected read {address:#x}"),
                };
                evaluation
                    .resume_with_memory(gimli::Value::Generic(value))
                    .unwrap()
            }
            other => panic!("unexpected evaluation {other:?}"),
        };
    }
    match evaluation.result()[0].location {
        gimli::Location::Address { address } => address,
        other => panic!("unexpected location {other:?}"),
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn emitted_reference_expression_follows_relocated_cell_base() {
    let build = Build::new(
        "fn change(reference_value: &mut i64) { reference_value = reference_value + 1; }\nfn main() { let mut rooted_value = 1; change(&mut rooted_value); println(rooted_value); }",
        &["--debug"],
    );
    assert_eq!(build.output(), "2\n");
    let info = inspect(&build.bytes());
    let location = |name: &str| &info.locations.iter().find(|(n, _)| n == name).unwrap().1;
    assert_eq!(evaluated_address(location("rooted_value"), 0x3000), 0x2000);
    assert_eq!(
        evaluated_address(location("reference_value"), 0x3000),
        0x3010
    );
    assert_eq!(
        evaluated_address(location("reference_value"), 0x5000),
        0x5010
    );
}

#[test]
#[ignore = "requires GDB with Python support; does not trace an inferior"]
fn gdb_offline_resolves_source_names_in_nested_scopes() {
    let build = Build::new(include_str!("../example/debug_storage.wi"), &["--debug"]);
    let script = build.dir.join("scope.gdb");
    fs::write(
        &script,
        r#"python
import gdb
for stop, declaration in [(16, 15), (18, 13)]:
    _, locations = gdb.decode_line("debug source.wi:" + str(stop))
    assert locations
    for location in locations:
        block = gdb.block_for_pc(location.pc)
        symbol, _ = gdb.lookup_symbol("total", block)
        assert symbol is not None, (stop, location.pc)
        assert symbol.name == "total", symbol.name
        assert symbol.line == declaration, (stop, symbol.line)
print("WILLOW_CHECK:lexical-lookup")
end
"#,
    )
    .unwrap();
    let result = Command::new("gdb")
        .args([
            "--nx",
            "--quiet",
            "--batch",
            "-iex",
            "set auto-load off",
            "-iex",
            "set debuginfod enabled off",
            "-iex",
            "set complaints 100",
        ])
        .arg(&build.binary)
        .arg("--command")
        .arg(script)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&result.stderr).contains("During symbol reading"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("WILLOW_CHECK:lexical-lookup"));
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_storage_mutation_gc_aggregates_and_shadowing() {
    let build = Build::new(include_str!("../example/debug_storage.wi"), &["--debug"]);
    let commands = [
        "break \"debug source.wi\":5",
        "break \"debug source.wi\":16",
        "break \"debug source.wi\":18",
        "continue",
        r#"python
import gdb
def text_value(name):
    value = gdb.parse_and_eval(name)
    length = int(value.dereference()["len"])
    return gdb.selected_inferior().read_memory(int(value) + 8, length).tobytes().decode("utf-8")
assert gdb.selected_frame().find_sal().line == 5
assert int(gdb.parse_and_eval("count")) == 5
assert text_value("text") == "hello world!"
print("WILLOW_CHECK:reference-after-gc")
end"#,
        "continue",
        r#"python
assert gdb.selected_frame().find_sal().line == 16
assert int(gdb.parse_and_eval("total")) == 11
print("WILLOW_CHECK:inner-binding")
end"#,
        "continue",
        r#"python
assert gdb.selected_frame().find_sal().line == 18
assert int(gdb.parse_and_eval("total")) == 7
assert int(gdb.parse_and_eval("count")) == 5
assert text_value("text") == "hello world!"
assert int(gdb.parse_and_eval("pair.payload")) == 5
print("WILLOW_CHECK:outer-root-and-aggregate")
end"#,
        "continue",
    ];
    let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
    command
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args(["--debugger", "gdb", "--batch"]);
    for instruction in commands {
        command.args(["--command", instruction]);
    }
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    for marker in [
        "reference-after-gc",
        "inner-binding",
        "outer-root-and-aggregate",
    ] {
        assert!(
            output.contains(&format!("WILLOW_CHECK:{marker}")),
            "{output}"
        );
    }
    assert!(output.contains("exited normally"), "{output}");
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_async_frame_values_after_resume_and_gc() {
    let build = Build::new(ASYNC_DEBUG_SOURCE, &["--debug"]);
    let result = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args([
            "--debugger",
            "gdb",
            "--batch",
            "--command",
            "break \"debug source.wi\":7",
            "--command",
            "continue",
            "--command",
            r#"python
import gdb
assert gdb.selected_frame().find_sal().line == 7
assert int(gdb.parse_and_eval("kept")) == 13
value = gdb.parse_and_eval("greeting")
length = int(value.dereference()["len"])
assert gdb.selected_inferior().read_memory(int(value) + 8, length).tobytes() == b"hello async"
print("WILLOW_CHECK:async-after-resume-and-gc")
end"#,
            "--command",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(
        output.contains("WILLOW_CHECK:async-after-resume-and-gc"),
        "{output}"
    );
    assert!(output.contains("exited normally"), "{output}");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn interface_pairs_and_reference_dispatch_keep_native_behavior() {
    let build = Build::new(
        include_str!("regressions/interface_reference_params.wi"),
        &["--debug"],
    );
    assert_eq!(
        build.output(),
        "15\n20\n15\n75\n45\n5\n25\n<name!>\n6\n1\n6\n11\n18\n105\n300\n"
    );
    let info = inspect(&build.bytes());
    for name in ["step", "jump", "s", "label"] {
        assert!(info.variables.contains(&(name.into(), true)), "{info:?}");
    }
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_step_enters_source_callee() {
    let build = Build::new(include_str!("../example/debug_session.wi"), &["--debug"]);
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args([
            "--debugger",
            "gdb",
            "--batch",
            "--command",
            "next",
            "--command",
            "step",
            "--command",
            "python assert gdb.selected_frame().name() == 'twice', gdb.selected_frame().name()",
            "--command",
            "python assert gdb.selected_frame().find_sal().line == 2",
            "--command",
            "python assert int(gdb.parse_and_eval('value')) == 3",
            "--command",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("exited normally"));
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_command_failure_is_not_hidden_by_later_success() {
    let build = Build::new("fn main() {}", &["--debug"]);
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args([
            "--debugger",
            "gdb",
            "--batch",
            "--command",
            "willow_invalid_command",
            "--command",
            "echo UNREACHABLE_MARKER",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Undefined command"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("UNREACHABLE_MARKER"));
}

/// Each stop is an explicit source breakpoint, never a timed observation.
fn check_native_visibility(source: &str, stops: &[(&str, &str)]) {
    let build = Build::new(source, &["--debug"]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
    command
        .arg("debug")
        .arg(build.dir.join("debug source.wi"))
        .args(["--debugger", "gdb", "--batch"]);
    for (marker, assertion) in stops {
        let line = source
            .lines()
            .position(|line| line.contains(marker))
            .unwrap()
            + 1;
        for instruction in [
            format!("tbreak \"debug source.wi\":{line}"),
            "continue".into(),
            format!("python assert gdb.selected_frame().find_sal().line == {line}"),
            format!("python {assertion}"),
        ] {
            command.args(["--command", &instruction]);
        }
    }
    command.args(["--command", "continue"]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("exited normally"));
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_visibility_begins_after_shadow_initializer() {
    check_native_visibility(
        "fn main() {\n let x = 1;\n if true {\n println(x); // before\n let x = x + 1; // initializer\n println(x); // after\n }\n println(x); // outside\n}",
        &[
            ("// before", "assert int(gdb.parse_and_eval('x')) == 1"),
            ("// initializer", "assert int(gdb.parse_and_eval('x')) == 1"),
            ("// after", "assert int(gdb.parse_and_eval('x')) == 2"),
            ("// outside", "assert int(gdb.parse_and_eval('x')) == 1"),
        ],
    );
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_visibility_range_and_collection_loop_bindings() {
    for iterable in ["0..2", "[0, 1]"] {
        let source = format!(
            "fn main() {{\n let x = 99;\n for x in {iterable} {{\n println(x); // iteration\n }}\n println(x); // outside\n}}"
        );
        check_native_visibility(
            &source,
            &[
                ("// iteration", "assert int(gdb.parse_and_eval('x')) == 0"),
                ("// iteration", "assert int(gdb.parse_and_eval('x')) == 1"),
                ("// outside", "assert int(gdb.parse_and_eval('x')) == 99"),
            ],
        );
    }
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_visibility_select_receivers_and_enclosing_scope() {
    for tail in ["", "println(outer); // tail"] {
        for selected in ["a", "b"] {
            let source = format!(
                "fn main() {{\n let outer = 7;\n let a = Channel<i64>::with_capacity(1);\n let b = Channel<i64>::with_capacity(1);\n {selected}.send(42);\n select {{\n let value = a.recv() => {{\n println(value); // selected-a\n }}\n let value = b.recv() => {{\n println(value); // selected-b\n }}\n }}\n {tail}\n}}"
            );
            let marker = format!("// selected-{selected}");
            check_native_visibility(
                &source,
                &[(
                    &marker,
                    "assert int(gdb.parse_and_eval('value')) == 42; assert int(gdb.parse_and_eval('outer')) == 7; assert gdb.execute('info locals', to_string=True).count('value =') == 1",
                )],
            );
        }
    }
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_visibility_select_join_binding_and_tail_match() {
    check_native_visibility(
        "fn worker() -> i64 { return 42; }\nfn main() {\n let outer = 7;\n let channel = Channel<i64>::new();\n let task = spawn worker();\n select {\n let value = channel.recv() => { println(value); }\n let value = task.join() => {\n println(value); // joined\n }\n }\n match outer {\n 7 => {\n println(outer); // matched\n }\n _ => {}\n }\n}",
        &[
            (
                "// joined",
                "assert int(gdb.parse_and_eval('value')) == 42; assert int(gdb.parse_and_eval('outer')) == 7; assert gdb.execute('info locals', to_string=True).count('value =') == 1",
            ),
            (
                "// matched",
                "assert int(gdb.parse_and_eval('outer')) == 7; assert 'value =' not in gdb.execute('info locals', to_string=True)",
            ),
        ],
    );
}

#[test]
#[ignore = "requires GDB with Python support and permission to trace child processes"]
fn native_gdb_visibility_retains_last_used_root_after_gc_and_resume() {
    for suspension in ["", "sleep(1);"] {
        let source = format!(
            "fn main() {{\n let text = \"hello\" + \" world\";\n println(text);\n {suspension}\n gc_collect();\n println(99); // collected\n}}"
        );
        check_native_visibility(
            &source,
            &[(
                "// collected",
                "value = gdb.parse_and_eval('text'); assert int(value) != 0; assert int(value.dereference()['len']) == 11; assert gdb.selected_inferior().read_memory(int(value) + 8, 11).tobytes() == b'hello world'",
            )],
        );
    }
}

// Apple Silicon uses authenticated returns; scan complete AArch64 instructions
// so return-like bytes spanning adjacent instructions are not mistaken for one.
fn native_return_offsets(architecture: object::Architecture, bytes: &[u8]) -> Vec<usize> {
    match architecture {
        object::Architecture::X86_64 => bytes
            .windows(2)
            .enumerate()
            .filter_map(|(offset, pair)| (pair == [0x5d, 0xc3]).then_some(offset))
            .collect(),
        object::Architecture::Aarch64 => bytes
            .chunks_exact(4)
            .enumerate()
            .filter_map(|(index, instruction)| {
                let word = u32::from_le_bytes(instruction.try_into().unwrap());
                // RET Xn, RETAA, RETAB. Cranelift enables the B-key form on macOS.
                (word & 0xffff_fc1f == 0xd65f_0000 || matches!(word, 0xd65f_0bff | 0xd65f_0fff))
                    .then_some(index * 4)
            })
            .collect(),
        architecture => panic!("unsupported debug-test architecture {architecture:?}"),
    }
}

#[test]
#[cfg(target_arch = "aarch64")]
fn aarch64_generated_returns_match_teardown_detection() {
    use cranelift_codegen::ir::{
        AbiParam, Function, InstBuilder, StackSlotData, StackSlotKind, types,
    };
    use cranelift_codegen::settings::{self, Configurable};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    for optimization in ["none", "speed"] {
        for allocator in ["single_pass", "backtracking"] {
            for signing in [false, true] {
                for pauth in [false, true] {
                    for bkey in [false, true] {
                        let mut flags = settings::builder();
                        flags.set("opt_level", optimization).unwrap();
                        flags.set("regalloc_algorithm", allocator).unwrap();
                        flags.set("preserve_frame_pointers", "true").unwrap();
                        let mut isa =
                            cranelift_codegen::isa::lookup("aarch64-apple-darwin".parse().unwrap())
                                .unwrap();
                        for (name, enabled) in [
                            ("sign_return_address", signing),
                            ("sign_return_address_all", signing),
                            ("has_pauth", pauth),
                            ("sign_return_address_with_bkey", bkey),
                        ] {
                            isa.set(name, if enabled { "true" } else { "false" })
                                .unwrap();
                        }
                        let isa = isa.finish(settings::Flags::new(flags)).unwrap();
                        let mut signature =
                            cranelift_codegen::ir::Signature::new(isa.default_call_conv());
                        signature.params.push(AbiParam::new(types::I64));
                        signature.returns.push(AbiParam::new(types::I64));
                        let mut function = Function::with_name_signature(
                            cranelift_codegen::ir::UserFuncName::user(0, 0),
                            signature,
                        );
                        let slot = function.create_sized_stack_slot(StackSlotData::new(
                            StackSlotKind::ExplicitSlot,
                            16,
                            3,
                        ));
                        let mut context = FunctionBuilderContext::new();
                        let mut builder = FunctionBuilder::new(&mut function, &mut context);
                        let entry = builder.create_block();
                        builder.append_block_params_for_function_params(entry);
                        builder.switch_to_block(entry);
                        let value = builder.block_params(entry)[0];
                        builder.ins().stack_store(types::I64, value, slot, 0);
                        let loaded = builder.ins().stack_load(types::I64, types::I64, slot, 0);
                        builder.ins().return_(&[loaded]);
                        builder.seal_all_blocks();
                        builder.finalize(isa.frontend_config());
                        let mut context = cranelift_codegen::Context::for_function(function);
                        let code = context.compile(&*isa, &mut Default::default()).unwrap();
                        let bytes = code.code_buffer();
                        let offsets = native_return_offsets(object::Architecture::Aarch64, bytes);
                        assert_eq!(
                            offsets.len(),
                            1,
                            "{optimization}/{allocator}/{signing}/{pauth}/{bkey}: {bytes:02x?}"
                        );
                        let word = u32::from_le_bytes(
                            bytes[offsets[0]..offsets[0] + 4].try_into().unwrap(),
                        );
                        let expected = if signing && pauth {
                            if bkey { 0xd65f_0fff } else { 0xd65f_0bff }
                        } else {
                            0xd65f_03c0
                        };
                        assert_eq!(word, expected);
                    }
                }
            }
        }
    }
}

#[test]
fn aarch64_return_detection_covers_pointer_authentication() {
    for register in 0..32 {
        let bytes = (0xd65f_0000_u32 | (register << 5)).to_le_bytes();
        assert_eq!(
            native_return_offsets(object::Architecture::Aarch64, &bytes),
            [0]
        );
    }
    for word in [0xd65f_03c0_u32, 0xd65f_0bff, 0xd65f_0fff] {
        for padding in [0, 1, 8, 32] {
            let mut bytes = vec![0; padding * 4];
            bytes.extend(word.to_le_bytes());
            bytes.extend([0; 4]);
            bytes.extend(word.to_le_bytes());
            assert_eq!(
                native_return_offsets(object::Architecture::Aarch64, &bytes),
                [padding * 4, padding * 4 + 8]
            );
        }
        let mut unaligned = vec![0];
        unaligned.extend(word.to_le_bytes());
        unaligned.extend([0; 3]);
        assert!(native_return_offsets(object::Architecture::Aarch64, &unaligned).is_empty());
    }
    let unrelated: Vec<_> = [0xd503_201f_u32, 0xd61f_03c0, 0xd63f_03c0, 0xd503_23ff]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(native_return_offsets(object::Architecture::Aarch64, &unrelated).is_empty());
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn debugger_frame_locations_exclude_native_return_teardown() {
    let source = "fn choose(n:i64)->i64 { if n < 0 { return 1; } if n == 0 { return 2; } return n + 3; } fn main() { println(choose(-1)); println(choose(0)); println(choose(4)); }";
    for mode in [vec!["--debug"], vec!["--release", "--debug-info"]] {
        let build = Build::new(source, &mode);
        assert_eq!(build.output(), "1\n2\n7\n");
        let info = inspect(&build.bytes());
        let (_, ranges) = info
            .frame_locations
            .iter()
            .find(|(name, _)| name == "choose")
            .unwrap();
        assert!(!ranges.is_empty());
        let native = fs::read(&build.binary).unwrap();
        let object = object::File::parse(native.as_slice()).unwrap();
        let symbol = object
            .symbols()
            .find(|s| {
                s.name()
                    .is_ok_and(|n| n.trim_start_matches('_') == "choose")
            })
            .unwrap();
        let section = object
            .section_by_index(symbol.section_index().unwrap())
            .unwrap();
        let start = (symbol.address() - section.address()) as usize;
        let data = section.data().unwrap();
        // Mach-O omits symbol sizes and includes local labels inside functions.
        // The subprogram range bounds the whole body, including its epilogue.
        let (_, function_ranges) = info
            .function_ranges
            .iter()
            .find(|(name, _)| name == "choose")
            .unwrap();
        let (_, function_end) = function_ranges
            .iter()
            .find(|&&(begin, _)| begin == symbol.address())
            .unwrap();
        let end = (function_end - section.address()) as usize;
        assert!(start < end && end <= data.len());
        let bytes = &data[start..end];
        let offsets = native_return_offsets(object.architecture(), bytes);
        assert!(
            !offsets.is_empty(),
            "{mode:?}: no native teardown found: {bytes:02x?}"
        );
        for offset in offsets {
            let address = symbol.address() + offset as u64;
            assert!(
                ranges
                    .iter()
                    .all(|&(begin, end)| !(begin <= address && address < end)),
                "{mode:?}: teardown {address:x} inside {ranges:?}"
            );
        }
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "MSVC link.exe discards DWARF sections from the executable"
)]
fn debug_function_addresses_match_native_symbols() {
    let source = include_str!("../example/debug_function_addresses.wi");
    for mode in [vec!["--debug"], vec!["--release", "--debug-info"]] {
        let build = Build::new(source, &mode);
        assert_eq!(build.output(), "debug addresses\n13\n1\n2\n7\n-7\n");
        let info = inspect(&build.bytes());
        let native = fs::read(&build.binary).unwrap();
        let object = object::File::parse(native.as_slice()).unwrap();
        let symbols: std::collections::HashMap<_, _> = object
            .symbols()
            .filter_map(|symbol| {
                let name = symbol.name().ok()?.trim_start_matches('_');
                matches!(name, "before" | "choose" | "after").then(|| (name.to_owned(), symbol))
            })
            .collect();
        assert_eq!(symbols.len(), 3, "{mode:?}");
        let mut native_ranges = Vec::new();
        for name in ["before", "choose", "after"] {
            let symbol = &symbols[name];
            let (_, ranges) = info
                .function_ranges
                .iter()
                .find(|(n, _)| n == name)
                .unwrap();
            assert_eq!(ranges.len(), 1, "{mode:?}: {name}: {ranges:?}");
            let (begin, end) = ranges[0];
            assert_eq!(begin, symbol.address(), "{mode:?}: {name}");
            assert!(end > begin, "{mode:?}: {name}");
            if symbol.size() != 0 {
                assert_eq!(end, begin + symbol.size(), "{mode:?}: {name}");
            }
            let section = object
                .section_by_index(symbol.section_index().unwrap())
                .unwrap();
            assert!(
                end <= section.address() + section.size(),
                "{mode:?}: {name}"
            );
            let (_, frames) = info
                .frame_locations
                .iter()
                .find(|(n, _)| n == name)
                .unwrap();
            assert!(!frames.is_empty(), "{mode:?}: {name}");
            assert!(
                frames.iter().all(|&(a, b)| begin <= a && a < b && b <= end),
                "{mode:?}: {name}: {frames:?}"
            );
            assert!(
                info.line_addresses
                    .iter()
                    .any(|&address| begin <= address && address < end),
                "{mode:?}: {name}: no source rows in function"
            );
            native_ranges.push((begin, end));
        }
        native_ranges.sort_unstable();
        assert!(
            native_ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0),
            "{mode:?}: {native_ranges:?}"
        );
        assert!(
            info.line_addresses
                .iter()
                .all(
                    |address| info.function_ranges.iter().any(|(_, ranges)| ranges
                        .iter()
                        .any(|(begin, end)| begin <= address && address < end))
                ),
            "{mode:?}: source row outside all functions: {info:?}"
        );
    }
}
