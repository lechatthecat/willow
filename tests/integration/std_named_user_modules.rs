//! A project module named like a std function module (`text`, `time`, ...).
//!
//! Every file sees the builtin function modules, but they declare no types, so
//! a qualified `text::Edit` must resolve to the user's module only where that
//! module is imported, and report the missing import everywhere else.
use super::support::*;

const FUNCTION_MODULES: [&str; 7] = ["text", "time", "env", "fs", "path", "net", "parallel"];

/// The declaring module, a file that re-exports a value of its enum, and a
/// file that matches on it with `user_head` in front.
fn project(module: &str, user_head: &str, user_body: &str) -> TestProject {
    let decl = "import std::collections::Array;\n\
        pub enum Edit { Keep(i64), Del }\n\
        pub fn one() -> Edit { return Edit::Keep(1); }\n\
        pub interface Animal { fn name(self) -> String; }\n\
        pub class Dog implements Animal { pub fn name(self) -> String { return \"d\"; } }\n\
        pub fn pet() -> Animal { return new Dog(); }\n";
    let other = format!(
        "import {module}::{{Edit, one, Animal, pet}};\n\
         pub fn get() -> Edit {{ return one(); }}\n\
         pub fn animal() -> Animal {{ return pet(); }}\n"
    );
    let user = format!("import other::{{get, animal}};\n{user_head}\n{user_body}\n");
    TestProject::new(
        "std_named_module",
        &[
            (&format!("{module}.wi"), decl),
            ("other.wi", &other),
            ("user.wi", &user),
            ("main.wi", "import user::f;\nfn main() { println(f()); }\n"),
        ],
    )
}

fn check(project: &TestProject) -> (bool, String) {
    let output = project.check("main.wi");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn error_codes(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("error["))
        .filter_map(|rest| rest.split(']').next())
        .collect()
}

fn assert_only_missing_import(stderr: &str, module: &str, ty: &str) {
    assert_eq!(error_codes(stderr), ["E0350"], "{stderr}");
    assert!(
        stderr.contains(&format!(
            "cannot name type `{module}::{ty}`: module `{module}` is not imported"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("import `{module}` in this file")),
        "{stderr}"
    );
}

const TUPLE_MATCH: &str =
    "pub fn f() -> i64 { return match get() { M::Edit::Keep(k) => k, _ => 0 }; }";

#[test]
fn qualified_enum_pattern_in_non_main_file_reports_missing_import_for_every_function_module() {
    for module in FUNCTION_MODULES {
        let body = TUPLE_MATCH.replace("M::", &format!("{module}::"));
        let (ok, stderr) = check(&project(module, "", &body));
        assert!(!ok, "{module}: {stderr}");
        assert_only_missing_import(&stderr, module, "Edit");
    }
}

#[test]
fn qualified_enum_pattern_resolves_to_imported_user_module_for_every_function_module() {
    for module in FUNCTION_MODULES {
        let body = TUPLE_MATCH.replace("M::", &format!("{module}::"));
        let (ok, stderr) = check(&project(module, &format!("import {module};"), &body));
        assert!(ok, "{module}: {stderr}");
    }
}

#[test]
fn qualified_enum_pattern_in_main_file_reports_missing_import() {
    let project = TestProject::new(
        "std_named_module_main",
        &[
            (
                "text.wi",
                "pub enum Edit { Keep(i64), Del }\npub fn one() -> Edit { return Edit::Keep(1); }\n",
            ),
            (
                "other.wi",
                "import text::{Edit, one};\npub fn get() -> Edit { return one(); }\n",
            ),
            (
                "main.wi",
                "import other::get;\nfn main() { println(match get() { text::Edit::Keep(k) => k, _ => 0 }); }\n",
            ),
        ],
    );
    let (ok, stderr) = check(&project);
    assert!(!ok, "{stderr}");
    assert_only_missing_import(&stderr, "text", "Edit");
}

#[test]
fn qualified_unit_variant_pattern_reports_missing_import() {
    let body = "pub fn f() -> i64 { return match get() { text::Edit::Del => 1, _ => 0 }; }";
    let (ok, stderr) = check(&project("text", "", body));
    assert!(!ok, "{stderr}");
    assert_only_missing_import(&stderr, "text", "Edit");
}

#[test]
fn qualified_enum_pattern_through_ordinary_module_has_no_cascade() {
    let body = TUPLE_MATCH.replace("M::", "shape::");
    let (ok, stderr) = check(&project("shape", "", &body));
    assert!(!ok, "{stderr}");
    assert_only_missing_import(&stderr, "shape", "Edit");
}

#[test]
fn qualified_class_pattern_without_import_reports_missing_import() {
    for module in ["text", "shape"] {
        let body = format!(
            "pub fn f() -> String {{ return match animal() {{ {module}::Dog(d) => d.name(), _ => \"x\" }}; }}"
        );
        let (ok, stderr) = check(&project(module, "", &body));
        assert!(!ok, "{module}: {stderr}");
        assert_only_missing_import(&stderr, module, "Dog");
    }
}

#[test]
fn qualified_class_pattern_with_import_says_to_name_the_class_bare() {
    for module in ["text", "shape"] {
        let body = format!(
            "pub fn f() -> String {{ return match animal() {{ {module}::Dog(d) => d.name(), _ => \"x\" }}; }}"
        );
        let (ok, stderr) = check(&project(module, &format!("import {module};"), &body));
        assert!(!ok, "{module}: {stderr}");
        assert_eq!(error_codes(&stderr), ["E1205"], "{module}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "class pattern `{module}::Dog(..)` cannot be module-qualified"
            )),
            "{module}: {stderr}"
        );
        assert!(
            stderr.contains(&format!("import {module}::Dog;")),
            "{module}: {stderr}"
        );
        assert!(!stderr.contains("enum pattern"), "{module}: {stderr}");
    }
}

