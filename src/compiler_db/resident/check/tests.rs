use super::*;
use crate::CompilerOptions;

#[derive(Default)]
struct Diagnostics(Vec<serde_json::Value>);
impl DiagnosticEmitter for Diagnostics {
    fn emit(&mut self, diagnostic: &Diagnostic, _: &dyn SourceLookup) -> std::io::Result<()> {
        self.0.push(serde_json::to_value(diagnostic).unwrap());
        Ok(())
    }
}

#[cfg(target_os = "linux")]
#[test]
fn retained_guard_covers_resolution_and_artifacts_until_admission() {
    use crate::compiler_db::persistent::{Bypass, completed::BEFORE_ENTRY};
    use std::{fs, os::unix::fs::symlink};
    #[derive(Default)]
    struct Located(Vec<serde_json::Value>);
    impl DiagnosticEmitter for Located {
        fn emit(&mut self, d: &Diagnostic, sources: &dyn SourceLookup) -> std::io::Result<()> {
            // Disk restoration can retain a retired file's ordinal.
            // Compare the actual path and bytes, preserving every span.
            let mut value = serde_json::to_value(d).unwrap();
            for (index, label) in d.labels.iter().enumerate() {
                let source = sources.get(label.span.file_id).unwrap();
                value["labels"][index]["span"]["file_id"] =
                    serde_json::json!([source.path, source.shown_path(), source.source]);
            }
            self.0.push(value);
            Ok(())
        }
    }
    let solver = crate::semantic::verification::Options::default().solver;
    let executable = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(&solver))
        .find(|path| path.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    for resident in [true, false] {
        for event in ["shadow", "obstruct"] {
            let project = super::super::tests::Project::new();
            let entry = project.0.join("main.wi");
            let shadow = project.0.join("leaf.wi");
            fs::create_dir(project.0.join("leaf")).unwrap();
            fs::write(
                project.0.join("leaf/mod.wi"),
                "pub fn one()->i64{return 1;}",
            )
            .unwrap();
            let proof = if event == "shadow" {
                ""
            } else {
                "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}"
            };
            fs::write(
                &entry,
                format!("import leaf;{proof} fn main(){{println(leaf::one());}}"),
            )
            .unwrap();
            let service = project.0.join("solver");
            symlink(&executable, &service).unwrap();
            let reports = project.0.join("reports");
            let _scope = crate::semantic::verification::service::test_client(
                service.clone(),
                reports.clone(),
            );
            let options = CompilerOptions::debug();
            let mut revision = CheckingRevision::default();
            let session = || CompilerSession::new(entry.to_str().unwrap(), "", &options, None);
            let mut check = |sink: &mut Located| {
                if resident {
                    revision.check(session(), sink)
                } else {
                    session().check_with_emitter(sink)
                }
            };
            check(&mut Located::default()).unwrap();
            let path = match event {
                "shadow" => shadow,
                _ => fs::read_dir(&reports)
                    .unwrap()
                    .map(|d| d.unwrap().path().join("verification.smt2"))
                    .find(|p| fs::metadata(p).is_ok_and(|m| m.len() > 0))
                    .unwrap(),
            };
            let target = path.clone();
            // Run at the exact point between dependency and entry reads.
            BEFORE_ENTRY.set(Some(Box::new(move || match event {
                "shadow" => fs::write(target, "invalid syntax").unwrap(),
                _ => {
                    fs::remove_file(&target).unwrap();
                    fs::create_dir(target).unwrap();
                }
            })));
            let mut raced = Located::default();
            check(&mut raced).unwrap_err();
            assert!(BEFORE_ENTRY.take().is_none());
            let mut repeat = Located::default();
            check(&mut repeat).unwrap_err();
            let mut cold = Located::default();
            {
                let _fresh = Bypass::enter();
                session().check_with_emitter(&mut cold).unwrap_err();
            }
            let code = if event == "shadow" { "E0102" } else { "E2632" };
            assert!(
                serde_json::to_string(&cold.0).unwrap().contains(code),
                "{event} {:?}",
                cold.0
            );
            assert_eq!(raced.0, cold.0, "{resident} {event}");
            assert_eq!(repeat.0, cold.0, "{resident} {event}");
            match event {
                "shadow" => fs::remove_file(&path).unwrap(),
                _ => fs::remove_dir(&path).unwrap(),
            }
            check(&mut Located::default()).unwrap();
            check(&mut Located::default()).unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn retained_verification_rechecks_live_inputs_before_output() {
    use crate::semantic::verification::service::BEFORE_EXEC;
    for resident in [true, false] {
        for (dependency, redirect, effects) in [
            (true, false, false),
            (false, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let project = super::super::tests::Project::new();
            let entry = project.0.join("main.wi");
            let target = if dependency {
                project.0.join("prov.wi")
            } else {
                entry.clone()
            };
            let valid = "@pure @verified pub fn id(x:i64)->i64 ensures result==x{return x;}";
            let source = if dependency {
                std::fs::write(&entry, "import prov; fn main(){println(prov::id(1));}").unwrap();
                valid.to_owned()
            } else {
                format!("{valid} fn main(){{}}")
            };
            let live = project.0.join("live.wi");
            if redirect {
                std::fs::write(&live, &source).unwrap();
                std::os::unix::fs::symlink(&live, &entry).unwrap();
            } else {
                std::fs::write(&target, &source).unwrap();
            }
            let options = CompilerOptions::debug();
            let mut revision = CheckingRevision::default();
            let mut check = |sink: &mut Diagnostics| {
                let session = CompilerSession::new(entry.to_str().unwrap(), "", &options, None);
                if resident {
                    revision.check(session, sink)
                } else {
                    session.check_with_emitter(sink)
                }
            };
            check(&mut Diagnostics::default()).unwrap();
            let invalid = source.replace("return x", "return 0");
            BEFORE_EXEC.set(Some(Box::new(move || {
                if redirect {
                    let bad = live.with_file_name("other.wi");
                    std::fs::write(&bad, invalid).unwrap();
                    let link = live.with_file_name("new-link");
                    std::os::unix::fs::symlink(bad, &link).unwrap();
                    std::fs::rename(link, target).unwrap();
                } else {
                    std::fs::write(target, invalid).unwrap()
                }
            })));
            let mut raced = Diagnostics::default();
            if effects {
                let access = entry.to_str().unwrap();
                let session = CompilerSession::new(access, "", &options, None);
                let (_, _, mut map, inputs) = session.frontend_inputs(&mut raced, true).unwrap();
                let request = Request::new(&inputs, &map).unwrap();
                if resident {
                    assert!(
                        revision
                            .effects(None, &request, &map, "id", &mut raced)
                            .unwrap()
                            .is_none()
                    );
                } else {
                    // Disk effects present the canonical path while
                    // retaining the original access path independently.
                    map.display = None;
                    assert!(
                        request
                            .effects(&inputs, &map, "id", access, &mut raced)
                            .unwrap()
                            .is_none()
                    );
                }
                assert!(raced.0.is_empty());
                // Disk proof records are never admitted. The effects
                // miss therefore reaches the solver in the local driver.
                session.check_with_emitter(&mut raced).unwrap_err();
            } else {
                assert!(check(&mut raced).is_err());
            }
            assert!(BEFORE_EXEC.take().is_none());
            let mut cold = Diagnostics::default();
            let _bypass = crate::compiler_db::persistent::Bypass::enter();
            CompilerSession::new(entry.to_str().unwrap(), "", &options, None)
                .check_with_emitter(&mut cold)
                .unwrap_err();
            assert!(serde_json::to_string(&cold.0).unwrap().contains("E2630"));
            assert_eq!(raced.0, cold.0);
        }
    }
}

#[test]
fn retained_source_generic_import_phase_survives_rejection() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(
        project.0.join("prov.wi"),
        "pub fn foo()->i64{return 1;} pub fn bad()->bool{return true;}",
    )
    .unwrap();
    for frame in [
        "import prov; fn f<T>(v:T)->i64{return BODY;} fn main(){f(1);}",
        "import prov; fn f<T>(v:T)->i64{return BODY;} fn main(){f(1);f(true);}",
        "import prov; class Box<T>{pub fn f(self)->i64{return BODY;}} fn main(){new Box<i64>().f();}",
        "import prov; fn f<T>(v:T)->i64{return BODY;} fn main(){}",
    ] {
        let mut revision = CheckingRevision::default();
        for (value, valid) in [
            ("prov::foo()", true),
            ("1", true),
            ("true", false),
            ("missing()", false),
            ("prov::bad()", false),
            ("prov::foo()", true),
            ("true", false),
            ("1", true),
        ] {
            compare_edit(&mut revision, &path, &frame.replace("BODY", value), valid);
        }
    }
}

#[test]
fn retained_source_lambda_history_reuses_slots() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for frame in [
        "fn main(){BODY}",
        "fn f<T>(v:T){BODY} fn main(){f(1);f(true);}",
    ] {
        let mut revision = CheckingRevision::default();
        let options = CompilerOptions::debug();
        let mut counts = None;
        for i in 0..40 {
            let body = if i % 4 == 3 {
                String::new()
            } else {
                format!("let f=|x:i64| x+{i};println(f(1));")
            };
            std::fs::write(&path, frame.replace("BODY", &body)).unwrap();
            revision
                .check(
                    CompilerSession::new(path.to_str().unwrap(), "", &options, None),
                    &mut Diagnostics::default(),
                )
                .unwrap();
            let current = revision.symbols.retained_counts();
            if matches!(i, 0 | 8 | 16 | 32 | 39) {
                let bodies = &revision.accepted.as_ref().unwrap().frontend.changed_bodies;
                let bytes: usize = bodies.values().map(Bytes::retained).sum();
                assert!(bodies.len() <= 2);
                eprintln!(
                    "lexical history {frame} {i} {current:?} {} {bytes}",
                    bodies.len()
                );
            }
            if i >= 8 {
                assert_eq!(*counts.get_or_insert(current), current);
            }
        }
    }
}

#[test]
fn retained_source_simultaneous_edits_commit_together() {
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{}}\n"))
            .collect::<String>();
        let frame = format!(
            "fn a()->i64{{return BODY;}} {padding}fn b()->i64{{return BODY;}} fn main(){{println(a());println(b());}}"
        );
        check_sequence(
            &frame,
            &[
                ("1", true),
                ("2", true),
                ("12345", true),
                ("true", false),
                ("missing()", false),
                ("3+1", true),
                ("2", true),
            ],
        );
    }
    check_sequence(
        "fn a()->i64{return BODY;} fn b()->i64{return BODY;} @effects(no_panic) fn safe(){a();b();} fn main(){safe();}",
        &[("1", true), ("2+1", false), ("3", true)],
    );
    check_sequence(
        "fn a(){let n=1;println(BODY);} fn main(){let n=1;a();let ch=Channel<i64>::with_capacity(BODY);ch.recv();}",
        &[("n", true), ("1", false), ("22", false), ("n", true)],
    );
    check_sequence(
        "fn f<T>(v:T)->i64{return BODY;} fn main(){f(BODY);}",
        &[("1", true), ("2", true), ("123", true), ("3", true)],
    );
}

#[test]
fn retained_source_cross_unit_edits_share_dependencies() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    for (value, local, ok) in [
        ("1", "1", true),
        ("123", "2", true),
        ("3+1", "3", true),
        ("2", "false", false),
        ("2", "2", true),
    ] {
        std::fs::write(
            project.0.join("prov.wi"),
            format!("pub fn a()->i64{{return {value};}}"),
        )
        .unwrap();
        compare_edit(
            &mut revision,
            &path,
            &format!("import prov; fn b()->i64{{prov::a();return {local};}} fn main(){{b();}}"),
            ok,
        );
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &accepted {
            assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
            assert!(state.work.bodies <= 4);
        }
        accepted = Some(state.frontend.db.effects.clone());
    }
}

#[test]
fn retained_acquisition_batches_preserve_source_producers() {
    let locks = "let a=Mutex::new(1);let b=Mutex::new(2);";
    let nested = format!("{locks}lock a as x{{lock BODY as y{{}}}}");
    let grouped = format!("{locks}lock a as x,BODY as y{{}}");
    let assignment = "let a=true;let b=1;let x:i64=BODY;";
    for (provider, entry) in [
        (assignment, nested.as_str()),
        (&nested, assignment),
        (&grouped, &grouped),
        (&nested, &nested),
        (&grouped, &nested),
    ] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let mut first = None;
        for target in ["b", "a", "a", "a", "a", "b", "a", "b"] {
            std::fs::write(
                project.0.join("prov.wi"),
                format!("pub fn foo(){{{provider}}}").replace("BODY", target),
            )
            .unwrap();
            let source =
                format!("import prov; fn main(){{prov::foo();{entry}}}").replace("BODY", target);
            let errors = compare_edit(&mut revision, &path, &source, target == "b");
            if target == "a" {
                assert_eq!(errors.0.len(), 2);
                if let Some(prior) = &first {
                    assert_eq!(prior, &errors.0);
                } else {
                    first = Some(errors.0);
                }
            }
        }
    }
}

#[test]
fn retained_acquisition_first_parameter_and_receiver_preserve_aliases() {
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{}}\n"))
            .collect::<String>();
        check_sequence(
            &format!("{padding}fn f(a:Mutex<i64>){{BODY}} fn main(){{}}"),
            &[
                ("a;", true),
                ("lock a as x{x;}", true),
                ("lock a as x{lock a as y{x;y;}}", false),
                ("lock a as x{lock a as y{x;y;}}", false),
                ("let b=a;lock a as x,b as y{}", false),
                ("let b=a;lock b as x{x;}", true),
                ("let b=a;lock a as x{lock b as y{x;y;}}", false),
                ("a;", true),
                ("lock a as x{x;}", true),
            ],
        );
    }
    check_sequence(
        "class C{pub m:Mutex<i64>;pub fn take(self){BODY}} fn main(){}",
        &[
            ("", true),
            ("lock self.m as x{x;}", true),
            ("lock self.m as x{lock self.m as y{}}", false),
            ("let b=self.m;lock b as x{lock self.m as y{}}", false),
            ("", true),
        ],
    );
}

#[test]
fn retained_acquisition_first_cycle_is_atomic() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let ab = "lock a as x{lock b as y{x;y;}}";
    let ba = "lock b as x{lock a as y{x;y;}}";
    let mut identity = None;
    for (p, q, ok) in [
        ("", "", true),
        (ab, ba, false),
        (ab, "", true),
        (ab, ba, false),
        (ab, ba, false),
        ("", ba, true),
        (ab, ba, false),
        ("", "", true),
    ] {
        let source = format!(
            "fn p(a:Mutex<i64>,b:Mutex<bool>){{{p}}} fn q(a:Mutex<i64>,b:Mutex<bool>){{{q}}} fn main(){{}}"
        );
        compare_edit(&mut revision, &path, &source, ok);
        let base = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        if let Some(first) = &identity {
            assert!(Rc::ptr_eq(first, base));
        }
        identity = Some(Rc::clone(base));
    }
}

#[test]
fn retained_joint_lock_wait_uses_new_callee() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let empty = "fn f(a:Mutex<i64>){a;} fn g(a:Mutex<i64>){a;} fn main(){}";
    let held =
        "fn f(a:Mutex<i64>){lock a as x{g(a);}} fn g(a:Mutex<i64>){lock a as x{x;}} fn main(){}";
    for via in ["", "fn h(a:Mutex<i64>){g(a);} "] {
        let empty = empty.replace("fn g", &format!("{via}fn g"));
        let held = held
            .replace("g(a);", if via.is_empty() { "g(a);" } else { "h(a);" })
            .replace("fn g", &format!("{via}fn g"));
        compare_edit(&mut revision, &path, &empty, true);
        for _ in 0..2 {
            let errors = compare_edit(&mut revision, &path, &held, false);
            assert_eq!(errors.0.len(), 2);
        }
        compare_edit(&mut revision, &path, &empty, true);
    }
}

#[test]
fn retained_imported_demands_move_between_callers() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(
        project.0.join("prov.wi"),
        "pub fn id<T>(x:T)->i64{return 1;}",
    )
    .unwrap();
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    let left = "prov::id(1)";
    let right = "prov::id(true)";
    for (a, b) in [
        (left, right),
        (right, left),
        ("prov::id(2)", right),
        (left, right),
    ] {
        let source = format!(
            "import prov; fn a()->i64{{return {a};}} fn b()->i64{{return {b};}} fn main(){{a();b();}}"
        );
        compare_edit(&mut revision, &path, &source, true);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &accepted {
            assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
            assert!(state.work.bodies <= 4);
        }
        accepted = Some(Rc::clone(&state.frontend.db.effects));
    }
}

#[test]
fn retained_generic_producers_are_deterministic() {
    for frame in [
        "fn z<T>(x:T)->i64{return BODY;} fn a<T>(x:T)->i64{return BODY;} fn main(){a(1);z(1);}",
        "class Z<T>{pub fn f(self)->i64{return BODY;}} class A<T>{pub fn g(self)->i64{return BODY;}} fn main(){new A<i64>().g();new Z<i64>().f();}",
    ] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        compare_edit(&mut revision, &path, &frame.replace("BODY", "1"), true);
        let bad = frame.replace("BODY", "true");
        let expected = compare_edit(&mut revision, &path, &bad, false);
        assert_eq!(expected.0.len(), 2);
        for _ in 0..8 {
            assert_eq!(
                compare_edit(&mut revision, &path, &bad, false).0,
                expected.0
            );
        }
        compare_edit(&mut revision, &path, &frame.replace("BODY", "2"), true);
    }
}

#[test]
fn retained_acquisition_existing_receiver_batches() {
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{}}\n"))
            .collect::<String>();
        for extra in ["", "new Box<bool>().f();new Box<bool>().g();"] {
            let code = format!(
                "{padding}class Box<T>{{pub fn f(self)->i64{{return BODY;}} pub fn g(self)->i64{{return BODY;}}}} fn main(){{{extra}new Box<i64>().f();new Box<i64>().g();}}"
            );
            check_sequence(
                &code,
                &[
                    ("1", true),
                    ("2", true),
                    ("33", true),
                    ("1+2", true),
                    ("1", true),
                ],
            );
        }
    }
}

#[test]
fn retained_acquisition_known_locks_and_opaque_aliases() {
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{let a=Mutex::new(1);lock a as x{{x;}}}}\n"))
            .collect::<String>();
        check_sequence(
            &format!(
                "{padding}fn other(m:Mutex<i64>){{lock m as t{{t;}}}} fn main(){{let a=Mutex::new(1);let b=Mutex::new(2);let c=Mutex::new(3);lock a as x{{lock BODY as y{{x;y;}}}}}}"
            ),
            &[
                ("b", true),
                ("c", true),
                ("a", false),
                ("a", false),
                ("b", true),
            ],
        );
    }
    check_sequence(
        "fn other(m:Mutex<i64>){let b=Mutex::new(1);lock m as x{BODY}} fn main(){}",
        &[
            ("", true),
            ("lock b as q{}", false),
            ("", true),
            ("lock b as q{}", false),
            ("x;", true),
        ],
    );
}

#[test]
fn retained_acquisition_type_aliases_across_units() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(project.0.join("prov.wi"),"pub class Item{pub n:i64;} pub fn forward(a:Mutex<Item>,b:Mutex<i64>){lock a as x{lock b as y{println(y);}}}").unwrap();
    let mut revision = CheckingRevision::default();
    let frame =
        "import prov; fn backward(a:Mutex<prov::Item>,b:Mutex<i64>){lock b as y{BODY}} fn main(){}";
    for body in [
        "",
        "lock a as x{println(y);}",
        "lock a as x{println(y);}",
        "y;",
        "lock a as x{y;}",
        "",
    ] {
        compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", body),
            !body.contains("lock"),
        );
    }
}

#[test]
fn retained_acquisition_type_membership_withdrawal() {
    check_sequence(
        "fn old(){let a=Mutex::new(1);let b=Mutex::new(2);BODY} fn main(){}",
        &[
            ("lock a as t{} lock b as t{}", true),
            ("", true),
            ("lock b as t{}", true),
            ("", true),
        ],
    );
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "fn old(){let a=Mutex::new(1);let b=Mutex::new(2);OLD} fn other(m:Mutex<i64>){lock m as x{BODY}} fn main(){}";
    for old in [
        "lock a as t{} lock b as t{}",
        "",
        "lock a as t{}",
        "lock a as t{} lock b as t{}",
    ] {
        for body in ["", "lock m as t{}"] {
            compare_edit(
                &mut revision,
                &path,
                &frame.replace("OLD", old).replace("BODY", body),
                body.is_empty(),
            );
        }
    }
}

#[test]
fn retained_safety_current_local_allocations() {
    let head = "fn main(){let a=Mutex::new(1);let b=Mutex::new(2);let c=Mutex::new(3);";
    for (body, valid) in [
        ("lock a as x{lock BODY as y{x;y;}}", "b"),
        (
            "lock a as x{lock b as y{x;y;}}lock b as x{lock BODY as y{x;y;}}",
            "c",
        ),
        ("let other=BODY;lock a as x{lock other as y{x;y;}}", "b"),
        ("lock a as x,BODY as y{x;y;}", "b"),
    ] {
        check_sequence(
            &format!("{head}{body}}}"),
            &[
                (valid, true),
                ("a", false),
                ("a", false),
                ("c", true),
                ("a", false),
                (valid, true),
            ],
        );
    }
    check_sequence(
        &format!("{head}BODY}}"),
        &[
            ("", true),
            ("lock a as x{lock a as y{}}", false),
            ("lock a as x{lock b as y{}}", true),
            ("", true),
            ("lock b as x{lock b as y{}}", false),
            ("", true),
        ],
    );
}

#[test]
fn retained_safety_loan_coalescing_and_recovery() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "import std::collections::Array; fn take(xs:Array<i64>)->i64{return xs.len();} fn main(){let a=[1];let b=[2];let t=spawn take(a);println(BODY.len());t.join();}";
    for name in ["b", "a", "a", "b"] {
        let messages = compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", name),
            name == "b",
        );
        if name == "a" {
            assert_eq!(messages.0.len(), 1);
            assert!(messages.0[0].to_string().contains("E2408"));
        }
    }
}

#[test]
fn retained_safety_loan_preserves_permanent_wait() {
    let frame = "fn waiter(inbox:Channel<Task<void>>){let task=inbox.recv();task.join();} fn main(){let ch=Channel<Task<void>>::new();let t=spawn waiter(ch);BODY}";
    check_sequence(
        frame,
        &[
            ("", true),
            ("ch.send(t);t.join();", false),
            ("", true),
            ("ch.send(t);", false),
            ("", true),
        ],
    );
}

