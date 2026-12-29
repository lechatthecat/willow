use super::*;

#[test]
fn retained_foreign_dispatch_domains_follow_all_providers() {
    for (contract, operation) in [
        ("no_io", "println(1);"),
        ("no_panic", "panic(\"changed\");"),
        ("no_suspend", "yield();"),
        ("no_alloc", "let x=new Payload();"),
    ] {
        for calls in [
            "",
            "let a=new A();let b=new B();a.f();b.f();",
            "let a:I=new A();let b:I=new B();a.f();b.f();",
        ] {
            let project = super::super::super::tests::Project::new();
            let path = project.0.join("main.wi");
            let mut revision = CheckingRevision::default();
            let mut retained = None;
            for (left, right, valid) in [
                ("", "", true),
                (operation, "", false),
                (operation, operation, false),
                ("", operation, false),
                ("", "", true),
            ] {
                for (module, body) in [("left", left), ("right", right)] {
                    std::fs::write(
                        project.0.join(format!("{module}.wi")),
                        "class Payload{} pub open class Base{pub fn f(self){BODY}}"
                            .replace("BODY", body),
                    )
                    .unwrap();
                }
                let source = format!(
                    "import left; import right; interface I{{@effects({contract}) fn f(self);}} class A extends left::Base implements I{{}} class B extends right::Base implements I{{}} fn main(){{{calls}}}"
                );
                compare_edit(&mut revision, &path, &source, valid);
                let state = &revision
                    .accepted
                    .as_ref()
                    .expect("retained dispatch state")
                    .frontend;
                if let Some(previous) = &retained {
                    assert!(
                        Rc::ptr_eq(previous, &state.frontend.db.effects),
                        "{contract}: {left}/{right}"
                    );
                    assert!(
                        state.work.bodies <= 8,
                        "{contract}: {} bodies",
                        state.work.bodies
                    );
                }
                retained = Some(Rc::clone(&state.frontend.db.effects));
            }
        }
    }
}

#[test]
fn retained_foreign_dispatch_rechecks_parameter_waits_with_unchanged_bits() {
    let project = super::super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let provider = project.0.join("prov.wi");
    let source = "import prov; interface I{fn f(self,a:fn(),b:fn());} class C extends prov::Base implements I{} fn quiet(){} fn waiting(){yield();} fn main(){let c:I=new C();let m=Mutex::new(0);lock m as v{c.f(quiet,waiting);}}";
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("a();", true),
        ("b();", false),
        ("b();", false),
        ("a();", true),
    ] {
        std::fs::write(
            &provider,
            "pub open class Base{pub fn f(self,a:fn(),b:fn()){BODY}}".replace("BODY", body),
        )
        .unwrap();
        compare_edit(&mut revision, &path, source, valid);
    }
}