#[test]
fn bare_class_pattern_after_class_import_is_accepted() {
    let body = "pub fn f() -> String { return match animal() { Dog(d) => d.name(), _ => \"x\" }; }";
    let (ok, stderr) = check(&project("text", "import text::Dog;", body));
    assert!(ok, "{stderr}");
}

#[test]
fn qualified_type_annotation_reports_missing_import() {
    let body = "pub fn f() -> i64 { let e: text::Edit = get(); return 0; }";
    let (ok, stderr) = check(&project("text", "", body));
    assert!(!ok, "{stderr}");
    assert_only_missing_import(&stderr, "text", "Edit");
}

#[test]
fn item_import_of_user_enum_named_like_function_module_is_accepted() {
    let body = "pub fn f() -> i64 { return match get() { Edit::Keep(k) => k, Edit::Del => 0 }; }";
    let (ok, stderr) = check(&project("text", "import text::Edit;", body));
    assert!(ok, "{stderr}");
}

#[test]
fn builtin_function_module_call_still_needs_no_user_module() {
    let project = TestProject::new(
        "std_function_module_call",
        &[(
            "main.wi",
            "import std::text;\nfn main() { println(text::from_scalar(65)); }\n",
        )],
    );
    let (ok, stderr) = check(&project);
    assert!(ok, "{stderr}");
}

#[test]
fn imported_user_module_runs_qualified_patterns() {
    let body = "pub fn f() -> i64 { return match get() { text::Edit::Keep(k) => k + 41, text::Edit::Del => 0 }; }";
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "text.wi",
                "pub enum Edit { Keep(i64), Del }\npub fn one() -> Edit { return Edit::Keep(1); }\n",
            ),
            (
                "other.wi",
                "import text::{Edit, one};\npub fn get() -> Edit { return one(); }\n",
            ),
            (
                "user.wi",
                &format!("import other::get;\nimport text;\n{body}\n"),
            ),
            ("main.wi", "import user::f;\nfn main() { println(f()); }\n"),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

// One real exported function from each function module. The last column is
// checked only, so filesystem/network operations never execute in this matrix.
const STD_FUNCTION_CASES: [(&str, &str, &str); 7] = [
    ("text", "from_scalar", "65"),
    ("time", "now_ns", ""),
    ("env", "arg", "0"),
    ("fs", "exists", "\"missing\""),
    ("path", "is_absolute", "\"relative\""),
    ("net", "bind", "\"127.0.0.1:0\""),
    ("parallel", "map", "[1].freeze(), |n: i64| n"),
];

fn shadow_project(module: &str, imports: &str, body: &str, non_entry: bool) -> TestProject {
    let caller = format!("{imports}\npub fn probe() {{ {body} }}\n");
    let main = if non_entry {
        "import caller; fn main() { caller::probe(); }".to_string()
    } else {
        format!("{caller}\nfn main() {{ probe(); }}")
    };
    TestProject::new(
        "std_shadow_diagnostics",
        &[
            (&format!("{module}.wi"), "pub fn level() -> i64 { 42 }"),
            ("caller.wi", &caller),
            ("main.wi", &main),
        ],
    )
}

fn assert_shadow_hint(stderr: &str, module: &str, function: &str) {
    assert_eq!(error_codes(stderr), ["E0350"], "{stderr}");
    assert!(
        stderr.contains(&format!("function `{function}` not found")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "user module `{module}` shadows the std module `std::{module}`"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("import std::{module} as std_{module};")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("std_{module}::{function}")),
        "{stderr}"
    );
}