#[test]
fn retained_safety_wait_matches_reader_phase() {
    let frame = "fn helper(){BODY} @effects(no_panic) fn safe(){helper();} fn main(){helper();}";
    let wait = "let c=Channel<i64>::new();c.recv();";
    let both = "let c=Channel<i64>::new();c.recv();let n=1+2;";
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (body, code) in [
        ("", ""),
        (both, "E2610"),
        (wait, "E2607"),
        ("", ""),
        (both, "E2610"),
        ("", ""),
    ] {
        let messages = compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", body),
            code.is_empty(),
        );
        if !code.is_empty() {
            assert_eq!(messages.0.len(), 1);
            assert!(messages.0[0].to_string().contains(code));
        }
    }
}

#[test]
fn retained_safety_combined_proof_rejection_recovers() {
    check_sequence(
        "class Box{pub value:i64;pub fn set(&mut self,n:i64){BODY} pub fn other(&mut self,n:i64){BODY}} class G{pub static data:Box = new Box(0);} fn work(){println(G::data.value);} fn main(){spawn work();}",
        &[
            ("", true),
            ("self.value=n;", false),
            ("n;", true),
            ("self.value=1;", false),
            ("", true),
        ],
    );
    // The contract witness adds a second pass over the affected slice.
    // Include that work in the count, and vary unrelated declarations.
    let mut counts = Vec::new();
    for pads in [8, 64, 256] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let padding = (0..pads)
            .map(|i| format!("fn pad{i}(){{}}\n"))
            .collect::<String>();
        let frame = padding
            + "fn apply(g:fn(i64)->i64)->i64{return g(1);} fn a(){let g=|x:i64| x BODY;apply(g);} fn b(){let x=2;println(x BODY);} @effects(no_panic) fn safe(){a();} fn main(){safe();b();}";
        for expr in ["", "+1", "", "+22", ""] {
            let diagnostics = compare_edit(
                &mut revision,
                &path,
                &frame.replace("BODY", expr),
                expr.is_empty(),
            );
            if !expr.is_empty() {
                assert_eq!(diagnostics.0.len(), 1);
                assert!(diagnostics.0[0].to_string().contains("E2610"));
                let work = &revision.accepted.as_ref().unwrap().frontend.work;
                counts.push((work.bodies, work.compared, work.recomputed));
            }
        }
    }
    assert!(counts[0].0 > 0 && counts[0].0 <= 9, "{counts:?}");
    assert!(
        counts.windows(2).all(|pair| pair[0] == pair[1]),
        "{counts:?}"
    );
}

#[test]
fn retained_safety_simultaneous_fields_and_lexical_arguments() {
    check_sequence(
        "fn apply(g:fn(i64)->i64)->i64{return g(1);} fn b(){println(BODY);println(BODY);println(BODY);} fn a(){let g=|x:i64| x+BODY;apply(g);} fn main(){a();b();}",
        &[("123456789012345", true), ("2", true), ("33", true)],
    );
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{}}\n"))
            .collect::<String>();
        let apply = "fn apply(g:fn(i64)->i64)->i64{return g(1);}";
        let a = "fn a(){let g=|x:i64| x+BODY;apply(g);}";
        let b = "fn b(){println(BODY);}";
        for frame in [
            format!("{apply}{a}{padding}{b} fn main(){{a();b();}}"),
            format!("{apply}{b}{padding}{a} fn main(){{a();b();}}"),
            format!(
                "{apply}{a}{padding}{} fn main(){{a();b();}}",
                a.replace("fn a", "fn b")
            ),
            format!(
                "{}{a}{padding} fn main(){{a();}}",
                apply.replace("g(1)", "g(BODY)")
            ),
        ] {
            check_sequence(
                &frame,
                &[("1", true), ("2", true), ("33", true), ("1", true)],
            );
        }
        check_sequence(
            &format!(
                "class X{{pub v:i64;pub w:i64;}} fn a(x:&mut X){{x.BODY=1;}} {padding}fn b(x:&mut X){{x.BODY=1;}} fn main(){{}}"
            ),
            &[("v", true), ("w", true), ("v", true)],
        );
    }
}

#[test]
fn retained_source_capacity_rejection_is_local() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "fn main(){let n=1;let ch=Channel<i64>::with_capacity(BODY);ch.recv();}";
    for (capacity, valid) in [("n", true), ("1", false), ("22", false), ("n", true)] {
        compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", capacity),
            valid,
        );
        if !valid {
            let state = &revision.accepted.as_ref().unwrap().frontend;
            assert_eq!(state.work.bodies, 1);
        }
    }
}

#[test]
fn retained_rejected_names_roll_back_and_warnings_follow_their_owner() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    std::fs::write(project.0.join("unused.wi"), "pub fn unused() {}").unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let initial = "import unused; fn leaf() -> i64 { return 1; } fn main() { leaf(); }";
    std::fs::write(path, initial).unwrap();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    let counts = revision.symbols.retained_counts();
    let first = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    for i in 0..128 {
        let source = initial.replace("return 1;", &format!("let x: Missing{i} = 2; return 3;"));
        std::fs::write(path, source).unwrap();
        let mut actual = Diagnostics::default();
        assert!(
            revision
                .check(CompilerSession::new(path, "", &options, None), &mut actual)
                .is_err()
        );
        assert_eq!(revision.symbols.retained_counts(), counts);
        let state = revision.accepted.as_ref().unwrap();
        assert_eq!(state.frontend.work.bodies, 1);
        assert!(Rc::ptr_eq(&state.frontend.frontend.db.effects, &first));
        if matches!(i, 0 | 7 | 31 | 127) {
            let mut expected = Diagnostics::default();
            let _bypass = crate::compiler_db::persistent::Bypass::enter();
            assert!(
                CompilerSession::new(path, "", &options, None)
                    .check_with_emitter(&mut expected)
                    .is_err()
            );
            assert_eq!(actual.0, expected.0);
        }
    }
    std::fs::write(path, initial.replace("return 1;", "return 321;")).unwrap();
    let mut fixed = Diagnostics::default();
    revision
        .check(CompilerSession::new(path, "", &options, None), &mut fixed)
        .unwrap();
    assert_eq!(fixed.0.len(), 1);
    let state = revision.accepted.as_ref().unwrap();
    assert!(Rc::ptr_eq(&state.frontend.frontend.db.effects, &first));
    assert_eq!(state.frontend.work.bodies, 1);
}

#[test]
fn retained_warning_owners_and_rejected_type_edits_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    let clean = "fn first() -> i64 { return 1; } fn second() -> i64 { return 2; } fn main() { println(first()); println(second()); }";
    let warn = "return match 3 { _ => 1, x if x > 0 => 2 };";
    let second = clean.replace("return 2;", warn);
    let both = second.replace("return 1;", &format!("\n{warn}\n"));
    let invalid = both.replacen(warn, "return true;", 1);
    for (text, count, valid) in [
        (clean, 0, true),
        (&second, 2, true),
        (&both, 4, true),
        (&invalid, 2, false),
        (&second, 2, true),
        (clean, 0, true),
    ] {
        std::fs::write(path, text).unwrap();
        let mut actual = Diagnostics::default();
        let mut expected = Diagnostics::default();
        let session = || CompilerSession::new(path, "", &options, None);
        assert_eq!(revision.check(session(), &mut actual).is_ok(), valid);
        let _bypass = crate::compiler_db::persistent::Bypass::enter();
        assert_eq!(session().check_with_emitter(&mut expected).is_ok(), valid);
        assert_eq!(actual.0, expected.0);
        assert_eq!(actual.0.len(), count);
        let state = revision.accepted.as_ref().unwrap();
        let effects = &state.frontend.frontend.db.effects;
        if let Some(before) = &identity {
            assert!(Rc::ptr_eq(before, effects));
            assert_eq!(state.frontend.work.bodies, 1);
        } else {
            identity = Some(Rc::clone(effects));
        }
    }
}

fn compare_edit(
    revision: &mut CheckingRevision,
    path: &Path,
    source: &str,
    valid: bool,
) -> Diagnostics {
    std::fs::write(path, source).unwrap();
    let options = CompilerOptions::debug();
    let session = || CompilerSession::new(path.to_str().unwrap(), "", &options, None);
    let mut actual = Diagnostics::default();
    let mut expected = Diagnostics::default();
    let success = revision.check(session(), &mut actual).is_ok();
    let _bypass = crate::compiler_db::persistent::Bypass::enter();
    assert_eq!(
        session().check_with_emitter(&mut expected).is_ok(),
        valid,
        "{source}: {:?}",
        expected.0
    );
    assert_eq!(actual.0, expected.0, "{source}");
    assert_eq!(success, valid);
    actual
}

fn check_sequence(frame: &str, edits: &[(&str, bool)]) {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    for &(body, ok) in edits {
        let source = frame.replace("BODY", body);
        compare_edit(&mut revision, &path, &source, ok);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &accepted {
            assert!(
                Rc::ptr_eq(first, &state.frontend.db.effects),
                "structural check for {source}"
            );
            assert!(state.work.bodies <= 8, "unexpected work for {source}");
        }
        accepted = Some(Rc::clone(&state.frontend.db.effects));
    }
}

#[test]
fn retained_shared_import_visibility_uses_checker_phase() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(project.0.join("prov.wi"), "pub fn foo(){}").unwrap();
    for prefix in ["", "fn id<T>(x:T){}"] {
        let mut revision = CheckingRevision::default();
        for (body, valid) in [
            ("", true),
            ("println(1);", false),
            ("prov::foo();", true),
            ("println(1);", false),
            ("", true),
        ] {
            let source =
                format!("import prov; {prefix} @effects(no_io) fn f(){{{body}}} fn main(){{f();}}");
            compare_edit(&mut revision, &path, &source, valid);
        }
    }
}

#[test]
fn retained_shared_origin_survives_multiple_moves_and_rejection() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    for (n, m, held) in [
        (1, 1, false),
        (1234, 2, false),
        (1234, 2, true),
        (1234, 2, true),
        (12, 3, false),
        (12, 3, true),
        (12, 3, false),
    ] {
        let action = if held {
            "lock l as x {via(l);}"
        } else {
            "via(l);"
        };
        let source = format!(
            "fn pad(){{println({n});}} fn io(a:Mutex<i64>){{let i={m};lock a as y{{y;}}}} fn via(a:Mutex<i64>){{io(a);}} fn main(){{let l=Mutex::new(1);{action}}}"
        );
        compare_edit(&mut revision, &path, &source, !held);
        let base = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        if let Some(old) = &identity {
            assert!(Rc::ptr_eq(old, base));
        }
        identity = Some(Rc::clone(base));
    }
}

#[test]
fn retained_shared_missing_task_graph_declines_reuse() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "import std::collections::Array; class G{pub static data:Array<i64> = [1];} fn work(){BODY} fn main(){spawn work();}";
    compare_edit(&mut revision, &path, &frame.replace("BODY", ""), true);
    let prior = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    prior.static_initializers.discard_sharing();
    for body in [
        "println(G::data.len());",
        "println(G::data.len());",
        "println(1);",
        "",
    ] {
        compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", body),
            !body.contains("G::"),
        );
    }
    assert!(!Rc::ptr_eq(
        &prior,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
}

#[test]
fn retained_shared_demand_distinguishes_missing_from_empty() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "fn id<T>(x:T)->i64{return 1;} fn main(){id(1);}";
    compare_edit(&mut revision, &path, frame, true);
    let _symbols = revision.symbols.enter();
    let state = &revision.accepted.as_ref().unwrap().frontend;
    let unit = UnitId::ENTRY;
    let source = state.sources[&unit]
        .edits(frame.replace("id(1)", "id(2)"))
        .unwrap()
        .remove(0);
    let mut program = source;
    let mut waits = None;
    state
        .expand_instances(unit, &mut program, &mut waits)
        .unwrap();
    let region = state.evaluate(unit, program.program).unwrap();
    assert!(!region.effects.instance_sites.take().is_empty());
    assert!(region.effects.take_demands([unit]).is_err());
    let empty = state
        .evaluate(unit, super::super::tests::parse("fn main(){}"))
        .unwrap();
    assert!(empty.effects.take_demands([unit]).unwrap().is_empty());
    assert!(empty.effects.take_demands([unit]).is_err());
}

#[test]
fn retained_verification_definition_readers() {
    let frame = "@pure fn id(x:i64)->i64{return BODY;} @pure @verified fn caller(x:i64)->i64 ensures result==x {return id(x);} fn main(){}";
    check_sequence(
        frame,
        &[
            ("x", true),
            ("0", false),
            ("0", false),
            ("x", true),
            ("x+0", true),
            ("0", false),
        ],
    );
}

#[test]
fn retained_verification_contract_only_and_transitive() {
    for frame in [
        "@pure fn id(x:i64)->i64{return BODY;} @pure @verified fn caller(x:i64)->i64 ensures id(result)==x {return x;} fn main(){}",
        "@pure fn id(x:i64)->i64{return BODY;} @pure fn middle(x:i64)->i64{return id(x);} @pure @verified fn caller(x:i64)->i64 ensures result==x {return middle(x);} fn main(){}",
        "@pure @verified fn caller(x:i64)->i64 ensures result==x {return middle(x);} @pure fn middle(x:i64)->i64{return id(x);} @pure fn id(x:i64)->i64{return BODY;} fn main(){}",
    ] {
        check_sequence(
            frame,
            &[
                ("x", true),
                ("0", false),
                ("0", false),
                ("x+0", true),
                ("0", false),
                ("x", true),
            ],
        );
    }
}

#[test]
fn retained_verification_negative_reads_preserve_helper_causes() {
    for helper in [
        "fn id(x:i64)->i64{return x;}",
        "fn id(x:i64)->i64{return id(x);}",
        "fn id(x:i64)->i64{return two(x);} fn two(x:i64)->i64{while false{} return x;}",
        "@pure fn id(x:i64)->i64{return two(x);} fn two(x:i64)->i64{while false{} return x;}",
    ] {
        let frame = format!(
            "{helper} @pure @verified fn caller(x:i64)->i64 ensures result==x {{return BODY;}} fn main(){{}}"
        );
        check_sequence(
            &frame,
            &[
                ("x", true),
                ("id(x)", false),
                ("id(x)", false),
                ("x+0", true),
            ],
        );
    }
}

#[test]
fn retained_verification_replays_changed_readers_through_unchanged_helpers() {
    for helper in [
        "@pure fn mid(x:i64)->i64{return id(x);}",
        "@pure @verified fn mid(x:i64)->i64 ensures result==id(x){return x;}",
    ] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let mut accepted = None;
        for (definition, call, valid) in [
            ("x", "x", true),
            ("0", "mid(x)", false),
            ("0", "mid(x)", false),
            ("x+0", "mid(x)", true),
            ("x", "x", true),
        ] {
            let program = format!(
                "@pure fn id(x:i64)->i64{{return {definition};}} {helper} @pure @verified fn caller(x:i64)->i64 ensures result==x {{return {call};}} fn main(){{}}"
            );
            compare_edit(&mut revision, &path, &program, valid);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(first) = &accepted {
                assert!(Rc::ptr_eq(first, &state.frontend.db.effects), "{program}");
                assert!(state.work.bodies <= 8);
            }
            accepted = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_verification_ordinary_helper_has_no_export() {
    let source = "@pure fn id(x:i64)->i64{return two(BODY);} fn two(x:i64)->i64{while false{} return x;} @pure @verified fn caller(x:i64)->i64 ensures result==x {return x;} fn main(){}";
    check_sequence(source, &[("x", true), ("x+0", true), ("x", true)]);
}

#[test]
fn retained_verification_rebinds_private_and_negative_reads() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    for (source, helper, body, valid) in [
        ("x", "", "x", true),
        ("two(x)", "", "x", true),
        ("two(x)", "", "id(x)", false),
        ("two(x)", "while false{}", "x", true),
        ("two(x)", "while false{}", "id(x)", false),
        ("x", "", "id(x)", true),
        ("two(x)", "while false{}", "x", true),
        ("two(x)", "", "id(x)", false),
        ("two(x)", "", "id(x)", false),
        ("x", "", "id(x)", true),
    ] {
        let program = format!(
            "@pure fn id(x:i64)->i64{{return {source};}} fn two(x:i64)->i64{{{helper} return x;}} @pure @verified fn caller(x:i64)->i64 ensures result==x {{return {body};}} fn main(){{}}"
        );
        compare_edit(&mut revision, &path, &program, valid);
        if valid {
            let mut cold = CheckingRevision::default();
            let options = CompilerOptions::debug();
            cold.check(
                CompilerSession::new(path.to_str().unwrap(), "", &options, None),
                &mut Diagnostics::default(),
            )
            .unwrap();
            let map = SourceMap::new(path.to_str().unwrap(), &program);
            let projected = |state: &mut CheckingRevision| {
                let request = state.accepted.as_ref().unwrap().request.clone();
                let (_, selected) = state
                    .effects(None, &request, &map, "caller", &mut Diagnostics::default())
                    .unwrap()
                    .unwrap();
                serde_json::to_value(selected.functions).unwrap()
            };
            assert_eq!(projected(&mut revision), projected(&mut cold), "{program}");
        }
        let effects = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        if let Some(first) = &accepted {
            assert!(Rc::ptr_eq(first, effects), "recomputed {program}");
        }
        accepted = Some(Rc::clone(effects));
    }
}

#[test]
fn retained_verification_rebuilds_enclosing_constructors() {
    for owner in ["Outer", "Wrapper", "FrozenArray<Outer>", "Choice"] {
        let source = format!(
            "class Inner{{pub n:i64;pub fn set(self){{BODY}}}} class Outer{{pub inner:Inner;}} class Wrapper{{pub outer:Outer;}} enum Choice{{One(Outer),None}} @pure @verified fn caller(x:{owner})->i64 ensures result==1 {{return 1;}} fn main(){{}}"
        );
        check_sequence(
            &source,
            &[
                ("", true),
                ("self.n=1;", false),
                ("self.n=1;", false),
                ("", true),
                ("self.n=2;", false),
                ("", true),
            ],
        );
    }
}

#[test]
fn retained_verification_heap_construction_roots() {
    check_sequence(
        "class Counter{pub n:i64;} class Box{pub c:Counter;} @verified(heap) fn caller()->i64 ensures result==1 {BODY} fn main(){}",
        &[
            ("return 1;", true),
            ("let c=new Counter(1);return c.n;", true),
            ("let c=new Counter(1);return c.n;", true),
            ("let c=new Counter(2);return c.n;", false),
            ("let c=new Counter(2);return c.n;", false),
            ("let c=new Counter(1);let b=new Box(c);return 1;", true),
            ("return 1;", true),
        ],
    );
}

#[test]
fn retained_verification_heap_roots_replace_field_readers() {
    let frame = "class Counter{pub n:i64;pub fn set(&mut self){WRITE}} class Box{pub c:Counter;} @verified(heap) fn caller()->i64 ensures result==1 {BODY return 1;} fn main(){}";
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut first = None;
    for (create, write, valid) in [
        (false, false, true),
        (true, false, true),
        (true, true, false),
        (true, true, false),
        (false, true, true),
        (true, true, false),
        (true, false, true),
        (false, false, true),
    ] {
        let source = frame
            .replace("WRITE", if write { "self.n=1;" } else { "" })
            .replace(
                "BODY",
                if create {
                    "let c=new Counter(1);let b=new Box(c);"
                } else {
                    ""
                },
            );
        compare_edit(&mut revision, &path, &source, valid);
        let current = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        if valid {
            assert_eq!(current.fields.proof_models(), if create { 2 } else { 0 });
        }
        assert!(Rc::ptr_eq(
            first.get_or_insert_with(|| Rc::clone(current)),
            current
        ));
    }
}

#[test]
fn retained_verification_depth_failure_is_local_to_its_root() {
    let mut source: String = (0..129)
        .map(|i| format!("class A{i}{{pub x:A{};}}", i + 1))
        .collect();
    source += "class A129{pub x:i64;} @pure fn unused(v:A0)->i64{return 0;} @verified(heap) fn caller()->i64 ensures result==1 {BODY} fn main(){}";
    let good = "let c=new A129(1);return c.x;";
    check_sequence(
        &source,
        &[
            ("return 1;", true),
            (good, true),
            (good, true),
            ("let c=new A129(2);return c.x;", false),
            ("return 1;", true),
        ],
    );
}

#[test]
fn retained_verification_counterexamples_use_the_same_solver_context() {
    let mut source: String = (0..5)
        .map(|i| format!("@pure @verified fn id{i}(x:i64)->i64 ensures result==x {{return x;}}"))
        .collect();
    source += "@pure fn pass(x:i64)->i64{return x;} @pure @verified fn caller(x:i64,y:i64)->i64 ensures result==x {return BODY;} fn main(){}";
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    compare_edit(&mut revision, &path, &source.replace("BODY", "x"), true);
    let base = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    for (expr, ok) in [
        ("y", false),
        ("y", false),
        ("pass(x)", true),
        ("pass(y)", false),
        ("id1(y)", false),
        ("x", true),
    ] {
        compare_edit(&mut revision, &path, &source.replace("BODY", expr), ok);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        assert!(Rc::ptr_eq(&base, &state.frontend.db.effects));
        assert_eq!(state.verification_owners[&UnitId::ENTRY].len(), 6);
        assert!(state.work.regions <= 3, "{}", state.work.regions);
    }
}

#[test]
fn retained_verification_unchanged_failure_stops_before_callers() {
    for n in [8, 64, 256] {
        let mut source =
            String::from("@pure fn rec(n:i64)->i64{if n==0{return BODY;}return rec(n-1);}");
        let mut prev = String::from("rec");
        for i in 0..n {
            source += &format!("@pure fn f{i:04}(n:i64)->i64{{return {prev}(n);}}");
            prev = format!("f{i:04}");
        }
        source += "fn main(){}";
        check_sequence(
            &source,
            &[("1", true), ("2", true), ("2", true), ("1", true)],
        );
    }
}

#[test]
fn retained_verification_failure_replacement_preserves_diagnostic_chain() {
    let frame = "@pure fn rec(n:i64)->i64{BODY} @pure fn a(n:i64)->i64{return rec(n);} @pure fn b(n:i64)->i64{return a(n);} @pure @verified fn caller(n:i64)->i64 ensures result==n{return b(n);} fn main(){}";
    let recursive = "if n==0{return 1;}return rec(n-1);";
    check_sequence(
        frame,
        &[
            ("return n;", true),
            (recursive, false),
            (recursive, false),
            ("while false{}return n;", false),
            ("return n;", true),
        ],
    );
}

#[test]
fn retained_verification_recursive_outputs_precede_receipts() {
    for frame in [
        "@pure fn rec(n:i64)->i64{if n==0{return BODY;}return other(n-1);} @pure fn other(n:i64)->i64{return rec(n);} fn main(){}",
        "@pure fn other(n:i64)->i64{return third(n);} @pure fn third(n:i64)->i64{return rec(n);} @pure fn rec(n:i64)->i64{if n==0{return BODY;}return other(n-1);} fn main(){}",
        "@pure fn rec(n:i64)->i64{return other(n);} @pure fn other(n:i64)->i64{return rec(n);} @pure @verified fn caller()->i64 ensures result==1 {return BODY;} fn main(){}",
    ] {
        let uses = frame.contains("caller");
        let changed = if uses { "rec(1)" } else { "2" };
        check_sequence(
            frame,
            &[
                ("1", true),
                ("1", true),
                (changed, !uses),
                (changed, !uses),
                ("1", true),
            ],
        );
    }
}

#[test]
fn retained_verification_inferred_datatypes_are_owned_by_the_expression() {
    for prefix in ["", "@pure fn helper(x:Option<i64>)->i64{return 1;}"] {
        let frame = format!(
            "{prefix} @pure @verified fn caller()->i64 ensures result==1 {{BODY}} fn main(){{}}"
        );
        check_sequence(
            &frame,
            &[
                ("return 1;", true),
                ("let c=Option::Some(1);return c.unwrap();", true),
                ("let c=Option::Some(2);return c.unwrap();", false),
                ("let c=Option::Some(2);return c.unwrap();", false),
                ("return 1;", true),
            ],
        );
    }
}

#[test]
fn retained_verification_restores_helper_datatypes() {
    check_sequence(
        "class Cell{pub n:i64;} @pure fn read(x:Cell)->i64{return x.n;} @verified(heap) fn f()->i64 ensures result==1 {let c=new Cell(1);return BODY;} fn main(){}",
        &[
            ("read(c)", true),
            ("read(c)+0", true),
            ("read(c)+1", false),
            ("read(c)+1", false),
            ("read(c)", true),
        ],
    );
}

#[test]
fn retained_verification_record_mutability() {
    let source = "class Pair{pub value:i64;pub fn set(self){BODY}} @pure @verified fn read(x:Pair)->i64 ensures result==x.value {return x.value;} fn main(){}";
    check_sequence(
        source,
        &[
            ("", true),
            ("self.value=3;", false),
            ("self.value=3;", false),
            ("", true),
        ],
    );
}

#[test]
fn retained_verification_private_changes_reissue_complete_contract_set() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "@pure @verified fn id(x:i64)->i64 ensures result==x {BODY} @pure @verified fn caller(x:i64)->i64 ensures result==x {return id(x);} fn main(){}";
    compare_edit(
        &mut revision,
        &path,
        &frame.replace("BODY", "return x;"),
        true,
    );
    let before = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    compare_edit(
        &mut revision,
        &path,
        &frame.replace("BODY", "let y=x;return y;"),
        true,
    );
    let state = &revision.accepted.as_ref().unwrap().frontend;
    assert!(Rc::ptr_eq(&before, &state.frontend.db.effects));
    assert_eq!(state.work.regions, 1);
    assert_eq!(state.verification_owners[&UnitId::ENTRY].len(), 2);
}