#[test]
fn retained_foreign_dispatch_batches_fanin_and_fanout() {
    for fanout in [false, true] {
        for count in [1, 8, 32] {
            let project = super::super::super::tests::Project::new();
            let path = project.0.join("main.wi");
            let provider = project.0.join("prov.wi");
            let classes = if fanout { 1 } else { count };
            let interfaces = if fanout { count } else { 1 };
            let declarations: String = (0..interfaces)
                .map(|i| format!("interface I{i}{{@effects(no_panic) fn f(self);}}"))
                .collect();
            let implemented = (0..interfaces)
                .map(|i| format!("I{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let receivers: String = (0..classes)
                .map(|i| format!("class C{i} extends prov::Base{i} implements {implemented}{{}}"))
                .collect();
            let source = format!("import prov; {declarations}{receivers} fn main(){{}}");
            let mut revision = CheckingRevision::default();
            let mut retained = None;
            let mut previous_io = false;
            for body in ["", "println(1);", "let ignored=1;println(2);", ""] {
                let bodies: String = (0..classes)
                    .map(|i| {
                        let body = if i == 0 { body } else { "" };
                        format!("pub open class Base{i}{{pub fn f(self){{{body}}}}}")
                    })
                    .collect();
                std::fs::write(&provider, bodies).unwrap();
                crate::compiler_db::effects::resident::take_dispatch_work();
                compare_edit(&mut revision, &path, &source, true);
                let work = crate::compiler_db::effects::resident::take_dispatch_work();
                let state = &revision
                    .accepted
                    .as_ref()
                    .expect("retained dispatch")
                    .frontend;
                let _symbols = revision.symbols.enter();
                for i in 0..interfaces {
                    let id = FunctionId::method(
                        crate::semantic::ids::TypeId::local(format!("I{i}")),
                        "f",
                    );
                    let summary = state
                        .frontend
                        .db
                        .effects
                        .contract_summary(UnitId::ENTRY, id)
                        .unwrap();
                    assert_eq!(
                        summary.intersects(crate::semantic::effects::RuntimeEffects::MAY_IO),
                        !body.is_empty()
                    );
                    if let Some(params) =
                        state.frontend.db.effects.contract_params(UnitId::ENTRY, id)
                    {
                        assert_eq!(params.own, summary);
                    }
                }
                if let Some(previous) = &retained {
                    assert!(Rc::ptr_eq(previous, &state.frontend.db.effects));
                    assert!(work.0 <= interfaces, "{work:?}");
                    if previous_io == body.is_empty() {
                        assert!(work.0 >= 1, "changed IO union: {work:?}");
                    }
                    assert!(work.1 <= count, "fanout={fanout} count={count}: {work:?}");
                    assert!(work.2 <= classes, "foreign leaves: {work:?}");
                    assert!(state.work.bodies <= 4);
                }
                retained = Some(Rc::clone(&state.frontend.db.effects));
                previous_io = !body.is_empty();
            }
        }
    }
}

#[test]
fn retained_foreign_dispatch_missing_declaration_evidence_recomputes() {
    for missing in ["waits", "targets"] {
        let project = super::super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        let provider = project.0.join("prov.wi");
        let source = "import prov; interface I{@effects(no_panic) fn f(self);} class C extends prov::Base implements I{} fn main(){let c:I=new C();c.f();}";
        let frame = "pub open class Base{pub fn f(self){BODY}}";
        let mut revision = CheckingRevision::default();
        std::fs::write(&provider, frame.replace("BODY", "")).unwrap();
        compare_edit(&mut revision, &path, source, true);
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
        let _symbols = revision.symbols.enter();
        let id = FunctionId::method(crate::semantic::ids::TypeId::local("I"), "f");
        if missing == "waits" {
            let mut units = base.contract_params.borrow_mut();
            let params = std::sync::Arc::make_mut(units.get_mut(&UnitId::ENTRY).unwrap());
            std::sync::Arc::make_mut(params.get_mut(&id).unwrap()).waits = None;
        } else {
            base.methods
                .borrow_mut()
                .joins
                .get_mut(&(UnitId::ENTRY, id))
                .unwrap()
                .clear();
        }
        std::fs::write(&provider, frame.replace("BODY", "println(1);")).unwrap();
        compare_edit(&mut revision, &path, source, true);
        let current = &revision
            .accepted
            .as_ref()
            .unwrap()
            .frontend
            .frontend
            .db
            .effects;
        assert!(!Rc::ptr_eq(&base, current), "{missing}");
    }
}

#[test]
fn retained_imported_inherited_readonly_calls_match_cold_checks() {
    for (import, base) in [
        ("import prov;", "prov::Base"),
        ("import prov as model;", "model::Base"),
        ("import prov::Base;", "Base"),
        ("import prov::Base as Parent;", "Parent"),
    ] {
        for padding in ["", "fn unrelated()->i64{return 42;}"] {
            let project = super::super::super::tests::Project::new();
            let path = project.0.join("main.wi");
            let provider = project.0.join("prov.wi");
            let source = format!(
                "{import}{padding}interface I{{@effects(no_io) fn value(self)->i64;}}class C extends {base} implements I{{}}fn read(c:I)->i64{{return c.value();}}fn main(){{println(read(new C()));}}"
            );
            let mut revision = CheckingRevision::default();
            for body in ["return 7;", "let n=9;return n;", "return 7;"] {
                std::fs::write(
                    &provider,
                    format!("pub open class Base{{pub fn value(self)->i64{{{body}}}}}"),
                )
                .unwrap();
                compare_edit(&mut revision, &path, &source, true);
            }
        }
    }
}