#[test]
fn std_shadow_diagnostics_calls_and_values_all_modules_import_forms_and_files() {
    for (module, function, args) in STD_FUNCTION_CASES {
        for imports in [
            format!("import {module};"),
            format!("import {module}::level;"),
        ] {
            for non_entry in [false, true] {
                for body in [
                    format!("{module}::{function}({args});"),
                    format!("let f = {module}::{function};"),
                ] {
                    let (ok, stderr) = check(&shadow_project(module, &imports, &body, non_entry));
                    assert!(!ok, "{module}, {imports}, {non_entry}, {body}: {stderr}");
                    assert_shadow_hint(&stderr, module, function);
                }
            }
        }
    }
}

#[test]
fn std_shadow_diagnostics_absent_std_function_has_no_hint() {
    for module in FUNCTION_MODULES {
        for non_entry in [false, true] {
            for body in [
                format!("{module}::missing();"),
                format!("let f = {module}::missing;"),
            ] {
                let (ok, stderr) = check(&shadow_project(
                    module,
                    &format!("import {module};"),
                    &body,
                    non_entry,
                ));
                assert!(!ok, "{stderr}");
                assert_eq!(error_codes(&stderr), ["E0350"], "{stderr}");
                assert!(!stderr.contains("shadows"), "{stderr}");
                assert!(!stderr.contains("help:"), "{stderr}");
            }
        }
    }
}

#[test]
fn std_shadow_diagnostics_alias_fix_and_user_function_both_resolve() {
    for (module, function, args) in STD_FUNCTION_CASES {
        for non_entry in [false, true] {
            let imports = format!("import {module}; import std::{module} as std_{module};");
            let body = format!("{module}::level(); std_{module}::{function}({args});");
            let (ok, stderr) = check(&shadow_project(module, &imports, &body, non_entry));
            assert!(ok, "{module}, {non_entry}: {stderr}");
            assert!(!stderr.contains("shadows"), "{stderr}");
        }
    }
}

#[test]
fn std_shadow_diagnostics_fully_qualified_calls_and_values_suggest_import() {
    for (module, function, args) in STD_FUNCTION_CASES {
        for non_entry in [false, true] {
            for body in [
                format!("std::{module}::{function}({args});"),
                format!("let f = std::{module}::{function};"),
            ] {
                let (ok, stderr) = check(&shadow_project(module, "", &body, non_entry));
                assert!(!ok, "{stderr}");
                assert_eq!(error_codes(&stderr), ["E0350"], "{stderr}");
                assert!(
                    stderr.contains(&format!("add `import std::{module};`")),
                    "{stderr}"
                );
                assert!(!stderr.contains("shadows"), "{stderr}");
            }
        }
    }
}

#[test]
fn std_shadow_diagnostics_single_file_import_guidance_and_short_form() {
    for (module, function, args) in STD_FUNCTION_CASES {
        for imports in [String::new(), format!("import std::{module};")] {
            let source = format!("{imports} fn main() {{ std::{module}::{function}({args}); }}");
            let (ok, stderr) = check(&TestProject::new(
                "std_qualified_single",
                &[("main.wi", &source)],
            ));
            assert!(!ok, "{stderr}");
            assert_eq!(error_codes(&stderr), ["E0350"], "{stderr}");
            assert!(
                stderr.contains(&format!("import std::{module};")),
                "{stderr}"
            );
            let source = format!("{imports} fn main() {{ {module}::{function}({args}); }}");
            let (ok, stderr) = check(&TestProject::new(
                "std_short_single",
                &[("main.wi", &source)],
            ));
            assert!(ok, "{module}: {stderr}");
        }
    }
}

#[test]
fn std_shadow_diagnostics_nested_paths_do_not_match_a_leaf_std_name() {
    for body in ["tools::env::arg(0);", "let f = tools::env::arg;"] {
        let project = TestProject::new(
            "std_nested",
            &[
                ("tools/env.wi", "pub fn level() -> i64 { 42 }"),
                (
                    "main.wi",
                    &format!("import tools::env; fn main() {{ {body} }}"),
                ),
            ],
        );
        let (ok, stderr) = check(&project);
        assert!(!ok, "{stderr}");
        let expected = if body.starts_with("let ") {
            "E0502"
        } else {
            "E0350"
        };
        assert_eq!(error_codes(&stderr), [expected], "{stderr}");
        assert!(!stderr.contains("shadows"), "{stderr}");
        assert!(!stderr.contains("import std::"), "{stderr}");
    }
}

#[test]
fn std_shadow_diagnostics_user_alias_does_not_hide_builtin_module() {
    for (module, function, args) in STD_FUNCTION_CASES {
        for non_entry in [false, true] {
            let project = shadow_project(
                module,
                &format!("import {module} as user_module;"),
                &format!("user_module::level(); {module}::{function}({args});"),
                non_entry,
            );
            let (ok, stderr) = check(&project);
            assert!(ok, "{module}, {non_entry}: {stderr}");
        }
    }
}