#[test]
fn retained_verification_batch_and_registration() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    for (x, y, call, valid) in [
        ("x", "0", "a", true),
        ("0", "x", "b", true),
        ("x", "0", "b", false),
        ("x", "0", "a", true),
        ("0", "0", "a", false),
        ("0", "x", "b", true),
    ] {
        let source = format!(
            "@pure @verified fn caller(x:i64)->i64 ensures result==x {{return {call}(x);}} @pure fn a(x:i64)->i64{{return {x};}} @pure fn b(x:i64)->i64{{return {y};}} fn main(){{}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
        let effects = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        if let Some(first) = &accepted {
            assert!(Rc::ptr_eq(first, effects), "recomputed {source}");
        }
        accepted = Some(Rc::clone(effects));
    }
}

#[test]
fn retained_verification_import_and_public_cutoff() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for opaque in [false, true] {
        let mut revision = CheckingRevision::default();
        let mut accepted = None;
        let attribute = if opaque { "@verified" } else { "" };
        let post = if opaque { "ensures result==x" } else { "" };
        for (value, valid) in [
            ("x", true),
            ("0", false),
            ("0", false),
            ("x+0", true),
            ("x", true),
        ] {
            let provider =
                format!("@pure {attribute} pub fn id(x:i64)->i64 {post} {{return {value};}}");
            std::fs::write(project.0.join("math.wi"), provider).unwrap();
            let source = "import math; @pure @verified fn caller(x:i64)->i64 ensures result==x {return math::id(x);} fn main(){}";
            compare_edit(&mut revision, &path, source, valid);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            let effects = &state.frontend.db.effects;
            if let Some(first) = &accepted {
                assert!(Rc::ptr_eq(first, effects), "recomputed {opaque} {value}");
            }
            accepted = Some(Rc::clone(effects));
        }
    }
}

#[test]
fn retained_verification_batch_contract_only_reads() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    for (predicate, result, valid) in [
        ("x", "x", true),
        ("0", "0", true),
        ("x", "0", false),
        ("x", "x", true),
    ] {
        let source = format!(
            "@pure @verified fn caller(x:i64)->i64 ensures result==expected(x) {{return {result};}} @pure fn expected(x:i64)->i64{{return {predicate};}} fn main(){{}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
        let effects = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        if let Some(first) = &accepted {
            assert!(Rc::ptr_eq(first, effects), "recomputed {source}");
        }
        accepted = Some(Rc::clone(effects));
    }
}

#[test]
fn retained_verification_missing_catalog_cannot_discharge_heap_proof() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "class Counter{pub n:i64;} @verified(heap) fn caller()->i64 ensures result==1 {BODY} fn main(){}";
    compare_edit(
        &mut revision,
        &path,
        &frame.replace("BODY", "return 1;"),
        true,
    );
    let base = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    base.proofs.borrow_mut().lose_catalog(UnitId::ENTRY);
    let rejected = frame.replace("BODY", "let c=new Counter(2);return c.n;");
    compare_edit(&mut revision, &path, &rejected, false);
    compare_edit(&mut revision, &path, &rejected, false);
    compare_edit(
        &mut revision,
        &path,
        &frame.replace("BODY", "let c=new Counter(1);return c.n;"),
        true,
    );
    assert!(!Rc::ptr_eq(
        &base,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
}

#[test]
fn retained_verification_missing_reader() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "@pure fn id(x:i64)->i64{return BODY;} @pure @verified fn caller(x:i64)->i64 ensures result==x {return id(x);} fn main(){}";
    compare_edit(&mut revision, &path, &frame.replace("BODY", "x"), true);
    let base = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    {
        let _symbols = revision.symbols.enter();
        base.proofs
            .borrow_mut()
            .lose_reader("id", (UnitId::ENTRY, FunctionId::free("caller")));
    }
    compare_edit(&mut revision, &path, &frame.replace("BODY", "0"), false);
    compare_edit(&mut revision, &path, &frame.replace("BODY", "x+0"), true);
    assert!(!Rc::ptr_eq(
        &base,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
}

#[test]
fn retained_evidence_partial_contract_or_effect_reader() {
    for defect in 0..2 {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let frame = "fn p(){BODY} class Base{@effects(no_io,no_panic) pub fn f(self){p();}} fn reader(){p();} fn main(){new Base().f();reader();}";
        compare_edit(&mut revision, &path, &frame.replace("BODY", ""), true);
        let state = &mut revision.accepted.as_mut().unwrap().frontend;
        let base = Rc::clone(&state.frontend.db.effects);
        {
            let _symbols = revision.symbols.enter();
            let method = FunctionId::method(crate::semantic::ids::TypeId::local("Base"), "f");
            if defect == 0 {
                let mut declarations = base.methods.borrow_mut();
                let contracts = declarations
                    .contracts
                    .get_mut(&(UnitId::ENTRY, method))
                    .unwrap();
                assert_eq!(contracts.len(), 2);
                contracts.remove(0);
            } else {
                assert!(
                    state
                        .callers
                        .get_mut(&(UnitId::ENTRY, FunctionId::free("p")))
                        .unwrap()
                        .remove(&(UnitId::ENTRY, method))
                );
            }
        }
        compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", "println(1);"),
            false,
        );
        compare_edit(
            &mut revision,
            &path,
            &frame.replace("BODY", "println(1);"),
            false,
        );
        compare_edit(&mut revision, &path, &frame.replace("BODY", ""), true);
    }
}

#[test]
fn retained_evidence_missing_records_recompute_without_false_success() {
    for defect in 0..5 {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let frame = "interface I{@effects(no_io) fn f(self);} open class Base{pub fn f(self){BODY}} class C extends Base implements I{} fn main(){new C().f();}";
        compare_edit(&mut revision, &path, &frame.replace("BODY", ""), true);
        let state = &mut revision.accepted.as_mut().unwrap().frontend;
        let base = Rc::clone(&state.frontend.db.effects);
        let symbols = revision.symbols.enter();
        let id = FunctionId::method(crate::semantic::ids::TypeId::local("Base"), "f");
        match defect {
            0 => {
                base.methods
                    .borrow_mut()
                    .contracts
                    .remove(&(UnitId::ENTRY, id));
            }
            1 => {
                base.methods
                    .borrow_mut()
                    .owners
                    .remove(&(UnitId::ENTRY, id));
            }
            2 => {
                base.contract_facts.borrow_mut().remove(&UnitId::ENTRY);
            }
            3 => {
                base.prepare_lock_unit(UnitId::ENTRY);
                base.lock_orders.borrow_mut().remove(&UnitId::ENTRY);
            }
            _ => {
                let wrong = base
                    .evidence_body(UnitId::ENTRY, FunctionId::free("main"))
                    .unwrap();
                base.methods
                    .borrow_mut()
                    .owners
                    .get_mut(&(UnitId::ENTRY, id))
                    .unwrap()
                    .body = wrong;
            }
        }
        drop(symbols);
        for body in ["println(1);", "println(1);", "", "println(2);", ""] {
            compare_edit(
                &mut revision,
                &path,
                &frame.replace("BODY", body),
                body.is_empty(),
            );
        }
        assert!(!Rc::ptr_eq(
            &base,
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects
        ));
    }
}

#[test]
fn retained_default_evidence_requires_indexed_ownership_and_dependencies() {
    for defect in 0..3 {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let frame = "interface I{fn f(self){BODY}} class C implements I{} fn call(x:I){x.f();} @effects(no_io) fn main(){call(new C());}";
        compare_edit(&mut revision, &path, &frame.replace("BODY", ""), true);
        let base = Rc::clone(
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects,
        );
        let symbols = revision.symbols.enter();
        let source = crate::semantic::type_checker::interface_default_effect_id("I", "f");
        match defect {
            0 => {
                base.methods
                    .borrow_mut()
                    .defaults
                    .remove(&(UnitId::ENTRY, source));
            }
            1 => {
                base.methods
                    .borrow_mut()
                    .readers
                    .remove(&(UnitId::ENTRY, source));
            }
            _ => {
                base.methods.borrow_mut().joins.remove(&(
                    UnitId::ENTRY,
                    FunctionId::method(crate::semantic::ids::TypeId::local("I"), "f"),
                ));
            }
        }
        drop(symbols);
        for body in ["println(1);", "println(1);", ""] {
            compare_edit(
                &mut revision,
                &path,
                &frame.replace("BODY", body),
                body.is_empty(),
            );
        }
        assert!(!Rc::ptr_eq(
            &base,
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects
        ));
    }
}

#[test]
fn retained_evidence_missing_callee_records_recompute() {
    for fault in 0..3 {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let frame = "fn helper(){} @effects(no_io) fn main(){helper();let x=BODY;}";
        compare_edit(&mut revision, &path, &frame.replace("BODY", "1"), true);
        let base = Rc::clone(
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects,
        );
        {
            let _symbols = revision.symbols.enter();
            let id = FunctionId::free("helper");
            match fault {
                0 => {
                    base.purity_facts
                        .borrow_mut()
                        .get_mut(&UnitId::ENTRY)
                        .unwrap()
                        .remove(&id);
                }
                1 => {
                    base.loan_retention_facts
                        .borrow_mut()
                        .get_mut(&UnitId::ENTRY)
                        .unwrap()
                        .remove(&id);
                }
                _ => {
                    std::sync::Arc::make_mut(
                        base.contract_facts
                            .borrow_mut()
                            .get_mut(&UnitId::ENTRY)
                            .unwrap(),
                    )
                    .retire(id);
                }
            }
        }
        for value in ["2", "3", "1"] {
            compare_edit(&mut revision, &path, &frame.replace("BODY", value), true);
        }
        assert!(!Rc::ptr_eq(
            &base,
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects
        ));
        let rejected = frame
            .replace("helper(){}", "helper(){println(1);}")
            .replace("BODY", "2");
        compare_edit(&mut revision, &path, &rejected, false);
        compare_edit(&mut revision, &path, &rejected, false);
        compare_edit(&mut revision, &path, &frame.replace("BODY", "1"), true);
    }
}

#[test]
fn retained_candidate_stale_publication_keeps_accepted_revision() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let before = "fn p(){} class C{@effects(no_io) pub fn f(self){p();}} fn main(){new C().f();}";
    compare_edit(&mut revision, &path, before, true);
    let accepted = revision.accepted.as_mut().unwrap();
    let observations = &accepted.observations;
    let state = &mut accepted.frontend;
    let source = state.sources[&UnitId::ENTRY].source.clone();
    let revision_id = state.revision;
    let bodies = state.changed_bodies.len();
    let symbols = revision.symbols.enter();
    let candidate = revision.symbols.candidate();
    let valid = before.replace("p(){}", "p(){let x=1;}");
    std::fs::write(&path, &valid).unwrap();
    // Observations are keyed by the source map's entry path, which the
    // loader resolves (macOS /var symlink, Windows short names).
    let entry = accepted
        .paths
        .iter()
        .find(|(_, unit)| **unit == UnitId::ENTRY)
        .map(|(entry, _)| entry.clone())
        .unwrap();
    let expected = [(entry.clone(), crate::ai::hash(&valid))]
        .into_iter()
        .collect();
    observations
        .validate_candidate(
            &entry,
            &expected,
            crate::compiler_db::captured::FileInput::read_optional,
            || Ok(()),
        )
        .unwrap();
    let reached = std::cell::Cell::new(false);
    assert!(
        !state
            .apply_source(UnitId::ENTRY, valid, None, &|_| {
                reached.set(true);
                std::fs::write(&path, before).unwrap();
                observations.validate_candidate(
                    &entry,
                    &expected,
                    crate::compiler_db::captured::FileInput::read_optional,
                    || Ok(()),
                )
            })
            .unwrap()
    );
    assert!(reached.get(), "publication validation was not reached");
    assert_eq!(state.revision, revision_id);
    assert_eq!(state.sources[&UnitId::ENTRY].source, source);
    assert_eq!(state.changed_bodies.len(), bodies);
    assert!(state.rejected.is_none());
    assert!(state.diagnostics.is_empty());
    drop(candidate);
    drop(symbols);
    let error = before.replace("p(){}", "p(){println(1);}");
    compare_edit(&mut revision, &path, &error, false);
    compare_edit(&mut revision, &path, before, true);
}

#[test]
fn retained_candidate_abstract_batch_rolls_back_import_contributions() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(project.0.join("prov.wi"), "pub fn one()->i64{return 1;}").unwrap();
    let before =
        "import prov; fn f<T>(x:T)->i64{return 1;} fn g<T>(x:T)->i64{return 1;} fn main(){}";
    let mut revision = CheckingRevision::default();
    compare_edit(&mut revision, &path, before, true);
    let symbols = revision.symbols.enter();
    let candidate = revision.symbols.candidate();
    let state = &mut revision.accepted.as_mut().unwrap().frontend;
    let prior = format!("{:?}", state.frontend.db.effects.import_uses.borrow());
    let reached = std::cell::Cell::new(false);
    assert!(
        !state
            .apply_source(
                UnitId::ENTRY,
                before.replace("return 1;", "return prov::one();"),
                None,
                &|_| {
                    reached.set(true);
                    anyhow::bail!("owner generation changed at publication")
                }
            )
            .unwrap()
    );
    assert!(reached.get());
    assert_eq!(
        format!("{:?}", state.frontend.db.effects.import_uses.borrow()),
        prior
    );
    assert_eq!(state.sources[&UnitId::ENTRY].source, before);
    assert!(state.diagnostics.is_empty());
    drop(candidate);
    drop(symbols);
    compare_edit(
        &mut revision,
        &path,
        &before.replace("return 1;", "return prov::one();"),
        true,
    );
    compare_edit(&mut revision, &path, before, true);
}

#[test]
fn retained_method_obligations_follow_implementations_and_callees() {
    let io = [
        ("", true),
        ("println(2);", false),
        ("println(2);", false),
        ("let x=1;", true),
        ("println(3);", false),
        ("", true),
    ];
    for frame in [
        "interface I{@effects(no_io) fn f(self);} open class Base{pub fn f(self){BODY}} class C extends Base implements I{} fn main(){new C().f();}",
        "fn p(){BODY} class C{@effects(no_io) pub fn safe(self){p();}} fn main(){new C().safe();}",
        "fn p(){BODY} interface I{@effects(no_io) fn f(self);} open class Base{pub fn f(self){p();}} class C extends Base implements I{} fn main(){new C().f();}",
        "interface I{@effects(no_io) fn f(self){BODY}} class C implements I{} fn main(){new C().f();}",
        "fn p(){BODY} interface I{@effects(no_io) fn f(self){p();}} class C implements I{} fn main(){new C().f();}",
        "interface I{fn f(self){BODY}} class C implements I{} @effects(no_io) fn main(){new C().f();}",
        "interface I{fn f(self){BODY}} class C implements I{} fn call(x:I){x.f();} @effects(no_io) fn main(){call(new C());}",
        "interface I{@effects(pure) fn f(self){BODY}} class C implements I{} fn main(){new C().f();}",
    ] {
        check_sequence(frame, &io);
    }
}

#[test]
fn retained_foreign_obligation_missing_reader_recomputes() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("prov.wi");
    let frame = "pub open class Base{pub fn f(self){BODY}}";
    let source = "import prov; interface I{@effects(no_io) fn f(self);} class C extends prov::Base implements I{} fn main(){}";
    let mut revision = CheckingRevision::default();
    std::fs::write(&provider, frame.replace("BODY", "")).unwrap();
    compare_edit(&mut revision, &path, source, true);
    revision
        .accepted
        .as_mut()
        .unwrap()
        .frontend
        .obligations
        .discard_readers();
    for body in ["println(1);", "println(1);", ""] {
        std::fs::write(&provider, frame.replace("BODY", body)).unwrap();
        compare_edit(&mut revision, &path, source, body.is_empty());
    }
}

#[test]
fn retained_method_foreign_obligations_use_declaring_producers() {
    for count in [16, 128] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let provider = project.0.join("prov.wi");
        let padding: String = (0..count).map(|i| format!("fn pad{i}(){{}}")).collect();
        for (import, base) in [
            ("import prov;", "prov::Base"),
            ("import prov as parent;", "parent::Base"),
            ("import prov::Base;", "Base"),
            ("import prov::Base as Parent;", "Parent"),
        ] {
            for calls in ["", "new C().f();"] {
                let mut revision = CheckingRevision::default();
                let mut accepted = None;
                for (prefix, body) in [
                    ("1", ""),
                    ("12345", "println(1);"),
                    ("12345", "println(1);"),
                    ("12", ""),
                    ("1", ""),
                ] {
                    std::fs::write(
                        &provider,
                        format!("{padding}pub open class Base{{pub fn f(self){{{body}}}}}"),
                    )
                    .unwrap();
                    let source = format!(
                        "{import} fn pad()->i64{{return {prefix};}} interface I{{@effects(no_io) fn f(self);}} class C extends {base} implements I{{}} fn main(){{{calls}}}"
                    );
                    compare_edit(&mut revision, &path, &source, body.is_empty());
                    let state = &revision.accepted.as_ref().unwrap().frontend;
                    if let Some(base) = &accepted {
                        assert!(Rc::ptr_eq(base, &state.frontend.db.effects));
                        assert!(state.work.bodies <= 8);
                    }
                    accepted = Some(Rc::clone(&state.frontend.db.effects));
                }
            }
        }
    }
}

