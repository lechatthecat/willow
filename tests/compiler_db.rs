#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Deterministic query counts across distinct module graph shapes.
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-compiler-db-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, module: &str, source: impl AsRef<str>) {
        std::fs::write(self.0.join(format!("{module}.wi")), source.as_ref()).unwrap();
    }

    fn build(&self) -> Output {
        self.command()
            .arg("-o")
            .arg(self.0.join("app"))
            .output()
            .unwrap()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
        command
            .current_dir(&self.0)
            .arg("build")
            .arg("main.wi")
            .env("WILLOW_QUERY_STATS", "1")
            // Counts describe one cold build; the persistent query cache
            // would let a repeated build reuse the first one's results.
            .env("WILLOW_QUERY_CACHE", "0")
            // Machine-code reuse would likewise change a repeated build.
            .env("WILLOW_CODEGEN_CACHE", "0");
        command
    }

    /// Everything a build reports, with per-query timings and cargo status
    /// lines normalized so two runs are comparable byte for byte:
    /// diagnostics, `[lir]`, `[panic-effects]` and `[query-stats]` lines, the
    /// LIR dump, and the program output.
    fn observable_outputs(&self) -> Vec<String> {
        let build = self
            .command()
            .arg("-o")
            .arg(self.0.join("app"))
            .env("WILLOW_LIR_LOG", "1")
            .env("WILLOW_PANIC_EFFECTS_LOG", "1")
            .output()
            .unwrap();
        // Imported modules report the resolved path, which can spell the temp
        // directory differently (Windows 8.3 names, macOS `/var`).
        let resolved = std::fs::canonicalize(&self.0).unwrap();
        let normalize = |bytes: Vec<u8>| {
            let mut text = String::from_utf8(bytes)
                .unwrap()
                .replace(resolved.to_str().unwrap(), "<project>")
                .replace(self.0.to_str().unwrap(), "<project>")
                .lines()
                // The runtime auto-build's cargo status line carries a
                // wall-clock duration; it is ANSI-colored when
                // CARGO_TERM_COLOR=always (as in CI).
                .filter(|line| !strip_ansi(line).trim_start().starts_with("Finished `"))
                .fold(String::new(), |mut text, line| {
                    text.push_str(line);
                    text.push('\n');
                    text
                });
            let mut position = 0;
            while let Some(start) = text[position..].find("compute_ns=") {
                let start = position + start + "compute_ns=".len();
                let end = text[start..]
                    .find(|c: char| !c.is_ascii_digit())
                    .map_or(text.len(), |end| start + end);
                text.replace_range(start..end, "_");
                position = start + 1;
            }
            text
        };
        let stderr = normalize(build.stderr);
        let lir = self.command().arg("--emit-lir").output().unwrap();
        let run = if build.status.success() {
            let run = Command::new(self.0.join("app")).output().unwrap();
            format!(
                "{:?}\n{}",
                run.status.code(),
                String::from_utf8_lossy(&run.stdout)
            )
        } else {
            String::new()
        };
        vec![
            format!("{:?}", build.status.code()),
            stderr,
            String::from_utf8(lir.stdout).unwrap(),
            normalize(lir.stderr),
            run,
        ]
    }

    fn assert_build(&self, units: usize, expected: usize) {
        let output = self.build();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let reports: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("[query-stats] "))
            .collect();
        assert_eq!(reports.len(), 1, "{stderr}");
        // Source units plus the bundled `std::collections`. Each is checked
        // by the template pre-pass and the final pass; the bundled templates
        // are validated by one more checker.
        let checked = units + BUNDLED_UNITS;
        for (key, expected) in [
            ("type_checkers", 2 * checked + 1),
            ("nonpreemptible_helpers", checked),
            ("peak_ast", 1),
            ("peak_checker", 1),
            ("peak_declared", 1),
            ("peak_lir", 1),
        ] {
            let value = reports[0]
                .split_whitespace()
                .filter_map(|field| field.split_once('='))
                .find_map(|(name, value)| (name == key).then_some(value))
                .unwrap_or_else(|| panic!("missing {key}: {stderr}"));
            assert_eq!(value, expected.to_string(), "{key}: {stderr}");
        }
        assert_unit_hydrates(reports[0], units, &stderr);
        // Unit queries also run for the bundled unit; its template bodies are
        // only typed through instantiations, which these programs never make.
        for (query, expected) in [
            ("visible_scope", checked),
            ("unit_scope", checked),
            ("typed_body", units),
            ("normalized_body", units),
            ("lir_body", units),
            ("lir_unit", checked),
        ] {
            let record = reports[0]
                .split_whitespace()
                .find_map(|field| field.strip_prefix(&format!("{query}[")))
                .unwrap_or_else(|| panic!("missing {query}: {stderr}"));
            let computations = record
                .split(',')
                .find_map(|field| field.strip_prefix("computations="))
                .unwrap();
            assert_eq!(computations, expected.to_string(), "{query}: {stderr}");
        }
        let run = Command::new(self.0.join("app")).output().unwrap();
        assert!(run.status.success(), "{run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            format!("{expected}\n")
        );
    }
}