#[test]
fn std_shadow_diagnostics_private_function_is_not_a_missing_std_function() {
    let project = TestProject::new(
        "std_private",
        &[
            ("env.wi", "fn arg(n: i64) -> i64 { n }"),
            ("main.wi", "import env; fn main() { env::arg(0); }"),
        ],
    );
    let (ok, stderr) = check(&project);
    assert!(!ok, "{stderr}");
    assert_eq!(error_codes(&stderr), ["E0402"], "{stderr}");
    assert!(!stderr.contains("shadows"), "{stderr}");
}

#[test]
fn std_shadow_diagnostics_unknown_qualified_std_function_has_no_hint() {
    for body in ["std::env::missing();", "let f = std::env::missing;"] {
        let source = format!("fn main() {{ {body} }}");
        let (ok, stderr) = check(&TestProject::new("std_unknown", &[("main.wi", &source)]));
        assert!(!ok, "{stderr}");
        assert_eq!(error_codes(&stderr), ["E0350"], "{stderr}");
        assert!(!stderr.contains("help:"), "{stderr}");
        assert!(!stderr.contains("shadows"), "{stderr}");
    }
}

#[test]
fn std_shadow_diagnostics_alias_restores_builtin_without_replacing_user_identity() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("env.wi", "pub fn level() -> i64 { 42 }"),
            (
                "main.wi",
                "import env as envelope; fn main() { println(envelope::level()); println(env::args_len()); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n0\n");
}

#[test]
fn std_shadow_diagnostics_repeated_failures_emit_one_hint_each() {
    for count in [1, 8, 32] {
        let body = "env::arg(0);\n".repeat(count);
        let (ok, stderr) = check(&shadow_project("env", "import env;", &body, true));
        assert!(!ok, "{stderr}");
        assert_eq!(error_codes(&stderr), vec!["E0350"; count], "{stderr}");
        assert_eq!(
            stderr.matches("note: the user module").count(),
            count,
            "{stderr}"
        );
        assert_eq!(
            stderr
                .matches("help: add `import std::env as std_env;`")
                .count(),
            count,
            "{stderr}"
        );
    }
}

#[test]
fn std_shadow_diagnostics_nested_user_module_import_shadows_short_std_name() {
    let project = TestProject::new(
        "std_nested_shadow",
        &[
            ("tools/env.wi", "pub fn level() -> i64 { 42 }"),
            ("main.wi", "import tools::env; fn main() { env::arg(0); }"),
        ],
    );
    let (ok, stderr) = check(&project);
    assert!(!ok, "{stderr}");
    assert_shadow_hint(&stderr, "env", "arg");
    project.write_file("main.wi", "import tools::env; import std::env as std_env; fn main() { env::level(); std_env::arg(0); }");
    let (ok, stderr) = check(&project);
    assert!(ok, "{stderr}");
}

#[test]
fn std_shadow_diagnostics_user_alias_named_env_and_empty_module() {
    for (name, declaration, imports) in [
        (
            "envelope",
            "pub fn level() -> i64 { 42 }",
            "import envelope as env;",
        ),
        ("env", "pub enum Level { High, Low }", "import env;"),
    ] {
        let project = TestProject::new(
            "std_alias_shadow",
            &[
                (&format!("{name}.wi"), declaration),
                (
                    "main.wi",
                    &format!("{imports} fn main() {{ let f = env::arg; }}"),
                ),
            ],
        );
        let (ok, stderr) = check(&project);
        assert!(!ok, "{stderr}");
        assert_shadow_hint(&stderr, "env", "arg");
    }
}

#[test]
fn std_shadow_diagnostics_alias_function_value_runs() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("text.wi", "pub fn level() -> i64 { 42 }"),
            (
                "main.wi",
                "import text; import std::text as std_text; fn main() { let user = text::level; println(user()); let f = |n: i64| std_text::from_scalar(n); println(f(65)); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\nA\n");
}

#[test]
fn std_shadow_diagnostics_builtin_values_request_a_lambda_before_lowering() {
    for (module, function, _) in STD_FUNCTION_CASES {
        for alias in [module, "std_module"] {
            let source = format!(
                "import std::{module} as {alias}; fn main() {{ let f = {alias}::{function}; }}"
            );
            let (ok, stderr) = check(&TestProject::new(
                "std_builtin_value",
                &[("main.wi", &source)],
            ));
            assert!(!ok, "{stderr}");
            assert_eq!(error_codes(&stderr), ["E1012"], "{stderr}");
            assert!(
                stderr.contains("wrap the call in a lambda instead"),
                "{stderr}"
            );
            assert!(
                stderr.contains(&format!("{alias}::{function}(")),
                "{stderr}"
            );
            assert!(!stderr.contains("shadows"), "{stderr}");
        }
    }
}