#[test]
fn retained_imported_default_missing_dependency_recomputes() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("prov.wi");
    let main = "import prov; class C implements prov::I{} @effects(no_io) fn main(){new C().f();}";
    let mut revision = CheckingRevision::default();
    std::fs::write(&provider, "pub interface I{fn f(self){}}").unwrap();
    compare_edit(&mut revision, &path, main, true);
    let base = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    {
        let _symbols = revision.symbols.enter();
        let id = FunctionId::method(crate::semantic::ids::TypeId::local("C"), "f");
        let source = base.methods.borrow().owners[&(UnitId::ENTRY, id)];
        let seeds = base
            .purity_defaults
            .borrow_mut()
            .remove(&source.unit)
            .unwrap();
        let state = &revision.accepted.as_ref().unwrap().frontend;
        let version = state.revision;
        let error = state
            .forwarder_source(UnitId::ENTRY, id, &base)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing default purity evidence")
        );
        assert_eq!(state.revision, version);
        base.purity_defaults.borrow_mut().insert(source.unit, seeds);
        base.methods
            .borrow_mut()
            .injected
            .remove(&(UnitId::ENTRY, id));
    }
    for body in ["println(1);", "println(1);", "", "println(2);", ""] {
        std::fs::write(
            &provider,
            format!("pub interface I{{fn f(self){{{body}}}}}"),
        )
        .unwrap();
        compare_edit(&mut revision, &path, main, body.is_empty());
    }
    assert!(!Rc::ptr_eq(
        &base,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
}

#[test]
fn retained_imported_default_forwarders_keep_current_evidence() {
    for count in [16, 128] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let provider = project.0.join("prov.wi");
        let padding: String = (0..count).map(|i| format!("fn pad{i}(){{}}")).collect();
        let mut revision = CheckingRevision::default();
        let mut accepted = None;
        for body in ["", "println(1);", "println(1);", "", "println(2);", ""] {
            std::fs::write(
                &provider,
                format!("{padding}pub interface I{{fn f(self){{{body}}}}}"),
            )
            .unwrap();
            compare_edit(
                &mut revision,
                &path,
                "import prov; class C implements prov::I{} @effects(no_io) fn main(){new C().f();}",
                body.is_empty(),
            );
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(base) = &accepted {
                assert!(
                    Rc::ptr_eq(base, &state.frontend.db.effects),
                    "forwarder fell back"
                );
                assert!(state.work.bodies <= 8);
            }
            accepted = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_imported_default_summaries_cover_callable_and_safety_readers() {
    let cases = [
        (
            "pub interface I{fn f(self)->i64{BODY return 1;}}",
            "import prov; class C implements prov::I{} @effects(no_io) fn main(){new C().f();}",
            "println(1);",
            false,
        ),
        (
            "pub fn p(){BODY} pub interface I{fn f(self){p();}}",
            "import prov; class C implements prov::I{} @effects(no_io) fn main(){new C().f();}",
            "println(1);",
            false,
        ),
        (
            "pub interface I{fn f(self,g:fn(i64)->i64)->i64{BODY return g(1);}}",
            "import prov; class C implements prov::I{} fn pure(x:i64)->i64{return x;} fn main(){new C().f(pure);}",
            "println(1);",
            true,
        ),
        (
            "pub interface I{fn f(self){BODY}}",
            "import prov; interface Q{@effects(no_io) fn f(self);} class C implements prov::I,Q{} fn main(){}",
            "println(1);",
            false,
        ),
        (
            "class G{pub static mut x:i64=0;} pub interface I{fn f(self){BODY}}",
            "import prov; interface Q{@pure fn f(self);} class C implements prov::I,Q{} fn main(){}",
            "G::x=1;",
            false,
        ),
        (
            "import std::collections::Array; class G{pub static a:Array<i64>=[1];} pub interface I{fn f(self){BODY}}",
            "import prov; class C implements prov::I{} fn work(){new C().f();} fn main(){spawn work();}",
            "println(G::a.len());",
            false,
        ),
        (
            "pub class G{pub static a:Mutex<i64>=Mutex::new(1);} pub interface I{fn f(self){BODY}}",
            "import prov; class C implements prov::I{} fn main(){lock prov::G::a as x{new C().f();}}",
            "lock G::a as y{y;}",
            false,
        ),
    ];
    for count in [16, 128] {
        for (frame, main, operation, valid) in cases {
            let project = super::super::tests::Project::new();
            let path = project.0.join("main.wi");
            let provider = project.0.join("prov.wi");
            let padding: String = (0..count).map(|i| format!("fn pad{i}(){{}}")).collect();
            let mut revision = CheckingRevision::default();
            let mut accepted = None;
            for body in ["", operation, operation, ""] {
                std::fs::write(
                    &provider,
                    format!("{}{padding}", frame.replace("BODY", body)),
                )
                .unwrap();
                compare_edit(&mut revision, &path, main, body.is_empty() || valid);
                let state = &revision.accepted.as_ref().unwrap().frontend;
                if let Some(base) = &accepted {
                    assert!(
                        Rc::ptr_eq(base, &state.frontend.db.effects),
                        "{frame}: forwarder fell back"
                    );
                    assert!(state.work.bodies <= 12);
                }
                accepted = Some(Rc::clone(&state.frontend.db.effects));
            }
        }
    }
}

#[test]
fn retained_method_defaults_keep_typed_readers_and_anchors() {
    for n in [16, 128] {
        let padding: String = (0..n).map(|i| format!("fn pad{i}(){{}}")).collect();
        let shape = "interface Shape {fn flat(self)->bool{return BODY;}} class Square implements Shape {} fn main(){println(new Square().flat());}";
        check_sequence(
            &format!("{padding}{shape}"),
            &[
                ("true", true),
                ("false", true),
                ("1", false),
                ("1", false),
                ("true", true),
            ],
        );
        check_sequence(
            &format!(
                "{padding}fn p()->bool{{BODY return true;}} {}",
                shape.replace("BODY", "p()")
            ),
            &[
                ("", true),
                ("println(1);", true),
                ("println(2);", true),
                ("", true),
            ],
        );
    }
}

#[test]
fn retained_generic_demands_follow_declaration_bindings() {
    check_sequence(
        "class Box<T>{pub fn value(self,x:T)->T{return BODY;}} fn main(){}",
        &[("x", true), ("(x)", true), ("1", false), ("x", true)],
    );
    check_sequence(
        "class Box<T>{pub fn value(self,x:T)->T{return x;}} fn main(){BODY}",
        &[
            ("", true),
            ("println(new Box<i64>().value(1));", true),
            ("println(new Box<i64>().value(2));", true),
            ("println(new Box<bool>().value(1));", false),
            ("println(new Box<bool>().value(true));", true),
            ("", true),
        ],
    );
    check_sequence(
        "fn id<T>(x:T)->T{return x;} fn wrap<T>(x:T)->T{return id(x);} fn main(){BODY}",
        &[
            ("", true),
            ("println(wrap(1));", true),
            ("println(wrap(true));", true),
            ("", true),
            ("let bad:bool=wrap(1);", false),
            ("println(wrap(1));", true),
        ],
    );
    check_sequence(
        "import std::collections::Array; fn main(){let a:Array<i64> = [1];BODY}",
        &[
            ("a;", true),
            ("println(a.len());", true),
            ("a;", true),
            ("println(a.len());", true),
        ],
    );
}

#[test]
fn retained_callback_warning_keeps_its_producer_phase_on_replay() {
    check_sequence(
        "fn pure(x:i64)->i64{return BODY;} fn a(f:fn(i64)->i64){f(1);a(f);} fn main(){a(pure);}",
        &[("x", true), ("x+1", true), ("x", true)],
    );
    check_sequence(
        "fn a(f:fn(i64)->i64){f(1);a(f);} fn main(){let g=|v:i64| v+BODY;a(g);}",
        &[("1", true), ("2", true), ("1", true)],
    );
}

#[test]
fn retained_callback_forwarding_rechecks_each_proof_before_publication() {
    let apps = "fn pure(x:i64)->i64{return x;} fn apply(f:fn(i64)->i64)->i64{return f(1);} fn other(f:fn(i64)->i64)->i64{return f(1);}";
    let relay = "fn relay(f:fn(fn(i64)->i64)->i64){f(risk);}";
    // An effect contract follows the calls that its own body makes. The other
    // proofs cover every body, so they also see the forwarded callable.
    for (forwarded, frame) in [
        (
            true,
            format!(
                "{apps} fn pass(g:fn(fn(i64)->i64)->i64)->fn(fn(i64)->i64)->i64{{return g;}} fn risk(x:i64)->i64{{println(x);return x+1;}} @effects(no_io) fn safe(){{apply(pure);}} fn main(){{let h=pass(BODY);h(risk);safe();}}"
            ),
        ),
        (
            true,
            format!(
                "{apps}{relay} fn risk(x:i64)->i64{{println(x);return x+1;}} @effects(no_io) fn safe(){{apply(pure);}} fn main(){{safe();relay(BODY);}}"
            ),
        ),
        (
            false,
            format!(
                "{apps}{relay} class G{{pub static a:i64=make();}} fn risk(x:i64)->i64{{return G::a;}} fn make()->i64{{return apply(pure);}} fn main(){{println(G::a);relay(BODY);}}"
            ),
        ),
        (
            false,
            format!(
                "import std::collections::Array; class G{{pub static data:Array<i64> = [1];}} {apps}{relay} fn risk(x:i64)->i64{{println(G::data.len());return x;}} fn work(){{apply(pure);}} fn main(){{spawn work();}} fn also(){{relay(BODY);}}"
            ),
        ),
        (
            true,
            format!(
                "class G{{pub static a:Mutex<i64> =Mutex::new(1);}} {apps}{relay} fn risk(x:i64)->i64{{lock G::a as y{{y;}}return x;}} fn main(){{lock G::a as x{{apply(pure);}}relay(BODY);}}"
            ),
        ),
        (
            true,
            format!(
                "{apps} fn risk(x:i64)->i64{{return x+1;}} fn also(){{let g=risk;g(1);}} pub fn expose()->fn(fn(i64)->i64)->i64{{return BODY;}} @effects(no_panic) fn safe(){{apply(pure);}} fn main(){{safe();}}"
            ),
        ),
    ] {
        check_sequence(
            &frame,
            &[("other", true), ("apply", forwarded), ("other", true)],
        );
    }
    let loud = "fn risk(x:i64)->i64{println(x);return x+1;}";
    for frame in [
        format!(
            "{apps} {loud} fn relay(f:fn(fn(i64)->i64)->i64){{f(BODY);}} @effects(no_io) fn safe(){{relay(apply);}} fn main(){{safe();}}"
        ),
        format!(
            "{apps} {loud} fn pass(g:fn(fn(i64)->i64)->i64)->fn(fn(i64)->i64)->i64{{return g;}} @effects(no_io) fn safe(){{let h=pass(apply);h(BODY);}} fn main(){{safe();}}"
        ),
        format!(
            "{apps} fn risk(x:i64)->i64{{return x+1;}} fn relay(f:fn(fn(i64)->i64)->i64){{f(BODY);}} @effects(no_panic) fn safe(){{relay(apply);}} fn main(){{safe();}}"
        ),
    ] {
        // The edit changes which functions an open callback can reach, so these
        // compare verdicts only: the checker may start over.
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        for (body, valid) in [("pure", true), ("risk", false), ("pure", true)] {
            compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
        }
    }
    check_sequence(
        "fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;} fn choose()->fn(i64)->i64{return BODY;} class G{pub static f:fn(i64)->i64=choose();} @effects(no_io) fn safe(){let g=G::f;g(1);} fn main(){safe();}",
        &[("pure", true), ("risk", false), ("pure", true)],
    );
}

#[test]
fn retained_callback_results_update_contract_and_safety_readers() {
    let choose = "fn pure(x:i64)->i64{return x;} fn choose()->fn(i64)->i64{return BODY;}";
    let invoke = "let g=choose();g(1);";
    for frame in [
        format!(
            "{choose} fn risk(x:i64)->i64{{println(x);return x+1;}} @effects(no_io) fn safe(){{{invoke}}} fn main(){{safe();}}"
        ),
        format!(
            "import std::collections::Array; class G{{pub static data:Array<i64> = [1];}} {choose} fn risk(x:i64)->i64{{println(G::data.len());return x;}} fn work(){{{invoke}}} fn main(){{spawn work();}}"
        ),
        format!(
            "{choose} class G{{pub static a:i64=make();}} fn make()->i64{{let g=choose();return g(1);}} fn risk(x:i64)->i64{{return G::a;}} fn main(){{println(G::a);}}"
        ),
        format!(
            "{choose} class G{{pub static a:Mutex<i64> =Mutex::new(1);}} fn risk(x:i64)->i64{{lock G::a as y{{y;}}return x;}} fn main(){{lock G::a as x{{{invoke}}}}}"
        ),
    ] {
        check_sequence(&frame, &[("pure", true), ("risk", false), ("pure", true)]);
    }
}

#[test]
fn retained_callback_arguments_revalidate_contracts_and_shared_readers() {
    let functions = "fn apply(f:fn(i64)->i64)->i64{return f(1);} fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;}";
    for (caller, risky) in [
        (
            "@effects(no_io) fn safe(){apply(BODY);} fn main(){safe();}",
            false,
        ),
        (
            "fn relay(g:fn(i64)->i64)->i64{return apply(g);} @effects(no_io) fn safe(){relay(BODY);} fn main(){safe();}",
            false,
        ),
        // Another caller's argument does not reach the contract.
        (
            "@effects(no_io) fn safe(){apply(pure);} fn main(){safe();apply(BODY);}",
            true,
        ),
    ] {
        check_sequence(
            &format!("{functions} {caller}"),
            &[("pure", true), ("risk", risky), ("pure", true)],
        );
    }
}

#[test]
fn retained_return_recursion_removal_preserves_imported_stage_owners() {
    let frame = "fn base(f:fn(i64)->i64,g:fn(i64)->i64,n:i64)->fn(i64)->i64{return |x:i64| f(x);} fn b(f:fn(i64)->i64,g:fn(i64)->i64,n:i64)->fn(i64)->i64{if n==0{return |x:i64| f(x);} return BODY;} @effects(no_io) fn user(x:i64)->i64{let r=b(|v:i64|v+1,|v:i64|{println(v);return v;},3);return r(x);} fn main(){println(user(1));}";
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("b(g,f,n-1)", false),
        ("base(f,g,n-1)", true),
        ("b(g,f,n-1)", false),
    ] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn retained_callback_invoked_through_new_result_level_matches_cold_contract() {
    // The edited body starts calling a lambda that another body returns from
    // its own lambda. The captured callback is supplied by the edited body,
    // so only the retained summary of that foreign lambda carries its calls.
    let maker =
        "fn mk(f:fn(i64)->i64)->fn(i64)->fn(i64)->i64{return |a:i64|{return |x:i64| f(x+a);};}";
    let loud = "|v:i64|{println(v);return v;}";
    let quiet = "|v:i64| v*2";
    let violates = [("x", true), ("q(x)", false), ("x", true)];
    for (frame, edits) in [
        (
            format!(
                "{maker} @effects(no_io) fn user(x:i64)->i64{{let r=mk({loud});let q=r(1);return BODY;}} fn main(){{println(user(1));}}"
            ),
            violates,
        ),
        // The same call written without the intermediate binding.
        (
            format!(
                "{maker} @effects(no_io) fn user(x:i64)->i64{{let r=mk({loud});let q=1;return BODY;}} fn main(){{println(user(1));}}"
            ),
            [("x", true), ("r(1)(x)", false), ("x", true)],
        ),
        // The returned lambda passes through another retained body.
        (
            format!(
                "{maker} fn feed()->fn(i64)->i64{{let r=mk({loud});return r(1);}} @effects(no_io) fn user(x:i64)->i64{{let q=feed();return BODY;}} fn main(){{println(user(1));}}"
            ),
            violates,
        ),
        // A different bit: the foreign lambda's own checked addition.
        (
            format!(
                "{maker} @effects(no_panic) fn user(x:i64)->i64{{let r=mk({quiet});let q=r(1);return BODY;}} fn main(){{println(user(1));}}"
            ),
            violates,
        ),
        // Valid control: the reached lambda and its callback perform no I/O.
        (
            format!(
                "{maker} @effects(no_io) fn user(x:i64)->i64{{let r=mk({quiet});let q=r(1);return BODY;}} fn main(){{println(user(1));}}"
            ),
            [("x", true), ("q(x)", true), ("x", true)],
        ),
        // The call stays; the edit swaps the callback captured by the
        // foreign lambda, so its retained summary must follow the argument.
        (
            format!(
                "{maker} @effects(no_io) fn user(x:i64)->i64{{let r=mk(BODY);let q=r(1);return q(x);}} fn main(){{println(user(1));}}"
            ),
            [(quiet, true), (loud, false), (quiet, true)],
        ),
        // The same swap in the relaying body, with the contract on its caller.
        (
            format!(
                "{maker} fn feed()->fn(i64)->i64{{let r=mk(BODY);return r(1);}} @effects(no_io) fn user(x:i64)->i64{{let q=feed();return q(x);}} fn main(){{println(user(1));}}"
            ),
            [(quiet, true), (loud, false), (quiet, true)],
        ),
    ] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        for (body, valid) in edits {
            compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
        }
    }
}

#[test]
fn retained_callback_arguments_update_all_safety_proofs() {
    let functions = "fn apply(f:fn(i64)->i64)->i64{return f(1);} fn pure(x:i64)->i64{return x;}";
    let array = "import std::collections::Array; class G{pub static data:Array<i64> = [1];}";
    for frame in [
        format!(
            "{array} {functions} fn risk(x:i64)->i64{{println(G::data.len());return x;}} fn work(){{apply(BODY);}} fn main(){{spawn work();}}"
        ),
        format!(
            "{functions} class G{{pub static a:i64=make();}} fn make()->i64{{return apply(BODY);}} fn risk(x:i64)->i64{{return G::a;}} fn main(){{println(G::a);}}"
        ),
        format!(
            "{functions} class G{{pub static a:Mutex<i64> =Mutex::new(1);}} fn risk(x:i64)->i64{{lock G::a as x{{x;}}return x;}} fn main(){{lock G::a as x{{println(apply(BODY));}}}}"
        ),
    ] {
        check_sequence(&frame, &[("pure", true), ("risk", false), ("pure", true)]);
    }
    check_sequence(
        &format!(
            "{array} {functions} fn work(){{let g=|x:i64| BODY;println(apply(g));}} fn main(){{spawn work();}}"
        ),
        &[
            ("x", true),
            ("{println(G::data.len());return x;}", false),
            ("x+1", true),
            ("x", true),
        ],
    );
}

#[test]
fn retained_provider_closure_matches_cold_producers_and_proofs() {
    let task = "fn work(){BODY} fn main(){spawn work();}";
    let call = "prov::f(1);";
    for (provider, frame, edits) in [
        (
            "class G{pub static a:Mutex<i64> =Mutex::new(1);} fn h(){lock G::a as y{y;}} pub fn f<T>(v:T){lock G::a as x{h();x;}}",
            "fn main(){BODY}",
            vec![("", true), (call, false), ("println(1);", true)],
        ),
        (
            "class G{pub static a:Mutex<i64> =Mutex::new(1);} pub fn f<T>(v:T){lock G::a as x{x;}}",
            "fn main(){BODY}",
            vec![
                ("", true),
                (call, true),
                ("", true),
                ("prov::f(true);", true),
            ],
        ),
        (
            "class G{pub static a:Mutex<i64> =Mutex::new(1);} fn helper(){} pub fn f<T>(v:T){lock G::a as x{helper();x;}}",
            "fn main(){BODY}",
            vec![
                ("", true),
                (call, true),
                ("", true),
                ("prov::f(true);", true),
            ],
        ),
        (
            "pub fn f<T>(v:T){sleep(1);}",
            "class G{pub static a:Mutex<i64> =Mutex::new(1);} fn main(){lock G::a as x{BODY}}",
            vec![("", true), (call, false), ("x;", true)],
        ),
        (
            "pub fn f<T>(x:T){one();} fn one(){}",
            task,
            vec![
                ("", true),
                (call, true),
                ("", true),
                ("prov::f(true);", true),
            ],
        ),
        (
            "import std::collections::Array; class G{pub static data:Array<i64> = [1];} pub fn f<T>(x:T){println(G::data.len());}",
            task,
            vec![
                ("", true),
                (call, false),
                ("println(1);", true),
                (call, false),
            ],
        ),
        (
            "pub fn one()->i64{return 1;}",
            "fn f<T>(v:T)->i64{return BODY;} fn main(){}",
            vec![
                ("1", true),
                ("prov::one()", true),
                ("true", false),
                ("prov::one()", true),
                ("1", true),
            ],
        ),
        (
            "pub fn f<T>(v:T)->i64{return match 3{_=>1,x if x>0=>2};}",
            "fn main(){BODY}",
            vec![
                ("", true),
                (call, true),
                ("prov::f(1);prov::f(true);", true),
                ("prov::f(true);", true),
                ("", true),
            ],
        ),
        (
            "pub fn f<T>(v:T)->i64{return 1+1;}",
            "@effects(no_panic) fn safe()->i64{return BODY;} fn main(){println(safe());}",
            vec![
                ("1", true),
                ("prov::f(1)", false),
                ("2", true),
                ("prov::f(true)", false),
            ],
        ),
        (
            "pub fn id<T>(v:T)->T{return v;} pub fn a<T>(v:T)->T{return id(v);} pub fn b<T>(v:T)->T{return id(v);}",
            "fn main(){BODY}",
            vec![
                ("println(prov::a(1));", true),
                ("println(prov::b(1));", true),
                ("", true),
                ("println(prov::a(1));", true),
            ],
        ),
    ] {
        let project = super::super::tests::Project::new();
        std::fs::write(project.0.join("prov.wi"), provider).unwrap();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let mut accepted = None;
        for (body, success) in edits {
            let source = format!("import prov; {}", frame.replace("BODY", body));
            compare_edit(&mut revision, &path, &source, success);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(first) = &accepted {
                assert!(
                    Rc::ptr_eq(first, &state.frontend.db.effects),
                    "structural check for {source}"
                );
                assert!(state.work.bodies <= 8);
            }
            accepted = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_replaces_dispatch_reads_and_indirect_proof_edges() {
    check_sequence(
        "fn take(x:i64)->i64{return x;} pub fn apply(f:fn(i64)->i64)->i64{return BODY;} fn worker(){} fn main(){spawn worker();println(apply(take));}",
        &[("1", true), ("f(42)", true), ("2", true), ("f(43)", true)],
    );
    check_sequence(
        "fn take(x:i64)->i64{return x;} fn apply(f:fn(i64)->i64)->i64{return BODY;} fn worker(){} fn main(){spawn worker();println(apply(take));}",
        &[("1", true), ("f(42)", true), ("2", true)],
    );
    check_sequence(
        "class G{pub static a:i64=1;pub static b:i64=get();} fn get()->i64{return BODY;} fn main(){println(G::b);}",
        &[("1", true), ("G::a", true), ("G::b", false), ("2", true)],
    );
    for (frame, body) in [
        (
            "interface I{fn value(self)->i64;} class C implements I{pub fn value(self)->i64{return 1;}} fn f(x:I){BODY} fn worker(){} fn main(){spawn worker();f(new C());}",
            "println(x.value());",
        ),
        (
            "class G{pub static a:i64=1;pub static b:i64=get();} fn get()->i64{return G::a;} fn main(){BODY}",
            "println(G::a);",
        ),
        (
            "class G{pub static a:Mutex<i64> =Mutex::new(1);} fn run(){} fn worker(){lock G::a as x{run();}} fn main(){spawn worker();BODY}",
            "let f=|x:i64| x+1;println(f(1));",
        ),
    ] {
        check_sequence(frame, &[("", true), (body, true), ("", true), (body, true)]);
    }
}

#[test]
fn retained_constructor_and_sibling_bodies_use_the_receiver_environment() {
    check_sequence(
        "class Box<T>{pub fn other(self,x:T)->T{return x;} pub fn value(self,x:T)->T{return BODY;}} fn main(){println(new Box<i64>().value(1));}",
        &[("x", true), ("self.other(x)", true), ("x", true)],
    );
    check_sequence(
        "class Box<T>{pub v:T;pub init(self,v:T){self.v=v;println(BODY);}pub fn value(self)->T{return self.v;}} fn main(){new Box<i64>(1).value();}",
        &[("1", true), ("2", true), ("3+2", true), ("1", true)],
    );
    let call = "new Box<i64>(1).value();";
    check_sequence(
        "class Box<T>{pub v:T;pub init(self,v:T){self.v=v;println(1);}pub fn value(self)->T{return self.v;}} @effects(no_io) fn safe(){BODY} fn main(){safe();}",
        &[
            ("", true),
            (call, false),
            ("let x=1;x;", true),
            (call, false),
        ],
    );
}

#[test]
fn retained_sibling_proof_uses_local_receiver_identity() {
    let project = super::super::tests::Project::new();
    std::fs::write(project.0.join("prov.wi"),"pub class Box<T>{pub fn other(self,x:T)->T{return x;} pub fn value(self,x:T)->T{return self.other(x);}}").unwrap();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for v in ["", "println(new prov::Box<i64>().value(1));"] {
        compare_edit(
            &mut revision,
            &path,
            &format!("import prov; fn main(){{{v}}}"),
            true,
        );
    }
}
#[test]
fn retained_projected_edges_resolve_changed_members() {
    for (frame, body, sel) in [
        (
            "interface I{fn value(self)->i64;} class C implements I{pub fn value(self)->i64{return 1;}} fn f(x:I){BODY} fn worker(){} fn main(){spawn worker();f(new C());}",
            "println(x.value());",
            "f",
        ),
        (
            "class Box<T>{pub v:T;pub init(self,v:T){self.v=v;println(1);}pub fn value(self)->T{return self.v;}} fn main(){BODY}",
            "new Box<i64>(1).value();",
            "Box::init",
        ),
    ] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        for v in ["", body, "", body] {
            compare_edit(&mut revision, &path, &frame.replace("BODY", v), true);
            let (_, records) = revision
                .accepted
                .as_ref()
                .unwrap()
                .effects
                .as_ref()
                .unwrap();
            for key in ["main", sel] {
                records
                    .selected(key)
                    .unwrap_or_else(|e| panic!("{key}: {e:?}"));
            }
        }
    }
}
#[test]
fn retained_qualified_instances_keep_their_declaring_environment() {
    let provider = "pub fn id<T>(v:T)->T{return v;} pub class Box<T>{pub fn value(self,v:T)->T{return id(v);}}";
    let method = "println(new prov::Box<i64>().value(1));";
    for (header, edits) in [
        (
            "import prov; fn id<T>(v:T)->T{return v;}",
            vec![
                "println(prov::id(1));println(id(true));",
                "println(id(1));println(prov::id(true));",
                "println(id(1));println(prov::id(1));",
                "println(prov::id(1));",
                "println(id(1));",
                "",
                "println(prov::id(true));",
            ],
        ),
        (
            "import prov;",
            vec![
                method,
                "",
                method,
                "println(new prov::Box<bool>().value(true));",
                "",
                method,
            ],
        ),
        (
            "import prov::Box;",
            vec![
                "println(new Box<i64>().value(1));",
                "",
                "println(new Box<i64>().value(2));",
                "",
            ],
        ),
    ] {
        let project = super::super::tests::Project::new();
        std::fs::write(project.0.join("prov.wi"), provider).unwrap();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        let mut accepted = None;
        for calls in edits {
            let source = format!("{header} fn main(){{{calls}}}");
            compare_edit(&mut revision, &path, &source, true);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(first) = &accepted {
                assert!(
                    Rc::ptr_eq(first, &state.frontend.db.effects),
                    "structural check for {source}"
                );
                assert!(state.work.bodies <= 8);
            }
            accepted = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_writes_invalidate_sharing_readers_and_rollback() {
    check_sequence(
        "interface Value extends Sync {fn get(self)->i64;} class Box implements Value{pub value:i64;pub fn get(self)->i64{return self.value;} pub fn set(&mut self,n:i64){BODY}} fn main(){}",
        &[
            ("", true),
            ("self.value=n;", false),
            ("n;", true),
            ("self.value=n;", false),
            ("", true),
        ],
    );
    let class = "class Box{pub value:i64;pub fn set(&mut self,n:i64){BODY}}";
    check_sequence(
        &format!("{class} fn main(){{new Box(0).set(1);}}"),
        &[
            ("", true),
            ("self.value=n;", true),
            ("", true),
            ("self.value=n;", true),
        ],
    );
    let sharing = format!(
        "{class} class G{{pub static data:Box = new Box(0);}} fn work(){{println(G::data.value);}} fn main(){{spawn work();}}"
    );
    check_sequence(
        &sharing,
        &[
            ("", true),
            ("self.value=n;", false),
            ("n;", true),
            ("self.value=1;", false),
            ("", true),
        ],
    );
    check_sequence(
        &sharing.replace("spawn work();", "work();"),
        &[
            ("self.value=n;", true),
            ("", true),
            ("self.value=n;", true),
            ("", true),
        ],
    );
}

#[test]
fn retained_task_membership_checks_new_reachability() {
    check_sequence(
        "fn work(){} fn other(){} fn main(){BODY}",
        &[
            ("", true),
            ("spawn work();", true),
            ("spawn other();", true),
            ("spawn other();spawn work();", true),
            ("spawn work();", true),
            ("", true),
        ],
    );
    check_sequence(
        "import std::collections::Array; class G{pub static data:Array<i64> = [1];} fn work(){println(G::data.len());} fn other(){} fn main(){BODY}",
        &[
            ("", true),
            ("spawn work();", false),
            ("spawn other();", true),
            ("spawn work();", false),
            ("", true),
            ("work();", true),
            ("spawn other();work();", false),
        ],
    );
}

#[test]
fn retained_imported_instances_share_and_release_their_signatures() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(
        project.0.join("prov.wi"),
        "pub fn id<T>(v:T)->T{return v;} pub fn wrap<T>(v:T)->T{return id(v);}",
    )
    .unwrap();
    let mut revision = CheckingRevision::default();
    let mut accepted = None;
    for (calls, live) in [
        ("", 0),
        ("println(prov::wrap(1));", 2),
        ("println(prov::wrap(true));", 2),
        ("", 0),
        ("println(prov::wrap(1));", 2),
        ("", 0),
    ] {
        let source = format!("import prov; fn main(){{{calls}}}");
        compare_edit(&mut revision, &path, &source, true);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &accepted {
            assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
        }
        accepted = Some(Rc::clone(&state.frontend.db.effects));
        assert_eq!(
            state
                .imported
                .iter()
                .flat_map(|units| units.values())
                .map(|set| set.len())
                .sum::<usize>(),
            live
        );
    }
}

#[test]
fn retained_generic_warning_producers_only_contribute_in_their_pass() {
    check_sequence(
        "fn z()->i64{return match 4{_=>1,x if x>0=>2};} fn f<T>(v:T)->i64{return match 3{_=>1,x if x>0=>2};} fn h()->i64{return match 2{_=>1,x if x>0=>2};} fn main(){BODY}",
        &[
            ("", true),
            ("println(f(1));", true),
            ("println(f(true));println(f(1));", true),
            ("", true),
        ],
    );
    let warning = "match 3{_=>1,x if x>0=>2}";
    check_sequence(
        "fn f<T>(v:T)->i64{return BODY;} fn main(){println(f(1));println(f(true));}",
        &[
            ("1", true),
            (warning, true),
            ("f(v)", true),
            ("true", false),
            ("f(v)", true),
            (warning, true),
            ("1", true),
        ],
    );
}

#[test]
fn retained_nested_acquisitions_and_sharing_sites_can_be_replaced() {
    let nested = "lock G::a as x{lock G::b as y{x;y;}}";
    let reverse = "lock G::b as x{lock G::a as y{x;y;}}";
    let locks = "class G{pub static a:Mutex<i64> =Mutex::new(1);pub static b:Mutex<i64> =Mutex::new(1);} fn f(){BODY} fn worker(){OTHER} fn main(){worker();f();}";
    check_sequence(
        &locks.replace("OTHER", ""),
        &[
            ("", true),
            (nested, true),
            ("", true),
            (reverse, true),
            ("", true),
        ],
    );
    check_sequence(
        &locks.replace("OTHER", reverse),
        &[("", true), (nested, false), (reverse, true), ("", true)],
    );
    let array = "import std::collections::Array; class G{pub static data:Array<i64> = [0];} fn f(){BODY} fn worker(){} fn main(){spawn worker();}";
    let read = "println(G::data.len());";
    check_sequence(
        &array.replace(
            "fn f(){BODY} fn worker(){}",
            &format!("fn z(){{{read}}} fn f(){{{read}}} fn worker(){{BODY}}"),
        ),
        &[
            ("", true),
            ("f();z();", false),
            ("z();f();", false),
            ("", true),
        ],
    );
    check_sequence(array, &[(read, true), ("", true), (read, true), ("", true)]);
    check_sequence(
        &array.replace("spawn worker();", "spawn f();"),
        &[
            ("", true),
            (read, false),
            ("println(1);", true),
            (read, false),
            ("", true),
        ],
    );
}

#[test]
fn retained_array_provider_is_selectable() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let code =
        "import std::collections::Array; fn main(){let a:Array<i64> = [1];println(a.len());}";
    compare_edit(&mut revision, &path, code, true);
    let _symbols = revision.symbols.enter();
    let accepted = revision.accepted.as_ref().unwrap();
    let (_, records) = accepted.effects.as_ref().unwrap();
    records.selected("main").unwrap();
}

#[test]
fn retained_lock_errors_follow_body_diagnostics() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let clean = "class L { pub static a: Mutex<i64> = Mutex::new(1); } fn take() { lock L::a as x { x; } } fn safe() {} fn work() { lock L::a as y { safe(); } } fn w()->i64{return match 3 { _ => 1, x if x > 0 => 2 };} fn main(){work();}";
    let mut revision = CheckingRevision::default();
    compare_edit(&mut revision, &path, clean, true);
    for call in ["take();", "take(); let bad:i64=true;"] {
        let result = compare_edit(&mut revision, &path, &clean.replace("safe();", call), false);
        let text = format!("{:?}", result.0);
        assert!(text.find("W1201").unwrap() < text.find("E2605").unwrap());
        assert!(text.find("E2605").unwrap() < text.find("E2604").unwrap());
        assert_eq!(revision.accepted.as_ref().unwrap().frontend.work.bodies, 1);
        compare_edit(&mut revision, &path, clean, true);
    }
}

#[test]
fn retained_callable_bindings_and_nested_readers_are_local() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}() {{}}\n"))
            .collect::<String>();
        for (tail, old, new, regions) in [
            (
                "class Box {pub fn value(self,x:i64)->i64{return x+1;}} fn main(){println(new Box().value(3));}",
                "x+1",
                "x+x",
                1,
            ),
            (
                "fn main(){let x=1;let f=|a:i64| a+x;println(f(3));}",
                "a+x",
                "a+a+x",
                1,
            ),
            (
                "fn leaf()->i64{return 1;} class Box {pub fn value(self)->i64{return leaf();}} fn main(){println(new Box().value());}",
                "return 1;",
                "return 1+2;",
                3,
            ),
            (
                "fn leaf()->i64{return 1;} fn main(){let f=|a:i64| a+leaf();println(f(3));}",
                "return 1;",
                "return 1+2;",
                2,
            ),
            (
                "fn leaf()->i64{return 1;} fn main(){let x=leaf();let f=|a:i64| a+x;println(f(3));}",
                "return 1;",
                "return 1+2;",
                2,
            ),
            (
                "fn work(){  } fn main(){spawn work();}",
                "{  }",
                "{ println(1); }",
                2,
            ),
        ] {
            let mut revision = CheckingRevision::default();
            let clean = format!("{padding}{tail}");
            compare_edit(&mut revision, &path, &clean, true);
            let base = Rc::clone(
                &revision
                    .accepted
                    .as_ref()
                    .unwrap()
                    .frontend
                    .frontend
                    .db
                    .effects,
            );
            for src in [&clean.replace(old, new), &clean] {
                compare_edit(&mut revision, &path, src, true);
                let state = &revision.accepted.as_ref().unwrap().frontend;
                assert!(Rc::ptr_eq(&base, &state.frontend.db.effects), "{tail}");
                assert_eq!(state.work.regions, regions, "{tail}");
                if tail.contains("fn leaf") {
                    let (_, records) = revision
                        .accepted
                        .as_ref()
                        .unwrap()
                        .effects
                        .as_ref()
                        .unwrap();
                    assert_eq!(records.selected("leaf").unwrap().functions.len(), 1);
                }
                assert_eq!(
                    state.work.bodies,
                    if regions == 1 && tail.contains("let f=") {
                        2
                    } else {
                        1
                    },
                    "{tail}"
                );
            }
        }
    }
}

#[test]
fn retained_edits_rebuild_callable_trees_and_update_their_edges() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let cases = [
        "fn value(x:i64)->i64{return BODY;} fn main(){println(value(3));}",
        "class Box {pub fn value(self,x:i64)->i64{return BODY;}} fn main(){println(new Box().value(3));}",
        "fn main(){let extra = 1;let f=|x:i64| BODY + extra;println(f(3));}",
        "fn id<T>(v:T)->T{return v;} fn main(){let x=3;println(id(BODY));}",
        "fn value<T>(v:T)->i64{let x=3; return BODY;} fn main(){println(value(3));println(value(true));}",
    ];
    for count in [8, 64] {
        let padding = (0..count)
            .map(|i| format!("fn other{i}(){{}}\n"))
            .collect::<String>();
        for tail in cases {
            let mut revision = CheckingRevision::default();
            let mut identity = None;
            for (body, leaf, valid) in [
                ("x", "y", true),
                ("x+x", "y", true),
                ("leaf(x)", "y", true),
                ("leaf(x)", "y+y", true),
                ("leaf(x)", "y", true),
                ("x", "y", true),
                ("x", "y+y", true),
                ("x", "y", true),
            ] {
                let source = format!(
                    "{padding}fn leaf(y:i64)->i64{{return {leaf};}} {}",
                    tail.replace("BODY", body)
                );
                compare_edit(&mut revision, &path, &source, valid);
                let state = revision.accepted.as_ref().unwrap();
                if let Some(first) = &identity {
                    assert!(
                        Rc::ptr_eq(first, &state.frontend.frontend.db.effects),
                        "{body} {leaf}: {tail}"
                    );
                    assert!(
                        (1..=4).contains(&state.frontend.work.regions),
                        "{body} {leaf}: {tail}"
                    );
                    assert!(state.frontend.work.bodies <= 2, "{body}: {tail}");
                    if body == "x" && leaf == "y+y" {
                        assert_eq!(state.frontend.work.regions, 1);
                    }
                }
                identity = Some(Rc::clone(&state.frontend.frontend.db.effects));
            }
        }
    }
}