/// Remove ANSI CSI escape sequences (`ESC [ ... final-byte`).
fn strip_ansi(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

/// The bundled `std::collections` unit, resolved before project modules.
const BUNDLED_UNITS: usize = 1;
const BUNDLED_FILE: usize = 1;

/// Each source unit is hydrated once for the template pre-pass (which also
/// expands it), once to check it and once to declare it, in debug builds too:
/// debug metadata reads the declare-pass tree. The bundled unit owns templates,
/// so it is also hydrated to collect them and again to expand its instances.
fn assert_unit_hydrates(report: &str, units: usize, stderr: &str) {
    let by_file = report
        .split_whitespace()
        .find_map(|field| field.strip_prefix("hydrates_by_file="))
        .unwrap_or_else(|| panic!("missing hydrates_by_file: {stderr}"));
    let counts: Vec<_> = by_file
        .split(',')
        .map(|pair| pair.split_once(':').unwrap().1)
        .collect();
    assert_eq!(
        counts.len(),
        units + BUNDLED_UNITS,
        "hydrates_by_file: {stderr}"
    );
    assert!(
        counts
            .iter()
            .enumerate()
            .all(|(file, count)| { *count == if file == BUNDLED_FILE { "5" } else { "3" } }),
        "hydrates_by_file: {stderr}"
    );
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn debug_and_release_builds_hydrate_each_unit_a_bounded_number_of_times() {
    let project = Project::new();
    project.write("leaf", "pub fn value() -> i64 { return 1; }");
    project.write(
        "mid",
        "import leaf; pub fn value() -> i64 { return leaf::value() + 1; }",
    );
    project.write(
        "main",
        "import leaf; import mid; fn main() { println(mid::value() + leaf::value()); }",
    );
    for release in [false, true] {
        let mut command = project.command();
        if release {
            command.arg("--release");
        }
        let output = command
            .arg("-o")
            .arg(project.0.join("app"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let report = stderr
            .lines()
            .find(|line| line.starts_with("[query-stats] "))
            .unwrap_or_else(|| panic!("no report: {stderr}"));
        assert_unit_hydrates(report, 3, &stderr);
        let source_map = project.0.join("app.wsmap");
        assert_eq!(source_map.exists(), !release, "{stderr}");
        if !release {
            let text = std::fs::read_to_string(source_map).unwrap();
            // One section per unit, including the bundled one.
            assert_eq!(text.matches("\n---\n").count(), 3, "{text}");
        }
        let run = Command::new(project.0.join("app")).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&run.stdout), "3\n");
    }
}

#[test]
fn chain_queries_compute_once_per_unit() {
    for count in [1, 4, 16] {
        let project = Project::new();
        project.write("unit0", "pub fn value() -> i64 { return 1; }");
        for index in 1..count {
            let previous = index - 1;
            project.write(
                &format!("unit{index}"),
                format!("import unit{previous}; pub fn value() -> i64 {{ return unit{previous}::value() + 1; }}"),
            );
        }
        let last = count - 1;
        project.write(
            "main",
            format!("import unit{last}; fn main() {{ println(unit{last}::value()); }}"),
        );
        project.assert_build(count + 1, count);
    }
}

#[test]
fn fanout_queries_compute_once_per_unit() {
    for count in [1, 4, 16] {
        let project = Project::new();
        let mut imports = String::new();
        let mut calls = Vec::new();
        for index in 0..count {
            project.write(
                &format!("leaf{index}"),
                format!("pub fn value() -> i64 {{ return {}; }}", index + 1),
            );
            imports.push_str(&format!("import leaf{index};\n"));
            calls.push(format!("leaf{index}::value()"));
        }
        project.write(
            "main",
            format!("{imports} fn main() {{ println({}); }}", calls.join(" + ")),
        );
        project.assert_build(count + 1, count * (count + 1) / 2);
    }
}

#[test]
fn diamonds_aliases_and_repeated_imports_share_queries() {
    for count in [1, 4, 16] {
        let project = Project::new();
        project.write("shared", "pub fn value() -> i64 { return 1; }");
        let mut imports = String::from(
            "import shared as direct; import shared as direct; import shared::value as shared_value;\n",
        );
        let mut calls = vec!["direct::value()".to_string(), "shared_value()".to_string()];
        for index in 0..count {
            project.write(
                &format!("branch{index}"),
                "import shared as base; import shared::value as alias; pub fn value() -> i64 { return base::value() + alias(); }",
            );
            imports.push_str(&format!("import branch{index} as arm{index};\n"));
            calls.push(format!("arm{index}::value()"));
        }
        project.write(
            "main",
            format!("{imports} fn main() {{ println({}); }}", calls.join(" + ")),
        );
        project.assert_build(count + 2, 2 * count + 2);
    }
}

#[test]
fn importing_file_back_to_entry_is_a_cycle() {
    let project = Project::new();
    project.write("main", "import worker; fn main() { worker::run(); }");
    project.write("worker", "import main; pub fn run() {}");
    let output = project.build();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "entry cycle unexpectedly compiled"
    );
    assert!(stderr.contains("E0403"), "{stderr}");
    assert!(!project.0.join("app").exists(), "cycle emitted a binary");
}

#[test]
fn injected_default_closures_keep_concrete_body_identity() {
    let project = Project::new();
    project.write(
        "main",
        r#"
        interface Value {
            fn value(self) -> i64 {
                let extra = 40;
                let f = |x: i64| { let nested = |y: i64| y + extra; return nested(x); };
                return f(2);
            }
        }
        class A implements Value {}
        class B implements Value {}
        fn main() { let a = new A(); let b = new B(); println(a.value() + b.value()); }
    "#,
    );
    let output = project.build();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new(project.0.join("app")).output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "84\n");
}

