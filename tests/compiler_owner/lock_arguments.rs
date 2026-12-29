use super::{Project, compare_revision, diagnostic_text, fs};

#[test]
fn lock_cycle_and_contract_diagnostics_share_source_phase() {
    let project = Project::new();
    for (target, waits, io) in [
        ("pure", true, true),
        ("risk", true, true),
        ("risk", false, true),
        ("pure", false, true),
    ] {
        fs::write(project.0.join("main.wi"), format!(
            "class G{{pub static a:Mutex<i64>=Mutex::new(1);}}fn pure(x:i64)->i64{{return x;}}fn risk(x:i64)->i64{{{}{}return x;}}fn apply(f:fn(i64)->i64)->i64{{return f(1);}}@effects(no_io)fn safe(){{lock G::a as y{{apply({target});}}}}fn main(){{safe();}}",
            if io { "println(x);" } else { "" },
            if waits { "lock G::a as x{}" } else { "" }
        )).unwrap();
        let checked = compare_revision(&project, &["check", "main.wi"]);
        let text = diagnostic_text(&checked);
        assert_eq!(checked.status.success(), target == "pure", "{text}");
        assert_eq!(text.contains("E2610"), target == "risk" && io, "{text}");
        assert_eq!(text.contains("E2605"), target == "risk" && waits, "{text}");
    }
}

#[test]
fn unused_templates_keep_actual_lock_order_cycles() {
    for generic in [false, true] {
        let project = Project::new();
        for (revision, cycle) in [false, true, false, true].into_iter().enumerate() {
            fs::write(project.0.join("main.wi"), format!(
                "{}class G{{pub static a:Mutex<i64>=Mutex::new(1);pub static b:Mutex<i64>=Mutex::new(2);}}fn unused{}{{{}}}fn main(){{}}",
                "\n".repeat(revision),
                if generic { "<T>(value:T)" } else { "()" },
                if cycle { "lock G::a as x{lock G::a as y{}}" } else { "lock G::a as x{}lock G::b as y{}" }
            )).unwrap();
            let checked = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(
                checked.status.success(),
                !cycle,
                "{}",
                diagnostic_text(&checked)
            );
            if cycle {
                assert!(diagnostic_text(&checked).contains("E2605"));
            }
        }
    }
}

#[test]
fn argument_selected_lock_order_matches_cold_across_edits() {
    // Six local/imported forms, each safe -> waiting -> safe -> waiting. Unrelated calls
    // preserve the same coarse callback union throughout every revision.
    for imported in [false, true] {
        for call in [
            "prov::apply(TARGET);",
            "let f=TARGET;prov::apply(f);",
            "let f=prov::apply;f(TARGET);",
            "prov::apply(|x:i64|->i64{return TARGET(x);});",
            "prov::forward(TARGET);",
            "prov::apply(pure);prov::apply(TARGET);",
        ] {
            let project = Project::new();
            fs::write(project.0.join("prov.wi"), "pub fn apply(f:fn(i64)->i64)->i64{return f(1);}pub fn forward(f:fn(i64)->i64)->i64{return apply(f);}").unwrap();
            for (revision, target) in ["pure", "risk", "pure", "risk"].into_iter().enumerate() {
                let body = call.replace("TARGET", target);
                let body = if imported {
                    body
                } else {
                    body.replace("prov::", "")
                };
                let declarations = if imported {
                    "import prov;"
                } else {
                    "fn apply(f:fn(i64)->i64)->i64{return f(1);}fn forward(f:fn(i64)->i64)->i64{return apply(f);}"
                };
                let catalog = if imported {
                    "prov::apply(pure);prov::apply(risk);prov::forward(pure);prov::forward(risk);"
                } else {
                    "apply(pure);apply(risk);forward(pure);forward(risk);"
                };
                fs::write(project.0.join("main.wi"), format!(
                "{}{declarations}class G{{pub static a:Mutex<i64>=Mutex::new(1);}}fn pure(x:i64)->i64{{return x;}}fn risk(x:i64)->i64{{lock G::a as y{{y;}}return x;}}fn catalog(){{{catalog}}}fn safe(){{lock G::a as y{{{body}}}}}fn main(){{catalog();safe();}}",
                "\n".repeat(revision * 3)
            )).unwrap();
                let checked = compare_revision(&project, &["check", "main.wi"]);
                assert_eq!(
                    checked.status.success(),
                    target == "pure",
                    "{call}: {}",
                    diagnostic_text(&checked)
                );
                if target == "risk" {
                    assert!(
                        ["E2604", "E2605"]
                            .iter()
                            .any(|code| diagnostic_text(&checked).contains(code)),
                        "{}",
                        diagnostic_text(&checked)
                    );
                }
            }
        }
    }
}

#[test]
fn retained_lock_call_rechecks_imported_callback_body() {
    let project = Project::new();
    fs::write(
        project.0.join("main.wi"),
        "import prov;fn main(){prov::safe();}",
    )
    .unwrap();
    for (revision, wait) in [false, true, false, true, false].into_iter().enumerate() {
        fs::write(project.0.join("prov.wi"), format!(
            "{}class G{{pub static a:Mutex<i64>=Mutex::new(1);}}fn apply(f:fn(i64)->i64)->i64{{return f(1);}}fn callback(x:i64)->i64{{{}return x;}}pub fn safe(){{lock G::a as y{{apply(callback);}}}}",
            "\n".repeat(revision * 2),
            if wait { "lock G::a as y{y;}" } else { "" }
        )).unwrap();
        let checked = compare_revision(&project, &["check", "main.wi"]);
        assert_eq!(
            checked.status.success(),
            !wait,
            "{}",
            diagnostic_text(&checked)
        );
        if wait {
            assert!(
                diagnostic_text(&checked).contains("E2605"),
                "{}",
                diagnostic_text(&checked)
            );
        }
    }
}