#[test]
fn retained_task_hazard_changes_propagate_and_roll_back() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    for (edge, task, valid) in [
        ("safe", "safe", true),
        ("risk", "safe", true),
        ("risk", "middle", false),
        ("safe", "safe", true),
        ("safe", "middle", true),
        ("risk", "middle", false),
        ("safe", "middle", true),
        ("safe", "safe", true),
    ] {
        let source = format!(
            "import std::collections::Array; class G {{pub static data:Array<i64> = [0];}} fn risk(){{println(G::data.len());}} fn safe(){{}} fn leaf(){{{edge}();}} fn middle(){{leaf();}} fn worker(){{{task}();}} fn main(){{spawn worker();}}"
        );
        let result = compare_edit(&mut revision, &path, &source, valid);
        if !valid {
            assert!(format!("{:?}", result.0).contains("E2402"));
        }
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &identity {
            assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
        }
        identity = Some(Rc::clone(&state.frontend.db.effects));
    }
}

#[test]
fn retained_template_errors_preserve_instance_order_and_recovery() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let warning = "fn w()->i64{return match 3{_=>1,x if x>0=>2};}";
    for (body, ok) in [
        (
            "fn id<T>(v:T)->T{return BODY;} fn main(){println(id(1));println(id(true));}",
            "v",
        ),
        (
            "fn id<T>(v:T)->T{return v;} fn main(){let x=1;let n:i64=id(BODY);println(id(true));}",
            "x",
        ),
    ] {
        let mut revision = CheckingRevision::default();
        let mut identity = None;
        for value in [ok, "true", "missing", &format!("({ok})")] {
            let text = format!("{}{warning}", body.replace("BODY", value));
            compare_edit(
                &mut revision,
                &path,
                &text,
                value == ok || value.starts_with('('),
            );
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(first) = &identity {
                assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
                assert_eq!(state.work.regions, 1);
            }
            identity = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_generic_source_effects_are_selective() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for expr in ["1", "2", "3+4", "1"] {
        let source = format!("fn id<T>(x:T)->T{{return x;}} fn main(){{println(id({expr}));}}");
        compare_edit(&mut revision, &path, &source, true);
        let state = revision.accepted.as_ref().unwrap();
        let (_, records) = state.effects.as_ref().unwrap();
        assert_eq!(records.selected("id").unwrap().functions.len(), 1);
        assert_eq!(records.selected("main").unwrap().functions.len(), 2);
    }
}

#[test]
fn retained_contract_phase_precedes_build_proofs() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let clean = "import std::collections::Array; class G { pub static data: Array<i64> = [1]; }
            fn safe() {} fn risk() { println(G::data.len()); }
            fn worker(x:i64)->i64 {safe(); return x;}
            @effects(no_panic) fn task() { worker(2); }
            fn main(){spawn task();}";
    compare_edit(&mut revision, &path, clean, true);
    for (body, code) in [
        ("risk(); return x+1;", "E2610"),
        ("risk(); return x;", "E2402"),
    ] {
        let result = compare_edit(
            &mut revision,
            &path,
            &clean.replace("safe(); return x;", body),
            false,
        );
        assert_eq!(result.0.len(), 1);
        assert!(result.0[0].to_string().contains(code));
        assert!(revision.accepted.as_ref().unwrap().frontend.work.regions > 0);
        compare_edit(&mut revision, &path, clean, true);
    }
}

#[test]
fn retained_contract_warnings_match_each_checker_phase() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(project.0.join("prov.wi"), "pub fn foo() {}").unwrap();
    let mut revision = CheckingRevision::default();
    let clean = "import prov; fn leaf(x:i64)->i64 {return x;}
            @effects(no_panic) fn caller()->i64 {return leaf(3);}
            fn w()->i64{return match 3 { _ => 1, x if x > 0 => 2 };}
            fn main(){println(caller());}";
    compare_edit(&mut revision, &path, clean, true);
    for body in [
        "return x+1;",
        "prov::foo(); return x+1;",
        "let n=x+1; return true;",
    ] {
        let result = compare_edit(
            &mut revision,
            &path,
            &clean.replace("return x;", body),
            false,
        );
        assert!(result.0.last().unwrap().to_string().contains("E2610"));
        assert!(revision.accepted.as_ref().unwrap().frontend.work.regions >= 2);
        compare_edit(&mut revision, &path, clean, true);
    }
}

#[test]
fn retained_singleton_self_edge_changes_recursion_in_place() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for n in [16, 64, 256] {
        let mut revision = CheckingRevision::default();
        let padding = (0..n)
            .map(|i| format!("fn pad{i}() {{}}\n"))
            .collect::<String>();
        let clean = format!(
            "{padding}fn leaf(x:i64)->i64 {{ if x==0 {{return 0;}} return x; }} fn main(){{println(leaf(2));}}"
        );
        compare_edit(&mut revision, &path, &clean, true);
        let db = Rc::clone(
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects,
        );
        for recursive in [true, false, true, false] {
            let src = if recursive {
                clean.replace("return x;", "return leaf(0);")
            } else {
                clean.clone()
            };
            compare_edit(&mut revision, &path, &src, true);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            assert!(Rc::ptr_eq(&db, &state.frontend.db.effects));
            let _scope = revision.symbols.enter();
            assert_eq!(
                db.is_recursive(UnitId::ENTRY, FunctionId::free("leaf")),
                recursive
            );
            assert!((1..=2).contains(&state.work.regions));
            assert!(state.work.bodies <= 3);
        }
    }
}

#[test]
fn retained_task_import_uses_provider_sensitivity() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(project.0.join("prov.wi"), "import std::collections::Array; class G { pub static data: Array<i64> = [1]; } pub fn safe() {} pub fn risk(){println(G::data.len());}").unwrap();
    for n in [16, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}() {{}}\n"))
            .collect::<String>();
        let mut revision = CheckingRevision::default();
        let mut identity = None;
        for call in ["", "prov::safe();", "prov::risk();", ""] {
            let src = format!(
                "import prov; {padding}fn worker(){{ {call} }} fn main(){{prov::safe(); spawn worker();}}"
            );
            let valid = !call.contains("risk");
            let result = compare_edit(&mut revision, &path, &src, valid);
            if !valid {
                assert!(format!("{:?}", result.0).contains("E2402"));
            }
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(first) = &identity {
                assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
                assert!(state.work.regions <= 2 && state.work.regions > 0);
            }
            identity = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_contracts_report_all_callers_and_full_witnesses() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for target in ["leaf", "middle"] {
        let mut revision = CheckingRevision::default();
        let clean = format!(
            "fn leaf(x:i64) -> i64 {{ return x; }}\nfn middle(x:i64) -> i64 {{ return leaf(x); }}\n@effects(no_panic) fn z(x:i64) -> i64 {{ return {target}(x); }}\n@effects(no_panic) fn a(x:i64) -> i64 {{ return {target}(x); }}\nfn main() {{ println(z(1)); println(a(2)); }}"
        );
        compare_edit(&mut revision, &path, &clean, true);
        let changed = clean.replace("return x;", "\n return x + 1;");
        let result = compare_edit(&mut revision, &path, &changed, false);
        assert_eq!(result.0.len(), 2);
        assert!(result.0.iter().all(|d| d.to_string().contains("E2610")));
        let state = &revision.accepted.as_ref().unwrap().frontend;
        assert!(state.work.regions >= 3);
        compare_edit(&mut revision, &path, &clean, true);
        let mixed = clean.replace("return x;", "let n = x+1; return true;");
        let result = compare_edit(&mut revision, &path, &mixed, false);
        assert_eq!(result.0.len(), 3);
        assert!(result.0[0].to_string().contains("E0201"));
        assert!(
            result.0[1..]
                .iter()
                .all(|d| d.to_string().contains("E2610"))
        );
        assert!(revision.accepted.as_ref().unwrap().frontend.work.regions >= 3);
        compare_edit(&mut revision, &path, &clean, true);
    }
}

#[test]
fn positive_effect_retained_contracts_match_cold_after_body_rewire() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for contract in ["@pure", "@effects(no_db)", ""] {
        let bound = if contract.is_empty() { "uses {}" } else { "" };
        let clean = format!(
            "effect db; fn entry()->void uses {{db}}{{}} fn path(){{entry();}} fn leaf(){{}} {contract} fn caller()->void {bound}{{leaf();}} fn main(){{caller();}}"
        );
        let mut revision = CheckingRevision::default();
        compare_edit(&mut revision, &path, &clean, true);
        let changed = clean.replace("fn leaf(){}", "fn leaf(){path();}");
        let result = compare_edit(&mut revision, &path, &changed, false);
        assert!(
            result.0.iter().any(|diagnostic| {
                let text = diagnostic.to_string();
                text.contains("E2610") && text.contains("caller -> leaf -> path -> entry")
            }),
            "{contract} {bound}: {:?}",
            result.0
        );
        compare_edit(&mut revision, &path, &clean, true);
    }
    let clean = "effect db; fn entry()->void uses {db}{} fn leaf(){} class Hook{pub f:fn()->void uses {};} fn main(){let h=new Hook(leaf);}";
    let mut revision = CheckingRevision::default();
    compare_edit(&mut revision, &path, clean, true);
    compare_edit(
        &mut revision,
        &path,
        &clean.replace("fn leaf(){}", "fn leaf(){entry();}"),
        false,
    );
    compare_edit(&mut revision, &path, clean, true);
    let provider = project.0.join("store.wi");
    let provider_clean =
        "module store; pub effect db; pub fn entry()->void uses {db}{} pub fn leaf(){}";
    std::fs::write(&provider, provider_clean).unwrap();
    let imported = "import store; class Hook{pub f:fn()->void uses {};} fn main(){let h=new Hook(store::leaf);}";
    let mut revision = CheckingRevision::default();
    compare_edit(&mut revision, &path, imported, true);
    std::fs::write(
        &provider,
        provider_clean.replace("fn leaf(){}", "fn leaf(){entry();}"),
    )
    .unwrap();
    compare_edit(&mut revision, &path, imported, false);
    std::fs::write(&provider, provider_clean).unwrap();
    compare_edit(&mut revision, &path, imported, true);
}