#[test]
fn imported_default_closures_are_bound_to_each_concrete_unit() {
    let project = Project::new();
    project.write(
        "proto",
        r#"
        pub interface Value {
            fn value(self) -> i64 {
                let extra = 40;
                let f = |x: i64| { let nested = |y: i64| y + extra; return nested(x); };
                return f(2);
            }
        }
    "#,
    );
    project.write("a", "import proto::Value; pub class A implements Value {}");
    project.write("b", "import proto::Value; pub class B implements Value {}");
    project.write("main", "import a; import b; fn main() { let x = new a::A(); let y = new b::B(); println(x.value() + y.value()); }");
    let output = project.build();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new(project.0.join("app")).output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "84\n");
}

/// A project whose main imports the same units in the given order. Every
/// query kind is exercised: cross-unit inheritance and slots, an injected
/// interface default, lambdas with resolved panic-effect edges, and errors
/// in three different units.
fn write_permutable_project(project: &Project, imports: &[&str], with_errors: bool) {
    project.write(
        "base",
        r#"
        pub open class Base {
            pub fn base_value(self) -> i64 { return 1; }
            pub open fn name(self) -> String { return "base"; }
        }
        pub interface Describe { fn describe(self) -> String { let f = |x: String| { return x + "!"; }; return f("d"); } }
        pub fn risky(x: i64) -> i64 { if x < 0 { panic("negative"); } return x; }
        "#,
    );
    project.write(
        "leaf",
        r#"
        import base;
        pub class Leaf extends base::Base implements base::Describe {
            pub override fn name(self) -> String { return "leaf"; }
        }
        pub fn value() -> i64 { let g = |x: i64| { return base::risky(x) * 2; }; let h = |x: i64| { return x; }; return g(3) + h(0); }
        "#,
    );
    project.write(
        "other",
        r#"
        import base;
        pub class Other extends base::Base implements base::Describe {}
        pub fn value() -> i64 { return base::risky(4); }
        "#,
    );
    let errors = if with_errors {
        "let broken: i64 = \"text\";"
    } else {
        ""
    };
    let imports: Vec<_> = imports
        .iter()
        .map(|unit| format!("import {unit};"))
        .collect();
    project.write(
        "main",
        format!(
            "{}\nfn main() {{ {errors} let l = new leaf::Leaf(); let o = new other::Other(); \
             let b: base::Base = l; \
             println(l.name() + o.name() + l.describe() + o.describe()); \
             println(leaf::value() + other::value() + b.base_value()); }}",
            imports.join(" ")
        ),
    );
    if with_errors {
        project.write(
            "other",
            "import base; pub class Other extends base::Base {} pub fn value() -> bool { return base::risky(4); }",
        );
        project.write(
            "leaf",
            "import base; pub fn value() -> i64 { return base::risky(\"bad\"); }\n\
             pub class Leaf extends base::Base { override fn name(self) -> String { return 1; } }",
        );
    }
}

/// Split a report into records (one diagnostic with its labels, one log
/// line, one stats line) so the set of records can be compared when only the
/// order in which independent units were reached differs.
fn records(report: &str) -> Vec<String> {
    let mut records: Vec<String> = Vec::new();
    for line in report.lines() {
        let starts_record = [
            "error[",
            "warning[",
            "[lir]",
            "[panic-effects]",
            "[query-stats]",
            "[codegen-cache]",
            "compiled ",
            "Error:",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix));
        match records.last_mut() {
            Some(current) if !starts_record => {
                current.push('\n');
                current.push_str(line);
            }
            _ => records.push(file_order_free(line)),
        }
    }
    records.sort();
    records
}

/// File ids follow import order, so per-file hydration counts are compared
/// as a multiset: the same units are hydrated equally often in any order.
fn file_order_free(line: &str) -> String {
    line.split(' ')
        .map(|field| match field.strip_prefix("hydrates_by_file=") {
            Some(counts) => {
                let mut counts: Vec<_> = counts
                    .split(',')
                    .filter_map(|entry| entry.split_once(':').map(|(_, count)| count))
                    .collect();
                counts.sort_unstable();
                format!("hydrates_by_file={}", counts.join(","))
            }
            None => field.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Spec 9.4: results are a function of the inputs, never of the order in
/// which the driver evaluated queries. Repeated runs of one project permute
/// hash-seeded iteration and must be byte-identical. Permuting the import
/// order permutes unit/file ids and the order independent units are reached;
/// every per-unit record, the entry LIR dump and the program output must
/// still be identical.
#[test]
fn permuted_evaluation_order_gives_identical_diagnostics_and_lir() {
    for with_errors in [false, true] {
        let mut outputs = Vec::new();
        for imports in [
            ["base", "leaf", "other"],
            ["other", "leaf", "base"],
            ["leaf", "other", "base"],
        ] {
            let project = Project::new();
            write_permutable_project(&project, &imports, with_errors);
            let first = project.observable_outputs();
            let second = project.observable_outputs();
            assert!(
                first == second,
                "repeated build differs:\n{first:#?}\n---\n{second:#?}"
            );
            outputs.push(first);
        }
        let expected = &outputs[0];
        assert_eq!(
            expected[0],
            if with_errors { "Some(1)" } else { "Some(0)" },
            "{}",
            expected[1]
        );
        if with_errors {
            assert!(expected[1].contains("E0201"), "{}", expected[1]);
            assert!(expected[3].contains("E0201"), "{}", expected[3]);
        } else {
            assert!(expected[1].contains("[lir] compiling"), "{}", expected[1]);
            // $lambda.0 is the copied default's lambda whose interface lives
            // in another unit (conservative), 1 calls `risky`, 2 is call-free.
            for (index, fact) in [(0, "may-panic"), (1, "may-panic"), (2, "no-panic")] {
                let line = format!("[panic-effects] leaf.$lambda.{index}: {fact}");
                assert!(expected[1].contains(&line), "{line}\n{}", expected[1]);
            }
            assert!(expected[2].contains("fn main"), "{}", expected[2]);
            assert_eq!(expected[4], "Some(0)\nleafbased!d!\n11\n");
        }
        for (index, actual) in outputs.iter().enumerate().skip(1) {
            for (field, (expected, actual)) in expected.iter().zip(actual).enumerate() {
                let same = match field {
                    1 | 3 => records(expected) == records(actual),
                    _ => expected == actual,
                };
                assert!(
                    same,
                    "permutation {index} field {field} differs:\n{expected}\n---\n{actual}"
                );
            }
        }
    }
}

/// Queries return diagnostics as values; only the driver may print or emit
/// them. Test-only code under `#[cfg(test)]` is exempt.
const FORBIDDEN_IN_QUERIES: &[&str] = &[
    "eprintln!",
    "println!",
    "eprint!",
    "print!",
    "emit_all",
    "emit_with",
    "emit_frontend_diagnostics",
];

/// Removes `//` comments and every item or statement guarded by
/// `#[cfg(test)]`, so the remaining text is the non-test code.
fn non_test_code(source: &str) -> String {
    let (uncommented, structural) = rust_scan_masks(source);
    let bytes = structural.as_bytes();
    let mut kept = String::with_capacity(uncommented.len());
    let mut cursor = 0;
    while let Some(offset) = structural[cursor..].find("#[cfg(test)]") {
        let start = cursor + offset;
        kept.push_str(&uncommented[cursor..start]);
        let mut index = start + "#[cfg(test)]".len();
        let mut depth = 0usize;
        while index < bytes.len() {
            match bytes[index] {
                b'{' | b'(' | b'[' => depth += 1,
                b'}' | b')' | b']' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 && bytes[index] == b'}' {
                        index += 1;
                        break;
                    }
                }
                b'}' | b')' | b']' => break,
                b';' | b',' if depth == 0 => {
                    index += 1;
                    break;
                }
                _ => {}
            }
            index += 1;
        }
        cursor = index;
    }
    kept.push_str(&uncommented[cursor..]);
    kept
}

// Ignore delimiters and comment markers inside literals while retaining literal
// bytes in the result. Otherwise a Willow fixture containing "//" or an unmatched
// brace makes a cfg(test) module end early and reports its test-only println!.
fn rust_scan_masks(source: &str) -> (String, String) {
    let bytes = source.as_bytes();
    let mut uncommented = bytes.to_vec();
    let mut structural = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let mut comment = false;
        if bytes[i..].starts_with(b"//") {
            comment = true;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            comment = true;
            i += 2;
            let mut depth = 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if bytes[i] == b'r' {
            let mut quote = i + 1;
            while bytes.get(quote) == Some(&b'#') {
                quote += 1;
            }
            if bytes.get(quote) != Some(&b'"') {
                i += 1;
                continue;
            }
            let hashes = quote - i - 1;
            i = quote + 1;
            while i < bytes.len() {
                if bytes[i] == b'"'
                    && bytes
                        .get(i + 1..i + 1 + hashes)
                        .is_some_and(|tail| tail.iter().all(|b| *b == b'#'))
                {
                    i += 1 + hashes;
                    break;
                }
                i += 1;
            }
        } else if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => i = (i + 2).min(bytes.len()),
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
        } else if bytes[i] == b'\'' {
            // A lifetime has no closing quote after one character. Escaped char
            // literals may include unicode escapes, but cannot include a newline.
            let mut end = i + 1;
            if bytes.get(end) == Some(&b'\\') {
                end += 2;
                if bytes.get(end) == Some(&b'{') {
                    while end < bytes.len() && bytes[end] != b'}' {
                        end += 1;
                    }
                    end += 1;
                } else if bytes.get(i + 2) == Some(&b'x') {
                    end += 2;
                }
            } else if let Some(ch) = source.get(end..).and_then(|s| s.chars().next()) {
                end += ch.len_utf8();
            }
            if bytes.get(end) != Some(&b'\'') {
                i += 1;
                continue;
            }
            i = end + 1;
        } else {
            i += 1;
            continue;
        }
        structural[start..i].fill(b' ');
        if comment {
            uncommented[start..i].fill(b' ');
        }
    }
    (
        String::from_utf8(uncommented).unwrap(),
        String::from_utf8(structural).unwrap(),
    )
}

#[path = "support/rust_module_graph.rs"]
mod rust_module_graph;

fn query_diagnostic_violations(root: &std::path::Path) -> Vec<String> {
    use rust_module_graph::{collect_rs, module_graph, production_files};
    use std::collections::{HashMap, HashSet};
    let root = root.canonicalize().unwrap();
    let mut files = HashSet::new();
    collect_rs(&root, &mut files);
    assert!(!files.is_empty(), "no sources under {}", root.display());
    let roots = HashSet::from([root.join("mod.rs").canonicalize().unwrap()]);
    let mut candidates = HashMap::new();
    let graph = module_graph(files, &roots, |file, source| {
        if file.starts_with(&root) {
            let code = non_test_code(source);
            let forbidden: Vec<_> = FORBIDDEN_IN_QUERIES
                .iter()
                .filter(|needle| code.contains(**needle))
                .copied()
                .collect();
            if !forbidden.is_empty() {
                candidates.insert(file.to_path_buf(), forbidden);
            }
        }
    });
    let production = production_files(&graph, &roots).0;
    let mut violations = Vec::new();
    for (file, forbidden) in candidates {
        if production.contains(&file) {
            for needle in forbidden {
                violations.push(format!("{}: {needle}", file.display()));
            }
        }
    }
    violations.sort();
    violations
}

#[test]
fn compiler_db_queries_never_emit_diagnostics() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/compiler_db");
    let violations = query_diagnostic_violations(&root);
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

#[test]
fn diagnostic_scanner_follows_nested_test_modules_without_exempting_shared_files() {
    for (predicate, test_only) in [
        ("test", true),
        ("all(test, unix)", true),
        ("any(test, all(test, windows))", true),
        ("unix", false),
        ("any(test, unix)", false),
        ("not(test)", false),
    ] {
        for path_first in [false, true] {
            let project = Project::new();
            std::fs::create_dir_all(project.0.join("tree/top")).unwrap();
            let attributes = if path_first {
                format!("#[path = \"tree/top.rs\"] #[cfg({predicate})]")
            } else {
                format!("#[cfg({predicate})] #[path = \"tree/top.rs\"]")
            };
            for (name, source) in [
                ("mod.rs", format!("{attributes} mod branch; mod shared;")),
                (
                    "tree/top.rs",
                    "mod nested; #[path = \"../shared.rs\"] mod shared;".into(),
                ),
                (
                    "tree/top/nested.rs",
                    "#[path = \"../../leaf.rs\"] mod leaf; #[path = \"../top.rs\"] mod cycle;"
                        .into(),
                ),
                ("leaf.rs", "fn test_helper() { println!(\"test\"); }".into()),
                (
                    "shared.rs",
                    "fn shared() { println!(\"production\"); }".into(),
                ),
                (
                    "orphan.rs",
                    "fn orphan() { println!(\"production\"); }".into(),
                ),
            ] {
                std::fs::write(project.0.join(name), source).unwrap();
            }
            let violations = query_diagnostic_violations(&project.0);
            let expected = if test_only { 2 } else { 3 };
            assert_eq!(
                violations.len(),
                expected,
                "{predicate}/{path_first}: {violations:?}"
            );
            assert!(
                violations
                    .iter()
                    .any(|v| v.ends_with("shared.rs: println!"))
            );
            assert!(
                violations
                    .iter()
                    .any(|v| v.ends_with("orphan.rs: println!"))
            );
            assert_eq!(
                violations.iter().any(|v| v.ends_with("leaf.rs: println!")),
                !test_only
            );
        }
    }
}

#[test]
fn diagnostic_scanner_handles_inline_test_parents_and_fake_module_text() {
    let project = Project::new();
    std::fs::create_dir(project.0.join("nested")).unwrap();
    std::fs::write(
        project.0.join("mod.rs"),
        r##"
        #[cfg(test)] mod nested { mod helper; }
        // #[cfg(test)] mod orphan;
        const TEXT: &str = "#[cfg(test)] mod orphan;";
    "##,
    )
    .unwrap();
    std::fs::write(
        project.0.join("nested/helper.rs"),
        "fn test_helper() { println!(\"test\"); }",
    )
    .unwrap();
    std::fs::write(
        project.0.join("orphan.rs"),
        "fn orphan() { println!(\"production\"); }",
    )
    .unwrap();
    let violations = query_diagnostic_violations(&project.0);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].ends_with("orphan.rs: println!"));
}