#[test]
fn positive_effect_loop_readers_match_cold_replay() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("store.wi");
    let quiet = "module store; pub effect db; pub fn entry()->void uses {db}{} pub fn leaf(){}";
    let loud = quiet.replace("fn leaf(){}", "fn leaf(){entry();}");
    let source = "import store; fn quiet(){} class Hook{pub f:fn()->void uses {};} fn main(){let mut f=quiet;for i in 0..2{let h=new Hook(f);f=store::leaf;}}";
    let mut revision = CheckingRevision::default();
    for (provider_source, valid) in [(quiet, true), (loud.as_str(), false), (quiet, true)] {
        std::fs::write(&provider, provider_source).unwrap();
        let result = compare_edit(&mut revision, &path, source, valid);
        if !valid {
            assert!(
                result
                    .0
                    .iter()
                    .any(|error| error.to_string().contains("E2610")),
                "{:?}",
                result.0
            );
        }
    }
    let shifted = source.replace("fn main(){", "fn main(){\n\n");
    compare_edit(&mut revision, &path, &shifted, true);
    std::fs::write(&provider, &loud).unwrap();
    compare_edit(&mut revision, &path, &shifted, false);
    std::fs::write(&provider, quiet).unwrap();
    compare_edit(&mut revision, &path, source, true);
}

#[test]
fn positive_effect_capture_edits_match_cold_replay() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("let x=1;", true),
        ("f=quiet;", true),
        ("f=loud;", false),
        ("f=quiet;", true),
        ("let x=1;", true),
        ("let h=||{f=loud;};h();", false),
        ("let h=||{f=quiet;};h();", true),
    ] {
        let source = format!(
            "fn quiet(){{}} fn loud(){{println(1);}} fn take(f:fn()->void uses {{}}){{}} fn main(){{let mut f=quiet;let g=||{{{body}}};g();take(f);}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
    }
    compare_edit(
        &mut revision,
        &path,
        "fn quiet(){} fn take(f:fn()->void uses {}){} fn main(){let mut f=quiet;take(f);}",
        true,
    );
}

#[test]
fn retained_contract_includes_unchanged_callee_path_after_rewire() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let clean = "fn before() {} fn boom(x:i64) -> i64 { return x + 1; } fn path(x:i64) -> i64 { return boom(x); } fn leaf(x:i64) -> i64 { return x; } @effects(no_panic) fn a(x:i64) -> i64 { return leaf(x); } fn main(){ println(a(3)); }";
    compare_edit(&mut revision, &path, clean, true);
    let shifted = clean.replace("before() {", "before() {\n\n");
    compare_edit(&mut revision, &path, &shifted, true);
    let result = compare_edit(
        &mut revision,
        &path,
        &shifted.replace("return x;", "return path(x);"),
        false,
    );
    assert_eq!(result.0.len(), 1);
    assert!(
        result.0[0]
            .to_string()
            .contains("a -> leaf -> path -> boom")
    );
    assert!(revision.accepted.as_ref().unwrap().frontend.work.regions >= 2);
}

#[test]
fn retained_lock_witnesses_follow_successive_edits() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let clean = "class L { pub static a: Mutex<i64> = Mutex::new(1); }\nfn before() { }\nfn take() { lock L::a as x { x; } }\nfn safe() {} fn work() { lock L::a as y { safe(); } } fn main() { work(); }";
    let shifted = clean.replace("before() { ", "before() {\n\n\n");
    let nested = shifted.replace("take() { ", "take() {\n\n");
    let again = nested.replace("before() {\n", "before() {\n\n");
    compare_edit(&mut revision, &path, clean, true);
    let base = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    for current in [shifted, nested, again] {
        compare_edit(&mut revision, &path, &current, true);
        assert!(Rc::ptr_eq(
            &base,
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects
        ));
        for changed in [
            current.replace("safe();", "take();"),
            current.replace("safe() {}", "safe() { take(); }"),
        ] {
            let messages = compare_edit(&mut revision, &path, &changed, false);
            assert_eq!(messages.0.len(), 2);
        }
    }
}

#[test]
fn retained_nested_lock_edges_follow_internal_edits() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let clean = "class L { pub static a: Mutex<i64> = Mutex::new(1); pub static b: Mutex<i64> = Mutex::new(2); } fn before() {} fn take() { lock L::a as x { lock L::b as z { z; } } } fn safe() {} fn work() { lock L::b as y { safe(); } } fn main() { work(); }";
    compare_edit(&mut revision, &path, clean, true);
    let nested = clean.replace("as x {", "as x {\n\n");
    for source in [nested.clone(), nested.replace("before() {", "before() {\n")] {
        compare_edit(&mut revision, &path, &source, true);
        assert_eq!(revision.accepted.as_ref().unwrap().frontend.work.regions, 1);
        let messages = compare_edit(
            &mut revision,
            &path,
            &source.replace("safe();", "take();"),
            false,
        );
        assert_eq!(messages.0.len(), 2);
    }
}

#[test]
fn retained_static_accesses_follow_edits_within_the_owner() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let clean = "import std::collections::Array; class G { pub static data: Array<i64> = [1]; } fn safe() {} fn risk() { println(G::data.len()); } fn work() { safe(); } fn main() { spawn work(); }";
    compare_edit(&mut revision, &path, clean, true);
    let base = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    let mut current = clean.to_owned();
    for (from, to) in [
        (" println", "\n\n\n println"),
        ("safe() {}", "safe() {\n}"),
        (" println", "    println"),
    ] {
        current = current.replace(from, to);
        compare_edit(&mut revision, &path, &current, true);
        assert!(Rc::ptr_eq(
            &base,
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects
        ));
        let messages = compare_edit(
            &mut revision,
            &path,
            &current.replace("safe();", "risk();"),
            false,
        );
        assert!(format!("{:?}", messages.0).contains("E2402"));
    }
}

#[test]
fn retained_import_annotations_are_body_contributions() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let clean = "import std::collections::Array; fn leaf()->i64 { let a: Array<i64> = [1]; return a.len(); } fn main(){println(leaf());}";
    let unused = clean.replace("let a: Array<i64> = [1]; return a.len();", "return 1;");
    for (text, warnings) in [(clean, 0), (unused.as_str(), 1), (clean, 0)] {
        let messages = compare_edit(&mut revision, &path, text, true);
        assert_eq!(messages.0.len(), warnings);
    }
}

#[test]
fn retained_import_contributions_add_and_remove_readers() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(
        project.0.join("prov.wi"),
        "pub fn foo() -> i64 { return 1; }",
    )
    .unwrap();
    std::fs::write(project.0.join("other.wi"), "pub fn bar() {}").unwrap();
    for n in [16, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}() {{}}\n"))
            .collect::<String>();
        for shared in [false, true] {
            let mut revision = CheckingRevision::default();
            let extra = if shared { "prov::foo();" } else { "" };
            let clean = format!(
                "import prov; import other; fn reader() -> i64 {{ return 1; }} {padding}fn main() {{ {extra} println(reader()); }}"
            );
            let changed = clean.replace("return 1;", "return prov::foo();");
            let mut base = None;
            for (current, used) in [
                (&clean, shared),
                (&changed, true),
                (&clean, shared),
                (&changed, true),
            ] {
                let messages = compare_edit(&mut revision, &path, current, true);
                assert_eq!(messages.0.len(), if used { 1 } else { 2 });
                let state = &revision.accepted.as_ref().unwrap().frontend;
                if let Some(first) = &base {
                    assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
                    assert!(state.work.regions >= 1 && state.work.regions <= 2);
                }
                base = Some(Rc::clone(&state.frontend.db.effects));
            }
        }
    }
}

#[test]
fn retained_receiver_templates_validate_abstractly_before_concrete_instances() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let integer = "println(new Box<i64>().value(1));";
    let boolean = "println(new Box<bool>().value(true));";
    for calls in [
        integer.to_owned(),
        format!("{integer}{boolean}"),
        format!("{boolean}{integer}"),
    ] {
        let mut revision = CheckingRevision::default();
        let mut original = None;
        for (value, ok) in [
            ("x", true),
            ("1", false),
            ("(x)", true),
            ("true", false),
            ("x", true),
        ] {
            let source = format!(
                "class Box<T>{{pub fn value(self,x:T)->T{{return {value};}}}} fn main(){{{calls}}}"
            );
            compare_edit(&mut revision, &path, &source, ok);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            if let Some(first) = &original {
                assert!(Rc::ptr_eq(first, &state.frontend.db.effects));
            }
            original = Some(Rc::clone(&state.frontend.db.effects));
        }
    }
}

#[test]
fn retained_unused_template_validates_and_reactivates_the_latest_body() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut original = None;
    for (expr, body, ok) in [
        ("x", "", true),
        ("1", "", false),
        ("(x)", "", true),
        ("(x)", "println(id(1));", true),
        ("x", "println(id(1));", true),
        ("x", "", true),
        ("true", "", false),
        ("x", "println(id(false));", true),
    ] {
        let source = format!("fn id<T>(x:T)->T{{return {expr};}} fn main(){{{body}}}");
        compare_edit(&mut revision, &path, &source, ok);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &original {
            assert!(Rc::ptr_eq(first, &state.frontend.db.effects), "{source}");
        }
        original = Some(Rc::clone(&state.frontend.db.effects));
    }
}

#[test]
fn retained_inventory_changes_bound_affected_work_and_match_diagnostic_streams() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for n in [16, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{}}\n"))
            .collect::<String>();
        for (frame, before, after) in [
            (
                "fn f(x:i64)->i64{return BODY;} fn main(){println(f(1));}",
                "x",
                "f(x)",
            ),
            ("fn main(){BODY}", "", "let f=|x:i64| x+1;println(f(2));"),
            (
                "fn a(x:i64)->i64{return x;} fn b(x:i64)->i64{return x;} fn main(){let f=BODY;println(f(3));}",
                "a",
                "b",
            ),
            (
                "fn a(x:i64)->i64{return BODY;} fn b(x:i64)->i64{return a(x);} fn main(){println(b(1));}",
                "x",
                "b(x)",
            ),
            (
                "fn worker(){} fn f(x:i64)->i64{BODY return x;} fn main(){spawn worker();}",
                "",
                "while x==0{return 0;}",
            ),
            (
                "class G {pub static a:Mutex<i64> =Mutex::new(1);} fn f(){BODY} fn main(){f();}",
                "",
                "lock G::a as x{x;}",
            ),
            (
                "fn id<T>(v:T)->T{return v;} fn main(){BODY}",
                "println(id(true));",
                "println(id(1));",
            ),
        ] {
            let mut revision = CheckingRevision::default();
            let mut original = None;
            for value in [before, after, before] {
                let source = format!("{padding}{}", frame.replace("BODY", value));
                compare_edit(&mut revision, &path, &source, true);
                let state = &revision.accepted.as_ref().unwrap().frontend;
                if let Some(first) = &original {
                    assert!(
                        Rc::ptr_eq(first, &state.frontend.db.effects),
                        "{frame} {value}"
                    );
                    assert!((1..=5).contains(&state.work.bodies));
                    assert!(state.work.compared <= 40 && state.work.recomputed <= 30);
                }
                original = Some(Rc::clone(&state.frontend.db.effects));
            }
        }
    }
}

#[test]
fn retained_callable_expression_changes_scale_with_readers() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for n in [16, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}() {{}}\n"))
            .collect::<String>();
        for tail in [
            "fn main() { let x = 1; let f = |a: i64| a + x; println(f(3)); }",
            "class Box { pub fn value(self) -> i64 { return 1; } } fn main() { println(new Box().value()); }",
            "fn id<T>(x:T)->T {return x;} fn main(){println(id(1));}",
            "fn id<T>(x:T)->T {return x;} fn main(){println(id<i64>(1));}",
        ] {
            let mut revision = CheckingRevision::default();
            let mut identity = None;
            for value in ["1", "(1)", "(3 + 4)", "2 * (4 + 1)", "1"] {
                let src = format!("{padding}{}", tail.replacen('1', value, 1));
                compare_edit(&mut revision, &path, &src, true);
                let state = &revision.accepted.as_ref().unwrap().frontend;
                if let Some(first) = &identity {
                    assert!(
                        Rc::ptr_eq(first, &state.frontend.db.effects),
                        "{tail} {value}"
                    );
                    assert!((1..=2).contains(&state.work.regions));
                    assert!(state.work.bodies <= 3);
                }
                identity = Some(Rc::clone(&state.frontend.db.effects));
            }
        }
    }
}

#[test]
fn retained_operators_preserve_callable_bindings() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    for value in ["1 > 0", "!(1 >= 2)", "true && (1 == 1)", "false"] {
        let src = format!("fn id<T>(x:T)->T {{return x;}} fn main() {{println(id({value}));}}");
        compare_edit(&mut revision, &path, &src, true);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(first) = &identity {
            assert!(Rc::ptr_eq(first, &state.frontend.db.effects), "{value}");
            assert_eq!(state.work.bodies, 1);
        }
        identity = Some(Rc::clone(&state.frontend.db.effects));
    }
}

#[test]
fn retained_callable_literals_preserve_identity() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for tail in [
        "fn main() { let x = 1; let f = |a: i64| a + x; println(f(3)); }",
        "class Box { pub fn value(self) -> i64 { return 1; } } fn main() { println(new Box().value()); }",
        "fn id<T>(x:T)->T {return x;} fn main(){println(id(1));}",
        "fn id<T>(x:T)->T {return x;} fn main(){println(id<i64>(1));}",
        "fn main() { let x = 3; let f = |a: i64| a + 1; println(f(x)); }",
        "fn main() { let x = 3; let f = |a: i64| a + 1 + x; println(f(x)); }",
        "fn main() { let x = 1; let f = || x; println(f()); }",
        "fn main() { let x = 1; let f = |a: i64| { let g = |b:i64| a + b + x; return g(3); }; println(f(2)); }",
        "class Box { pub fn value(self) -> i64 { return 7; } } fn main() { let x = 1; println(x + new Box().value()); }",
    ] {
        let mut revision = CheckingRevision::default();
        compare_edit(&mut revision, &path, tail, true);
        let db = Rc::clone(
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects,
        );
        for v in ["2", "123", "(1)", "1"] {
            compare_edit(&mut revision, &path, &tail.replacen('1', v, 1), true);
            let state = &revision.accepted.as_ref().unwrap().frontend;
            assert!(Rc::ptr_eq(&db, &state.frontend.db.effects), "{tail} {v}");
            assert_eq!(
                state.work.bodies,
                1 + tail.matches("let f =").count() + tail.matches("let g =").count()
            );
            assert_eq!(state.work.regions, 1);
        }
    }
}

#[test]
fn retained_projection_preserves_callee_allocation_at_a_caller_edit() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for value in ["1", "333", "2"] {
        let src = format!(
            "class Box {{}} fn make() -> Box {{return new Box();}} fn main() {{let x = {value};println(x);make();}}"
        );
        compare_edit(&mut revision, &path, &src, true);
        let accepted = revision.accepted.as_ref().unwrap();
        let selected = accepted
            .effects
            .as_ref()
            .unwrap()
            .1
            .selected("main")
            .unwrap();
        let main = selected
            .functions
            .iter()
            .find(|f| f.name == "main")
            .unwrap();
        assert_ne!(
            main.runtime_effects & willow_abi::RuntimeEffects::MAY_ALLOCATE.bits(),
            0
        );
        assert!(
            serde_json::to_string(&selected.semantic.witnesses)
                .unwrap()
                .contains("object-allocation")
        );
        if value != "1" {
            assert_eq!(accepted.frontend.work.bodies, 1);
        }
    }
}

#[test]
fn retained_contextual_selectors_do_not_hide_independent_functions() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for n in [8, 64, 256] {
        let padding = (0..n)
            .map(|i| format!("fn pad{i}() {{}}\n"))
            .collect::<String>();
        let mut revision = CheckingRevision::default();
        let mut prior = String::new();
        for value in ["1", "222", "(3 + 4)", "3"] {
            let src = format!(
                "{padding}class Box {{ pub fn value(self) -> i64 {{ return {value}; }} }} fn foo()->i64 {{return 5;}} fn main() {{println(new Box().value());}}"
            );
            compare_edit(&mut revision, &path, &src, true);
            let state = revision.accepted.as_ref().unwrap();
            let (_, records) = state.effects.as_ref().unwrap();
            assert_ne!(records.revision(), prior);
            assert_eq!(records.selected("foo").unwrap().functions.len(), 1);
            assert_eq!(records.selected("value").unwrap().functions.len(), 1);
            assert_eq!(records.selected("Box::value").unwrap().functions.len(), 1);
            let caller = records.selected("main").unwrap();
            assert_eq!(caller.functions.len(), 3);
            assert!(
                caller
                    .functions
                    .iter()
                    .any(|f| f.synthetic_kind == crate::qualified_name::SyntheticKind::Dispatch)
            );
            assert!(caller.functions.iter().all(|function| !function.unknown));
            if !prior.is_empty() {
                // A changed panic bound also invalidates the direct caller.
                let affected = if value == "222" { 1 } else { 2 };
                assert_eq!(state.frontend.work.regions, affected);
                assert_eq!(state.frontend.work.bodies, 1);
            }
            prior = records.revision().to_owned();
        }
    }
}

#[test]
fn retained_literal_validation_rejects_type_changes_and_rechecks_templates() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for clean in [
        "class Box { pub fn value(self) -> i64 { return 1; } } fn main() { println(new Box().value()); }",
        "fn id<T>(x:T)->T {return x;} fn main(){ let x:i64 = id(1); println(x);}",
        "fn main() { let x = 1; let f = |a: i64| a + x; println(f(3)); }",
        "fn f<T>(x:T)->i64 {return 1;} fn main(){println(f(5)); println(f(false));}",
    ] {
        let mut revision = CheckingRevision::default();
        compare_edit(&mut revision, &path, clean, true);
        compare_edit(&mut revision, &path, &clean.replacen('1', "true", 1), false);
        compare_edit(&mut revision, &path, clean, true);
    }
}

#[test]
fn retained_provider_class_work_scales_with_bindings() {
    use crate::compiler_db::dependencies::CLASS_INDEX_WORK;
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("prov.wi");
    for classes in [8, 64, 256] {
        let mut source = (0..classes)
            .map(|i| format!("pub class C{i} {{}}\n"))
            .collect::<String>();
        source.push_str("pub fn foo(x:i64) -> i64 { return x; }");
        for readers in [4, 16, 64] {
            let callers = (0..readers)
                .map(|i| format!("fn reader{i}(x:i64) -> i64 {{ return prov::foo(x); }}\n"))
                .collect::<String>();
            let entry = format!("import prov; {callers} fn main() {{}}");
            let mut revision = CheckingRevision::default();
            std::fs::write(&provider, &source).unwrap();
            CLASS_INDEX_WORK.set((0, 0));
            compare_edit(&mut revision, &path, &entry, true);
            assert!(CLASS_INDEX_WORK.get().0 >= classes);
            std::fs::write(&provider, source.replace("return x;", "return x+1;")).unwrap();
            CLASS_INDEX_WORK.set((0, 0));
            let options = CompilerOptions::debug();
            revision
                .check(
                    CompilerSession::new(path.to_str().unwrap(), "", &options, None),
                    &mut Diagnostics::default(),
                )
                .unwrap();
            let state = &revision.accepted.as_ref().unwrap().frontend;
            assert_eq!(state.work.regions, readers + 1);
            assert_eq!(CLASS_INDEX_WORK.get(), (0, readers));
        }
    }
}

#[test]
fn retained_generic_calls_use_authoritative_expansion() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for prior in ["", "println(identity(1));"] {
        let mut revision = CheckingRevision::default();
        for expression in [
            "x",
            "identity<i64>(x)",
            "identity(x)",
            "identity<bool>(x)",
            "x",
        ] {
            let source = format!(
                "fn identity<T>(x:T) -> T {{ return x; }} fn first(x:i64) -> i64 {{ return {expression}; }} fn main() {{ {prior} println(first(1)); }}"
            );
            compare_edit(&mut revision, &path, &source, !expression.contains("bool"));
        }
    }
}

#[test]
fn retained_dependent_warning_uses_candidate_coordinates() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    for body in [
        "return x;",
        "return x + 1;",
        "\n // 日本語\n println(x); return x;\n",
        "return x + 100;",
        "return x;",
    ] {
        let source = format!(
            "fn first(x:i64) -> i64 {{ {body} }} fn reader() -> i64 {{ first(1); return match 3 {{ _ => 1, x if x > 0 => 2 }}; }} fn main() {{ println(reader()); }}"
        );
        let messages = compare_edit(&mut revision, &path, &source, true);
        assert!(format!("{:?}", messages.0).contains("W1201"));
        let frontend = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(old) = &identity {
            assert!(Rc::ptr_eq(old, &frontend.frontend.db.effects));
            assert!(
                frontend.work.regions >= 2,
                "{body}: checked {}",
                frontend.work.regions
            );
        }
        identity = Some(Rc::clone(&frontend.frontend.db.effects));
    }
}

#[test]
fn retained_acquisition_reuses_global_identity_and_reports_both_proofs() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (body, ok) in [
        ("", true),
        ("lock G::a as x{x;}", false),
        ("println(1);", true),
        ("lock G::a as x{x;}", false),
        ("", true),
    ] {
        let source = format!(
            "class G {{pub static a:Mutex<i64> =Mutex::new(1);}} fn f(){{{body}}} fn holder(){{lock G::a as x{{f();}}}} fn main(){{holder();}}"
        );
        let output = compare_edit(&mut revision, &path, &source, ok);
        if !ok {
            assert_eq!(output.0.len(), 2);
        }
    }
}

#[test]
fn retained_lock_call_closes_cycle_and_restores_previous_proof() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    for call in ["safe", "take", "also", "take", "safe"] {
        let source = format!(
            "class L {{ pub static a: Mutex<i64> = Mutex::new(1); }} fn take() {{ lock L::a as x {{ x; }} }} fn safe() {{}} fn also() {{}} fn work() {{ lock L::a as y {{ {call}(); }} }} fn main() {{ work(); }}"
        );
        compare_edit(&mut revision, &path, &source, call != "take");
        let frontend = &revision.accepted.as_ref().unwrap().frontend;
        if let Some(old) = &identity {
            assert!(Rc::ptr_eq(old, &frontend.frontend.db.effects));
            assert_eq!(frontend.work.bodies, 1);
        }
        identity = Some(Rc::clone(&frontend.frontend.db.effects));
    }
}

#[test]
fn retained_task_rewire_updates_sharing_proof_and_rejects_transactionally() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut identity = None;
    for call in ["safe", "risk", "another", "risk", "safe"] {
        let source = format!(
            "import std::collections::Array; class G {{ pub static data: Array<i64> = [1]; }} fn work() {{ {call}(); }} fn safe() {{}} fn another() {{}} fn risk() {{ println(G::data.len()); }} fn main() {{ spawn work(); }}"
        );
        let messages = compare_edit(&mut revision, &path, &source, call != "risk");
        let frontend = &revision.accepted.as_ref().unwrap().frontend;
        if call == "risk" {
            assert!(format!("{:?}", messages.0).contains("E2402"));
        }
        if let Some(old) = &identity {
            assert!(Rc::ptr_eq(old, &frontend.frontend.db.effects));
            assert_eq!(frontend.work.bodies, 1);
        }
        identity = Some(Rc::clone(&frontend.frontend.db.effects));
    }
}

#[test]
fn retained_task_root_and_reachable_static_changes_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let base = "import std::collections::Array; class G { pub static data: Array<i64> = [1]; } fn work() {} fn main() { println(G::data.len()); work(); }";
    let spawned = base.replace("work(); }", "work(); spawn work(); }");
    let safe = spawned.replace("println(G::data.len());", "println(1);");
    let reachable = safe.replace("fn work() {}", "fn work() { println(G::data.len()); }");
    for (source, valid) in [
        (base, true),
        (&spawned, false),
        (base, true),
        (&safe, true),
        (&reachable, false),
        (&safe, true),
        (&safe.replace("spawn work();", ""), true),
    ] {
        std::fs::write(path, source).unwrap();
        let mut actual = Diagnostics::default();
        let mut expected = Diagnostics::default();
        let ok = revision
            .check(CompilerSession::new(path, "", &options, None), &mut actual)
            .is_ok();
        let _bypass = crate::compiler_db::persistent::Bypass::enter();
        assert_eq!(
            CompilerSession::new(path, "", &options, None)
                .check_with_emitter(&mut expected)
                .is_ok(),
            valid,
            "{source}: {:?}",
            expected.0
        );
        assert_eq!(ok, valid, "{source}: {:?}", actual.0);
        assert_eq!(actual.0, expected.0);
        if !valid {
            assert!(format!("{:?}", actual.0).contains("E2402"));
        }
    }
}

#[test]
fn retained_rewired_calls_cut_off_and_track_new_readers() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let mut original = None;
    for (call, first, second) in [
        ("a", "1", "2"),
        ("b", "1", "2"),
        ("b", "1 / 1", "2"),
        ("b", "1 / 1", "2 / 2"),
        ("a", "1 / 1", "2 / 2"),
        ("a", "1", "2 / 2"),
    ] {
        let source = format!(
            "fn a() -> i64 {{ return {first}; }} fn b() -> i64 {{ return {second}; }} fn reader() -> i64 {{ return {call}(); }} fn main() {{ reader(); }}"
        );
        std::fs::write(path, &source).unwrap();
        revision
            .check(
                CompilerSession::new(path, "", &options, None),
                &mut Diagnostics::default(),
            )
            .unwrap();
        let state = revision.accepted.as_ref().unwrap();
        let effects = &state.frontend.frontend.db.effects;
        assert!(
            Rc::ptr_eq(original.get_or_insert_with(|| Rc::clone(effects)), effects),
            "{source}"
        );
        let _guard = revision.symbols.enter();
        let reader = (UnitId::ENTRY, FunctionId::free("reader"));
        assert_eq!(
            state.frontend.callees[&reader],
            vec![(UnitId::ENTRY, FunctionId::free(call))]
        );
        for name in ["a", "b"] {
            assert_eq!(
                state
                    .frontend
                    .callers
                    .get(&(UnitId::ENTRY, FunctionId::free(name)))
                    .is_some_and(|readers| readers.contains(&reader)),
                name == call
            );
        }
        if call == "b" && second == "2" {
            assert_eq!(state.frontend.work.regions, 1);
        }
        let cold = project.frontend(&source);
        assert_eq!(
            effects.effect_capabilities(UnitId::ENTRY, reader.1),
            cold.db.effects.effect_capabilities(UnitId::ENTRY, reader.1)
        );
    }
}

#[test]
fn retained_recursive_projection_preserves_helper_witnesses() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let selected = |revision: &mut CheckingRevision, source: &str| {
        let request = revision.accepted.as_ref().unwrap().request.clone();
        let map = SourceMap::new(path.to_str().unwrap(), source);
        let (_, snapshot) = revision
            .effects(None, &request, &map, "reader", &mut Diagnostics::default())
            .unwrap()
            .unwrap();
        serde_json::to_value((
            snapshot.semantic.compiler_effects,
            snapshot.semantic.witnesses,
        ))
        .unwrap()
    };
    for expr in ["x", "x + 1", "x", "x / 1"] {
        let source = format!(
            "fn left(x:i64) -> i64 {{ if x == 0 {{ return {expr}; }} return right(x); }} fn right(x:i64) -> i64 {{ return left(x); }} fn reader() -> i64 {{ return left(1); }} fn main() {{ reader(); }}"
        );
        compare_edit(&mut revision, &path, &source, true);
        let mut cold = CheckingRevision::default();
        std::fs::write(&path, &source).unwrap();
        cold.check(
            CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None),
            &mut Diagnostics::default(),
        )
        .unwrap();
        let expected = selected(&mut cold, &source);
        assert!(expected.to_string().contains("synchronous-recursion"));
        assert_eq!(selected(&mut revision, &source), expected, "{expr}");
    }
}

#[test]
fn retained_effect_records_replace_only_changed_bodies() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let initial = "fn leaf(x:i64) -> i64 { return x + 1; } fn caller(x:i64) -> i64 { return leaf(x); } fn main() { caller(1); }";
    let mut revision = CheckingRevision::default();
    std::fs::write(path, initial).unwrap();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    let previous = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    for expression in ["x + 2", "x / 1", "x", "x * 2"] {
        let source = initial.replace("x + 1", expression);
        std::fs::write(path, &source).unwrap();
        revision
            .check(
                CompilerSession::new(path, "", &options, None),
                &mut Diagnostics::default(),
            )
            .unwrap();
        let accepted = revision.accepted.as_ref().unwrap();
        assert!(Rc::ptr_eq(
            &previous,
            &accepted.frontend.frontend.db.effects
        ));
        let (_, records) = accepted.effects.as_ref().expect("retained projection");
        let actual = records.selected("main").unwrap();
        let mut cold = CheckingRevision::default();
        cold.check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
        let expected = cold
            .accepted
            .as_ref()
            .unwrap()
            .effects
            .as_ref()
            .unwrap()
            .1
            .selected("main")
            .unwrap();
        let actual: Vec<_> = actual
            .functions
            .iter()
            .map(|f| (&f.name, f.runtime_effects, &f.callees, f.unknown))
            .collect();
        let expected: Vec<_> = expected
            .functions
            .iter()
            .map(|f| (&f.name, f.runtime_effects, &f.callees, f.unknown))
            .collect();
        assert_eq!(actual, expected, "{expression}");
    }
}

#[test]
fn retained_edits_replace_selector_blockers_and_bound_storage() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let mut initial = None;
    for i in 0..25 {
        let name = if i % 2 == 0 { "local" } else { "leaf" };
        let text = format!(
            "fn leaf() -> i64 {{ return 1; }} fn user() -> i64 {{ let {name} = {i}; return {name}; }} fn main() {{ user(); }}"
        );
        std::fs::write(path, text).unwrap();
        revision
            .check(
                CompilerSession::new(path, "", &options, None),
                &mut Diagnostics::default(),
            )
            .unwrap();
        let accepted = revision.accepted.as_ref().unwrap();
        let frontend = &accepted.frontend;
        let db = &frontend.frontend.db.effects;
        assert!(Rc::ptr_eq(initial.get_or_insert_with(|| Rc::clone(db)), db));
        assert_eq!(frontend.changed_bodies.len(), usize::from(i != 0));
        assert_eq!(frontend.boundaries.len(), usize::from(i != 0));
        let (_, records) = accepted.effects.as_ref().unwrap();
        assert_eq!(records.selected("leaf").is_ok(), i % 2 == 0);
        assert!(records.selected("user").is_ok());
    }
}

#[test]
fn retained_request_checks_freshness_and_preserves_failed_candidate_diagnostics() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let initial = "fn leaf() -> i64 { return 1; } fn main() { leaf(); }";
    std::fs::write(path, initial).unwrap();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    let accepted = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    for source in [
        initial.to_owned(),
        initial.replace("return 1;", "return 222;"),
        initial.to_owned(),
    ] {
        std::fs::write(path, source).unwrap();
        let mut diagnostics = Diagnostics::default();
        revision
            .check(
                CompilerSession::new(path, "", &options, None),
                &mut diagnostics,
            )
            .unwrap();
        assert!(diagnostics.0.is_empty());
        assert!(Rc::ptr_eq(
            &accepted,
            &revision
                .accepted
                .as_ref()
                .unwrap()
                .frontend
                .frontend
                .db
                .effects
        ));
    }
    let bad = initial.replace("return 1;", "return true;");
    std::fs::write(path, bad).unwrap();
    let mut actual = Diagnostics::default();
    assert!(
        revision
            .check(CompilerSession::new(path, "", &options, None), &mut actual)
            .is_err()
    );
    let mut expected = Diagnostics::default();
    assert!(
        CompilerSession::new(path, "", &options, None)
            .check_with_emitter(&mut expected)
            .is_err()
    );
    assert_eq!(actual.0, expected.0);
    assert!(Rc::ptr_eq(
        &accepted,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
    std::fs::write(path, initial).unwrap();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    assert!(Rc::ptr_eq(
        &accepted,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
}

#[test]
fn retained_module_edit_replays_unaffected_warnings_and_invalidates_missing_imports() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let first = project.0.join("first.wi");
    let unused = project.0.join("unused.wi");
    std::fs::write(
        &path,
        "import first; import unused; fn main() { first::value(); }",
    )
    .unwrap();
    std::fs::write(&first, "pub fn value() -> i64 { return 1; }").unwrap();
    std::fs::write(&unused, "pub fn unused() {}").unwrap();
    let path = path.to_str().unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    let mut initial = Diagnostics::default();
    revision
        .check(CompilerSession::new(path, "", &options, None), &mut initial)
        .unwrap();
    assert!(!initial.0.is_empty());
    let accepted = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    std::fs::write(&first, "pub fn value() -> i64 { return 222; }").unwrap();
    let mut edited = Diagnostics::default();
    revision
        .check(CompilerSession::new(path, "", &options, None), &mut edited)
        .unwrap();
    assert_eq!(initial.0, edited.0);
    assert!(Rc::ptr_eq(
        &accepted,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
    std::fs::remove_file(&unused).unwrap();
    let mut actual = Diagnostics::default();
    assert!(
        revision
            .check(CompilerSession::new(path, "", &options, None), &mut actual)
            .is_err()
    );
    let mut expected = Diagnostics::default();
    assert!(
        CompilerSession::new(path, "", &options, None)
            .check_with_emitter(&mut expected)
            .is_err()
    );
    assert_eq!(actual.0, expected.0);
}

#[test]
fn retained_request_propagates_changed_exported_summary() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let module = project.0.join("provider.wi");
    std::fs::write(&path,"import provider; fn caller(x:i64) -> i64 { return provider::value(x); } fn main() { caller(1); }").unwrap();
    std::fs::write(&module, "pub fn value(x:i64) -> i64 { return x + 1; }").unwrap();
    let options = CompilerOptions::debug();
    let path = path.to_str().unwrap();
    let mut revision = CheckingRevision::default();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    let accepted = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    std::fs::write(&module, "pub fn value(x:i64) -> i64 { return x / 1; }").unwrap();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    assert!(Rc::ptr_eq(
        &accepted,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
    let mut cold = CheckingRevision::default();
    cold.check(
        CompilerSession::new(path, "", &options, None),
        &mut Diagnostics::default(),
    )
    .unwrap();
    let old = revision.accepted.as_ref().unwrap();
    let expected = cold.accepted.as_ref().unwrap();
    let _symbols = revision.symbols.enter();
    for name in ["caller", "main"] {
        let id = FunctionId::free(name);
        let actual = old
            .frontend
            .frontend
            .db
            .effects
            .effect_capabilities(UnitId::ENTRY, id);
        let expected = {
            let _symbols = cold.symbols.enter();
            expected
                .frontend
                .frontend
                .db
                .effects
                .effect_capabilities(UnitId::ENTRY, FunctionId::free(name))
        };
        assert_eq!(actual, expected, "{name}");
    }
}

#[test]
fn retained_wait_boundary_change_preserves_new_global_diagnostic_and_old_revision() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let path = path.to_str().unwrap();
    let source = "fn helper() { let a = 1 + 1; } fn main() { helper(); let c = Channel<i64>::new(); c.recv(); }";
    std::fs::write(path, source).unwrap();
    let options = CompilerOptions::debug();
    let mut revision = CheckingRevision::default();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    let accepted = Rc::clone(
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects,
    );
    std::fs::write(path, source.replace("1 + 1", "1")).unwrap();
    let mut actual = Diagnostics::default();
    assert!(
        revision
            .check(CompilerSession::new(path, "", &options, None), &mut actual)
            .is_err()
    );
    let mut expected = Diagnostics::default();
    assert!(
        CompilerSession::new(path, "", &options, None)
            .check_with_emitter(&mut expected)
            .is_err()
    );
    assert_eq!(actual.0, expected.0);
    assert!(
        actual
            .0
            .iter()
            .any(|diagnostic| diagnostic["code"] == "E2607")
    );
    assert!(Rc::ptr_eq(
        &accepted,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
    std::fs::write(path, source).unwrap();
    revision
        .check(
            CompilerSession::new(path, "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
    assert!(Rc::ptr_eq(
        &accepted,
        &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects
    ));
}

#[test]
fn array_method_effects_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let frame = "import std::collections::Array;class G{pub c:i64;pub fn leaf(self)->i64{BODY} pub fn cost(self)->i64{return self.leaf();}} fn read(a:Array<G>)->i64{return a[0].cost();} fn main(){let g=new G(1);g.c=2;}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("return self.c;", true),
        ("self.c=3;return self.c;", false),
        ("return 4;", true),
        ("self.c=5;return 5;", false),
        ("return self.c;", true),
    ] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn array_source_and_concrete_readers_keep_independent_obligations() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for instantiated in [false, true] {
        let mut revision = CheckingRevision::default();
        let call = if instantiated {
            "generic([new G(1)],1);"
        } else {
            ""
        };
        for (body, valid) in [
            ("return self.n;", true),
            ("self.n=2;return self.n;", false),
            ("self.n=2;return self.n;", false),
            ("return 3;", true),
            ("self.n=4;return self.n;", false),
            ("return self.n;", true),
        ] {
            let source = "import std::collections::Array;class G{pub n:i64;pub fn read(self)->i64{BODY}}fn generic<T>(a:Array<G>,x:T)->i64{return a[0].read();}fn concrete(a:Array<G>)->i64{return a[0].read();}fn main(){CALL}"
                .replace("BODY", body).replace("CALL", call);
            compare_edit(&mut revision, &path, &source, valid);
        }
    }
}

#[test]
fn array_interface_dispatch_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    for default in [false, true] {
        let frame = if default {
            "import std::collections::Array;interface R{fn dirty(&mut self)->i64;fn read(self)->i64{BODY}} class A implements R{pub n:i64;pub fn dirty(&mut self)->i64{self.n=2;2}} fn total(a:Array<R>)->i64{a[0].read()} fn main(){}"
        } else {
            "import std::collections::Array;interface R{fn read(self)->i64;} class A implements R{pub n:i64;pub fn read(self)->i64{BODY}} fn total(a:Array<R>)->i64{a[0].read()} fn main(){}"
        };
        let mut revision = CheckingRevision::default();
        let write = if default {
            "self.dirty()"
        } else {
            "self.n=2;2"
        };
        for (body, valid) in [
            ("1", true),
            ("let a=[1];a.push(2);1", true),
            (write, false),
            ("2", true),
        ] {
            compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
        }
    }
}

#[test]
fn array_interface_dispatch_new_module_implementation_invalidates_readers() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    std::fs::write(
        project.0.join("api.wi"),
        "pub interface R {fn read(self)->i64;}",
    )
    .unwrap();
    std::fs::write(
        project.0.join("reader.wi"),
        "import std::collections::Array;import api::R;pub fn total(a:Array<R>)->i64{a[0].read()}",
    )
    .unwrap();
    let provider = project.0.join("provider.wi");
    let source = "import reader;import provider;fn main(){}";
    let mut revision = CheckingRevision::default();
    let reader = "pub class Good implements R {pub fn read(self)->i64 {3}}";
    for (body, valid) in [
        ("", true),
        (reader, true),
        (
            "pub class Bad implements R {pub n:i64;pub fn read(self)->i64 {self.n=2;2}}",
            false,
        ),
        (reader, true),
        ("", true),
    ] {
        std::fs::write(&provider, format!("import api::R;{body}")).unwrap();
        compare_edit(&mut revision, &path, source, valid);
    }
}

#[test]
fn array_aggregate_summaries_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let frame = "import std::collections::Array;enum P{Blob(Array<i64>)}fn read(p:P)->i64{match p {P::Blob(xs)=>{BODY}};0} fn total(a:Array<P>)->i64 {read(a[0])} fn main(){}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("println(xs.len());", true),
        ("xs.push(2);", false),
        ("println(xs.len());", true),
    ] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn lexical_callback_rebinding_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let frame = "import std::collections::Array;class V{pub row:Array<i64>;}class W{pub x:V;}fn test(a:Array<i64>){let mut w=new W(new V([0]));let f=|p:&mut W|{BODY};w.x.row=a;f(&mut w);}fn main(){}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("println(p.x.row[0]);", true),
        ("p=new W(new V(a));", false),
        ("println(p.x.row[0]);", true),
    ] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn getter_summary_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let frame = "import std::collections::Array;class V{pub row:Array<i64>;pub alt:Array<i64>;}fn get(s:V)->Array<i64>{let z=new V([0],[0]);BODY return z.row;}fn relay(s:V)->Array<i64>{let z=new V([0],[0]);z.row=get(s);return z.row;}fn test(a:Array<i64>){relay(new V(a,[0]))[0]=1;}fn main(){}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("z.row=s.alt;", true),
        ("z.row=s.row;", false),
        ("z.row=[s.row[0]];", true),
        ("z.row=s.row;", false),
        ("z.row=s.alt;", true),
    ] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn inferred_array_signatures_match_cold_after_evidence_edits() {
    use crate::compiler_db::normalize::normalize_std_collection_program;
    use crate::parser::ast::{Item, Program};

    fn signature(program: &Program) -> (Vec<crate::parser::ast::Type>, crate::parser::ast::Type) {
        let normalized = normalize_std_collection_program(program);
        normalized
            .items
            .iter()
            .find_map(|item| match item {
                Item::Function(f) if f.name == "test" => Some((
                    f.params.iter().map(|p| p.ty.clone()).collect(),
                    f.return_type.clone(),
                )),
                _ => None,
            })
            .unwrap()
    }
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let check = |revision: &mut CheckingRevision, source: &str, code: Option<&str>| {
        let diagnostics = compare_edit(revision, &path, source, code.is_none());
        if let Some(code) = code {
            let error = diagnostics
                .0
                .iter()
                .find(|d| d["code"] == code)
                .unwrap_or_else(|| panic!("{source}: {:?}", diagnostics.0));
            if code == "E0201" {
                let position = error["labels"][0]["span"]["start"].as_u64().unwrap() as usize;
                assert!(
                    position >= source.rfind("test(").unwrap(),
                    "{source}: {error}"
                );
            }
        } else {
            let _symbols = revision.symbols.enter();
            let actual = revision.accepted.as_ref().unwrap().frontend.sources[&UnitId::ENTRY]
                .retained_shell(FunctionId::free("test"))
                .unwrap();
            let _bypass = crate::compiler_db::persistent::Bypass::enter();
            let cold = super::super::tests::parse(source);
            assert_eq!(signature(&actual), signature(&cold), "{source}");
        }
    };
    for decl in [
        "fn test(a:Array){println(a.len());}",
        "fn test(a:Array)->Array{a}",
        "fn inner(a:Array)->Array{a}fn test(a:Array)->Array{inner(a)}",
    ] {
        let mut revision = CheckingRevision::default();
        for (calls, code) in [
            ("", Some("E1001")),
            ("test([1]);", None),
            (r#"test(["a"]);"#, None),
            ("test([]);", Some("E1001")),
            ("test([true]);", None),
            ("", Some("E1001")),
            ("test([1]);test([false]);", Some("E0201")),
            ("test([false]);test([1]);", Some("E0201")),
            ("test([2]);", None),
            ("test([2]);", None),
            ("test([2]);println(1);", None),
        ] {
            check(
                &mut revision,
                &format!("import std::collections::Array;{decl}fn main(){{{calls}}}"),
                code,
            );
        }
    }
    let mut revision = CheckingRevision::default();
    for (body, code) in [
        ("let fs=[test];fs[0]([1]);", None),
        ("let fs=[test];for f in fs{f([true]);}", None),
        ("let (f,n)=(test,1);", Some("E1001")),
        ("let (f,n)=(test,1);f([1]);", None),
        ("let f:Option<fn(Array<bool>)>=Some(test);", None),
        ("let fs=[test];fs.push(other);", None),
        ("let fs:[fn(Array<i64>);1]=[test];", None),
        ("let fs:[fn(Array<bool>);1]=[test];", None),
        ("let fs:[fn(Array<bool>);2]=[test];", Some("E0201")),
        ("let fs=[test];let gs=fs.freeze();gs[0]([1]);", None),
        ("let fs=[test];let gs=fs.freeze();", Some("E1001")),
        (
            "let fs=[test];let gs=fs.freeze();for g in gs{g([true]);}",
            None,
        ),
        (
            "let m=Map::new();m.insert(1,test);let fm=m.freeze();let f=fm.get(1).unwrap();f([1]);",
            None,
        ),
        (
            "let m=Map::new();m.insert(1,test);let a=[m];let g=a[0].get(1).unwrap();g([1]);",
            None,
        ),
        (
            "let m=Map::new();m.insert(1,test);let a=[m];let g=a[0].get(1).unwrap();",
            Some("E1001"),
        ),
        (
            "let m=Map::new();m.insert(1,test);let n=Map::new();n.insert(2,m);let g=n.get(2).unwrap().get(1).unwrap();g([true]);",
            None,
        ),
        ("let fs=[other];fs.push(test);", None),
        ("let fs=[test];", Some("E1001")),
        ("let fs=[test];fs[0]([1]);", None),
    ] {
        check(
            &mut revision,
            &format!(
                "import std::collections::Map;import std::collections::Array;fn test(xs:Array){{println(xs.len());}}fn other(xs:Array<i64>){{}}fn main(){{{body}}}"
            ),
            code,
        );
    }
    let mut revision = CheckingRevision::default();
    // Only the call through the closure alias constrains the empty result.
    // Removing that evidence must restore the original signature diagnostic.
    for (argument, code) in [
        ("[1]", Some("E1001")),
        ("test()", None),
        ("[1]", Some("E1001")),
        ("test()", None),
    ] {
        check(
            &mut revision,
            &format!(
                "import std::collections::Array;fn test()->Array{{[]}}fn main(){{let f=|a:Array<i64>|a.len();let g=f;println(g({argument}));}}"
            ),
            code,
        );
    }
    let mut revision = CheckingRevision::default();
    for (binding, ty, call) in [
        ("Array", "Array", "println(test([11])[0]+1);"),
        ("Array", "Array", "println(test([12])[0]+1);"),
        ("Array", "Array", r#"println(test(["a"])[0].len());"#),
        ("Array as Rows", "Rows", "println(!test([true])[0]);"),
        ("Array", "Array<i64>", "println(test([1])[0]+1);"),
        ("Array", "Array<i64>", "println(test([2])[0]+2);"),
    ] {
        check(
            &mut revision,
            &format!(
                "import std::collections::{binding};fn test(a:{ty})->{ty}{{a}}fn main(){{{call}}}"
            ),
            None,
        );
    }
}

#[test]
fn constructor_storage_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "import std::collections::Array;class Global{pub static mut rows:Array<Array<i64>>=[[0]];}class W{pub x:Array<Array<i64>>;pub init(self){self.x=VALUE;}}fn test(a:Array<i64>){let w=new W();w.x[0]=a;Global::rows[0][0]=42;}fn main(){}";
    for (value, valid) in [("[[1]]", true), ("Global::rows", false), ("[[2]]", true)] {
        compare_edit(&mut revision, &path, &frame.replace("VALUE", value), valid);
    }
}

#[test]
fn call_storage_ordered_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let pair = "import std::collections::Array;class V{pub row:Array<i64>;}class W{pub x:V;}fn set(w:&mut W,b:&mut W){let v=new V([0]);w.x=v;b.x=v;}";
    let caller = "fn test(a:Array<i64>){let mut w=new W(new V([0]));let mut b=new W(new V([0]));let mut c=new W(new V([0]));let mut d=new W(new V([0]));both(&mut w,&mut b,&mut c,&mut d);b.x.row=a;c.x.row[0]=42;}fn main(){}";
    for (body, ok) in [
        (
            "set(&mut w,&mut b);set(&mut w,&mut d);let v=w.x;c.x=v;",
            true,
        ),
        (
            "set(&mut w,&mut b);let v=w.x;set(&mut w,&mut d);c.x=v;",
            false,
        ),
        (
            "set(&mut w,&mut b);set(&mut w,&mut d);let v=w.x;c.x=v;",
            true,
        ),
    ] {
        compare_edit(
            &mut revision,
            &path,
            &format!("{pair}fn both(w:&mut W,b:&mut W,c:&mut W,d:&mut W){{{body}}}{caller}"),
            ok,
        );
    }
    for (target, ok) in [("own", true), ("old", false), ("own", true)] {
        let src = format!(
            "{pair}class G{{pub static mut x:V=new V([0]);}}fn old()->V{{G::x}}fn own()->V{{new V([0])}}fn bind(a:&Array<i64>,f:fn()->V){{let v=f();v.row=a;}}fn main(){{let a=[1];bind(&a,{target});}}"
        );
        compare_edit(&mut revision, &path, &src, ok);
    }
    for cb in [
        "|l:W,r:W|cmp(&mut w,&mut b)",
        "|left:W,right:W|{let l=w;let r=b;BODY return false;}",
    ] {
        for (body, ok) in [("let x=l;", true), ("l.x=r.x;", false), ("let x=l;", true)] {
            let source=format!("{pair}fn cmp(l:&mut W,r:&mut W)->bool{{BODY return false;}}fn test(a:Array<i64>){{let mut w=new W(new V([0]));let mut b=new W(new V([0]));let m=[w,b];let mut selected:fn(W,W)->bool={cb};m.sort_by(&mut selected);w.x.row=a;b.x.row[0]=42;}}fn main(){{}}").replace("BODY",body);
            compare_edit(&mut revision, &path, &source, ok);
        }
    }
    for (body, ok) in [("[[i]]", true), ("saved", false), ("[[i]]", true)] {
        let source = format!(
            "import std::collections::Array;fn test(a:Array<i64>){{let saved=[[0]];let f=|i:i64|{body};let g=|i:i64|match true{{true=>f(i),false=>f(i)}};let m=g(1);let n=g(1);m[0]=a;n[0][0]=42;}}fn main(){{}}"
        );
        compare_edit(&mut revision, &path, &source, ok);
    }
    for (ty, arg, ok) in [
        ("i64", "make()", true),
        ("bool", "make()", true),
        ("bool", "[true]", false),
        ("i64", "make()", true),
    ] {
        let source = format!(
            "import std::collections::Array;fn make()->Array{{[]}}fn main(){{let f:fn(Array<{ty}>)->i64=|v|v.len();let g=f;println(g({arg}));}}"
        );
        compare_edit(&mut revision, &path, &source, ok);
    }
}

#[test]
fn call_storage_imported_order_matches_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("model.wi");
    let mut revision = CheckingRevision::default();
    let main = "import std::collections::Array;import model::V;import model::W;import model::both;fn test(a:Array<i64>){let mut w=new W(new V([0]));let mut b=new W(new V([0]));let mut c=new W(new V([0]));let mut d=new W(new V([0]));both(&mut w,&mut b,&mut c,&mut d);b.x.row=a;c.x.row[0]=42;}fn main(){}";
    for (body, ok) in [
        ("set(&mut w,&mut d);let v=w.x;", true),
        ("let v=w.x;set(&mut w,&mut d);", false),
        ("set(&mut w,&mut d);let v=w.x;", true),
    ] {
        std::fs::write(&provider,format!("import std::collections::Array;pub class V{{pub row:Array<i64>;}}pub class W{{pub x:V;}}fn set(w:&mut W,b:&mut W){{let v=new V([0]);w.x=v;b.x=v;}}pub fn both(w:&mut W,b:&mut W,c:&mut W,d:&mut W){{set(&mut w,&mut b);{body}c.x=v;}}")).unwrap();
        compare_edit(&mut revision, &path, main, ok);
    }
}