#[test]
fn diagnostic_scanner_strips_only_test_code() {
    let source = "fn keep() { a(); }\n#[cfg(test)]\nmod tests { fn t() { eprintln!(\"x\"); } }\n\
                  struct S {\n    #[cfg(test)]\n    work: Cell<[usize; 4]>,\n    live: u8,\n}\n\
                  fn f() {\n    #[cfg(test)]\n    self.count(0);\n    println!(\"live\");\n}\n\
                  // eprintln! in a comment\n";
    let code = non_test_code(source);
    assert!(!code.contains("eprintln!"), "{code}");
    assert!(!code.contains("work"), "{code}");
    assert!(!code.contains("count"), "{code}");
    assert!(code.contains("live: u8"), "{code}");
    assert!(code.contains("println!(\"live\")"), "{code}");
    assert!(code.contains("fn keep"), "{code}");
}

#[test]
fn diagnostic_scanner_handles_literals_without_hiding_production_output() {
    for literal in [
        r#""// prefix {""#,
        r#""}""#,
        r##"r#"// } #[cfg(test)]"#"##,
        r###"br##"/* } */"##"###,
        r#"'}'"#,
        r#"'\\''"#,
    ] {
        let source = format!(
            "#[cfg(test)] mod tests {{ fn t() {{ let s = {literal}; println!(\"test\"); }} }} fn live() {{ println!(\"production\"); }}"
        );
        let code = non_test_code(&source);
        assert!(!code.contains("test"), "literal {literal}: {code}");
        assert!(code.contains("println!(\"production\")"), "{code}");
    }
    let code = non_test_code(
        "/* outer /* println! */ still comment */ fn f<'a>(x: &'a str) { println!(\"live\"); }",
    );
    assert_eq!(code.matches("println!").count(), 1);
    assert!(code.contains("fn f<'a>"));
}