#[test]
fn call_storage_imported_callback_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("model.wi");
    let mut revision = CheckingRevision::default();
    let main = "import std::collections::Array;import model::V;import model::W;import model::cmp;fn test(a:Array<i64>){let mut w=new W(new V([0]));let mut b=new W(new V([0]));let m=[w,b];let f:fn(W,W)->bool=|l:W,r:W|cmp(&mut w,&mut b);let mut g:fn(W,W)->bool=f;m.sort_by(&mut g);w.x.row=a;b.x.row[0]=42;}fn main(){}";
    for (body, ok) in [
        ("let x=l;", true),
        ("l.x=r.x;", false),
        ("l.x=r.x;", false),
        ("let x=r;", true),
    ] {
        std::fs::write(&provider,format!("import std::collections::Array;pub class V{{pub row:Array<i64>;}}pub class W{{pub x:V;}}pub fn cmp(l:&mut W,r:&mut W)->bool{{{body}return false;}}")).unwrap();
        compare_edit(&mut revision, &path, main, ok);
        compare_edit(&mut CheckingRevision::default(), &path, main, ok);
    }
}

#[test]
fn call_storage_control_and_callable_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    // Every edit touches one statement or declaration of a program with
    // about ten bodies, so retained checking must re-evaluate only the
    // edited body and its few dependents. Resubmitting the accepted source
    // must keep the accepted effect database; a rejected
    // edit in between makes the next submission a real change again.
    let mut last: Option<(String, Rc<crate::compiler_db::effects::EffectQueries>)> = None;
    let mut observe = |revision: &CheckingRevision, src: &str, ok: bool| {
        if !ok {
            last = None;
            return;
        }
        let state = &revision
            .accepted
            .as_ref()
            .expect("initial good edit")
            .frontend;
        let work = &state.work;
        let effects = &state.frontend.db.effects;
        // A retained enclosing function checks its lexical callback bodies
        // too. These fixtures use only zero-argument `||` lambdas; count them
        // separately from the unchanged bound on named owners. For example,
        // repairing `run` and its caller with two callbacks needs four bodies.
        let lexical_bodies = src.matches("||").count();
        assert!(
            work.bodies <= 3 + lexical_bodies
                && work.compared <= 8 + lexical_bodies
                && work.recomputed <= 3,
            "bodies={} compared={} recomputed={} for {src}",
            work.bodies,
            work.compared,
            work.recomputed
        );
        if let Some((previous, first)) = &last
            && previous == src
        {
            assert!(Rc::ptr_eq(first, effects), "reuse for {src}");
        }
        last = Some((src.to_owned(), Rc::clone(effects)));
    };
    let defs = "import std::collections::Array;class V{pub row:Array<i64>;}class W{pub x:V;}fn none(w:&mut W,b:&mut W){}fn set(w:&mut W,b:&mut W){w.x=b.x;}";
    let before = "fn test(a:&Array<i64>,out:&mut W,cond:bool){let mut w=new W(new V([0]));let mut b=new W(new V([0]));let mut x=new V([0]);";
    for (decl, body, good, bad) in [
        (
            "",
            "let ch=Channel<i64>::new();defer select{let v=ch.recv()=>{}default=>{w.x.row[0]=42;}};w.x.row=EDIT;",
            "[0]",
            "a",
        ),
        (
            "",
            "defer {out.x=x;}x.row=a;EDIT",
            "x.row=[0];if cond{return;}",
            "if cond{return;}x.row=[0];",
        ),
        (
            "",
            "for i in 0..2{if i==1{x.row=a;}else{EDIT}}",
            "w.x=x;",
            "out.x=x;",
        ),
        (
            "class G{pub static mut x:V=new V([0]);}",
            "EDIT=x;x.row=a;",
            "w.x",
            "G::x",
        ),
        (
            "",
            "let fs=[none];fs.push(EDIT);fs[1](&mut w,&mut b);b.x.row=a;w.x.row[0]=42;",
            "none",
            "set",
        ),
        (
            "fn pick()->fn(&mut W,&mut W)->void{EDIT}",
            "let f=cond ? none : pick();f(&mut w,&mut b);b.x.row=a;w.x.row[0]=42;",
            "none",
            "set",
        ),
        (
            "fn run(f:&mut fn()->void,g:&mut fn()->void){EDIT}",
            "let mut f=||{w.x.row[0]=42;};let mut g=||{w.x=b.x;};b.x.row=a;run(&mut f,&mut g);",
            "f();g();",
            "f();g();f();",
        ),
        (
            "",
            "w.x.row=a;let mut f=||{let mut g=||{w.x.row[0]=42;};EDIT};f();",
            "",
            "g();",
        ),
        (
            "fn run(w:&mut W,b:&mut W){if true{none(&mut w,&mut b);return;}else{EDIT(&mut w,&mut b);}}",
            "run(&mut w,&mut b);b.x.row=a;w.x.row[0]=42;",
            "none",
            "set",
        ),
        ("", "if cond{out.x=x;}EDIT", "else{x.row=a;}", "x.row=a;"),
    ] {
        for (edit, ok) in [(good, true), (bad, false), (good, true), (good, true)] {
            let src = format!("{defs}{decl}{before}{body}}}fn main(){{}}").replace("EDIT", edit);
            compare_edit(&mut revision, &path, &src, ok);
            observe(&revision, &src, ok);
        }
    }
    for (defs, expr) in [
        ("", "let (i,j)=([EDIT],true);take(i);"),
        (
            "fn opt<T>(x:T)->Option<T>{Some(x)}",
            "take([opt([EDIT]).unwrap()[0]]);",
        ),
        (
            "class Box<T>{pub x:T;}",
            "let mut x=new Box(EDIT);take([x.x]);",
        ),
        (
            "enum E<T>{X(T)}",
            "let m=E::X(EDIT);match m{E::X(v)=>{take([v]);}};",
        ),
    ] {
        for (edit, ok) in [("1", true), ("false", true), ("false", true), ("1", true)] {
            let src = format!(
                "import std::collections::Array;{defs}fn take(a:Array){{}}fn main(){{{expr}}}"
            )
            .replace("EDIT", edit);
            compare_edit(&mut revision, &path, &src, ok);
            observe(&revision, &src, ok);
        }
    }
    for (calls, ok) in [
        ("test([1]);test([false]);", false),
        ("test([false]);test([1]);", false),
        ("let i:i32=1;test([1]);test([i]);", true),
        ("let i:i32=1;test([i]);test([1]);", true),
        ("let i:i8=1;test([300]);test([i]);", false),
        ("let i:i32=1;test([1]);test([i]);", true),
    ] {
        let src =
            format!("import std::collections::Array;fn test(a:Array){{}}fn main(){{{calls}}}");
        compare_edit(&mut revision, &path, &src, ok);
        observe(&revision, &src, ok);
    }
}

#[test]
fn inferred_array_binding_priority_and_callable_edits_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for body in [
        "let mut f=test;f([1]);",
        "let n=1;let x:i32=1;test([n]);test([x]);",
        "let n=1;let x:i32=1;test([x]);test([n]);",
        "let a=[1];let x:i32=1;test([a[0]]);test([x]);",
        "let a=[1];let x:i32=1;test([x]);test([a[0]]);",
        "let f:fn(Array<i32>)=true?test:test;f([1]);",
        "let mut f=test;f([true]);",
        "let mut f=test;f([1]);",
    ] {
        let src = format!(
            "import std::collections::Array;fn test(xs:Array){{println(xs.len());}}fn main(){{{body}}}"
        );
        let valid = !body.contains("let x:");
        let ds = compare_edit(&mut revision, &path, &src, valid);
        if !valid {
            let error = ds.0.iter().find(|d| d["code"] == "E0201").unwrap();
            let pos = error["labels"][0]["span"]["start"].as_u64().unwrap() as usize;
            assert!(pos >= src.rfind("test(").unwrap(), "{src}: {error}");
        }
    }
}

#[test]
fn call_storage_retained_same_length_ports_and_captures() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let frame = "import std::collections::Array;class V{pub row:Array<i64>;}class Pair{pub x:V;pub y:V;}fn make(flag:bool)->Pair{let x=new V([1]);let y=new V([2]);return new Pair(x,flag?TARGET:y);}fn test(a:Array<i64>,flag:bool){let p=make(flag);let x=p.x;let y=p.y;x.row=a;let f=||{CAPTURE.row[0]=3;};f();}fn main(){}";
    for (target, capture, valid) in [
        ("y", "y", true),
        ("y", "y", true),
        ("x", "y", false),
        ("y", "y", true),
        ("y", "x", false),
        ("y", "y", true),
    ] {
        let source = frame.replace("TARGET", target).replace("CAPTURE", capture);
        let diagnostics = compare_edit(&mut revision, &path, &source, valid);
        if !valid {
            assert!(diagnostics.0.iter().any(|d| d["code"] == "E0301"));
        }
    }
}

#[test]
fn retained_argument_wait_edits_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (flag, condition, ok) in [
        ("false", "wait", true),
        ("true", "wait", false),
        ("false", "!wait", false),
        ("false", "wait", true),
        ("unknown", "wait", false),
        ("false", "wait", true),
    ] {
        let source = format!(
            "fn helper(c:BlockingCell<i64>,wait:bool) {{ if {condition} {{ c.get(); }} }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ helper(c,{flag}); }} }} fn main() {{}}"
        );
        compare_edit(&mut revision, &path, &source, ok);
    }
}

#[test]
fn retained_argument_wait_import_discovery_matches_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let worker = project.0.join("worker.wi");
    let mut revision = CheckingRevision::default();
    for (body, flag, ok) in [
        ("if wait { c.get(); }", "false", true),
        ("c.get();", "false", false),
        ("if wait { c.get(); }", "false", true),
        ("if wait { c.get(); }", "true", false),
    ] {
        std::fs::write(&worker,format!("pub fn locked(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ f(c,{flag}); }} }}")).unwrap();
        let source = format!(
            "import worker; fn helper(c:BlockingCell<i64>,wait:bool) {{ {body} }} fn outer(c:BlockingCell<i64>) {{ worker::locked(helper,c); }} fn main() {{}}"
        );
        compare_edit(&mut revision, &path, &source, ok);
    }
}

#[test]
fn retained_argument_wait_empty_and_removed_suppliers_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for imported in [false, true] {
        let locked = "pub fn locked(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>) { let m=Mutex::new(0); lock m as x { f(c,false); } }";
        std::fs::write(project.0.join("worker.wi"), locked).unwrap();
        let prefix = if imported { "import worker;" } else { locked };
        let callee = if imported { "worker::locked" } else { "locked" };
        for (body, supplier, valid) in [
            ("", false, false),
            ("", true, true),
            ("c.get();", true, false),
            ("", true, true),
            ("", false, false),
            ("", true, true),
        ] {
            let use_value = if supplier {
                format!("{callee}(helper,c);")
            } else {
                String::new()
            };
            let source = format!(
                "{prefix} fn helper(c:BlockingCell<i64>,wait:bool) {{ {body} }} fn outer(c:BlockingCell<i64>) {{ {use_value} }} fn main() {{}}"
            );
            compare_edit(&mut revision, &path, &source, valid);
        }
    }
}

#[test]
fn retained_argument_wait_generic_locations_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (prefix, flag, valid) in [
        ("", "false", true),
        ("let n=1;", "true", false),
        ("let n=123;", "true", false),
        ("", "false", true),
    ] {
        let source = format!(
            "fn prefix() {{ {prefix} }} fn helper<T>(value:T,c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ helper(1,c,{flag}); }} }} fn main() {{}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
    }
}

#[test]
fn retained_argument_wait_returned_capture_edits_match_cold() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (condition, valid) in [("wait", true), ("!wait", false), ("wait", true)] {
        let source = format!(
            "fn make(wait:bool)->fn(BlockingCell<i64>) {{ return |c:BlockingCell<i64>| {{ if {condition} {{ c.get(); }} }}; }} fn outer(c:BlockingCell<i64>) {{ let f=make(false); let m=Mutex::new(0); lock m as x {{ f(c); }} }} fn main() {{}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
    }
}

#[test]
fn interface_return_provenance_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let frame = "import std::collections::Array;interface R{fn read(self)->Array<i64>;}class C implements R{pub row:Array<i64>;pub fn read(self)->Array<i64>{BODY}}fn test(r:R){r.read()[0]=9;}fn main(){}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [("[7]", true), ("self.row", false), ("[8]", true)] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn closure_capability_demand_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let frame = "import std::collections::Array;fn use_it(){let f=|x:Array<i64>|{BODY};f([1]);}fn main(){use_it();}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("x", true),
        ("x[0]=2;x", false),
        ("[x][0]", true),
        ("x.push(2);x", false),
        ("x", true),
    ] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
    }
}

#[test]
fn independent_callable_export_retained_edits_match_cold_checks() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for (binding, body, valid) in [
        ("let k=7;", "if x<0{yield();}x+k", true),
        ("let mut k=7;", "k=k+1;x+k", false),
        ("let k=8;", "x+k", true),
    ] {
        let source = format!(
            "fn apply(f:fn(i64)->i64,x:i64)->i64{{f(x)}} fn main(){{{binding}let f=|x:i64|->i64{{{body}}};println(apply(f,1));println(apply(f,-1));}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
    }
}

#[test]
fn relative_io_contract_rechecks_masked_own_effect_edits() {
    for frame in [
        "@effects(no_io_except_callbacks) pub fn apply(f:fn(i64)->i64,x:i64)->i64{BODY return f(x);} fn main(){apply(|v:i64|{println(v);return v;},1);}",
        "fn helper(f:fn(i64)->i64,x:i64)->i64{BODY return f(x);} @effects(no_io_except_callbacks) pub fn apply(f:fn(i64)->i64,x:i64)->i64{return helper(f,x);} fn main(){apply(|v:i64|{println(v);return v;},1);}",
        "interface I{@effects(no_io_except_callbacks) fn apply(self,f:fn(i64)->i64,x:i64)->i64;} class C implements I{pub fn apply(self,f:fn(i64)->i64,x:i64)->i64{BODY return f(x);}} fn main(){new C().apply(|v:i64|{println(v);return v;},1);}",
    ] {
        let project = super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let mut revision = CheckingRevision::default();
        for (body, valid) in [("", true), ("println(x);", false), ("", true)] {
            compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
        }
    }
}

#[test]
fn relative_io_contract_call_target_edit_results() {
    let frame = "fn quiet(x:i64){} fn loud(x:i64){println(x);} @effects(no_io_except_callbacks) pub fn apply(f:fn(i64)->i64,x:i64)->i64{BODY(x);return f(x);} fn main(){apply(|v:i64|{println(v);return v;},1);}";
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    let mut previous = None;
    for (body, valid) in [("quiet", true), ("loud", false), ("quiet", true)] {
        compare_edit(&mut revision, &path, &frame.replace("BODY", body), valid);
        let state = &revision.accepted.as_ref().unwrap().frontend;
        let reused = previous
            .as_ref()
            .is_some_and(|old| Rc::ptr_eq(old, &state.frontend.db.effects));
        println!(
            "relative edit={body} reused={reused} bodies={}",
            state.work.bodies
        );
        previous = Some(Rc::clone(&state.frontend.db.effects));
    }
}

#[path = "tests/foreign_dispatch.rs"]
mod foreign_dispatch;
#[path = "tests/wait_dispatch.rs"]
mod wait_dispatch;

#[path = "tests/current_projection.rs"]
mod current_projection;

#[test]
fn positive_effect_guard_edits_match_cold_replay() {
    let project = super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    for guard in [
        "change()",
        "true && change()",
        "let Some(_) = Option::Some(0) && change()",
    ] {
        for (write, valid) in [("quiet", true), ("loud", false), ("quiet", true)] {
            let source = format!(
                "fn quiet(){{}}fn loud(){{println(1);}}fn take(f:fn()->void uses {{}}){{}}fn main(){{let mut f=quiet;let change=||{{f={write};return false;}};match 0{{_ if {guard}=>{{return;}},_=>{{take(f);}}}}}}"
            );
            compare_edit(&mut revision, &path, &source, valid);
        }
    }
}
