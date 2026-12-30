use super::*;

#[test]
fn final_wait_dispatch_includes_consumer_implementations() {
    for (declaration, receiver, implementation) in [
        (
            "pub open class Base{pub open fn step(self){}}",
            "Base",
            "extends api::Base{pub override fn step(self){BODY}}",
        ),
        (
            "pub interface Reader{fn step(self);}",
            "Reader",
            "implements api::Reader{pub fn step(self){BODY}}",
        ),
        (
            "pub interface Reader<T>{fn step(self);}",
            "Reader<i64>",
            "implements api::Reader<i64>{pub fn step(self){BODY}}",
        ),
    ] {
        for invocation in [
            "api::invoke(new C());",
            "let call=api::invoke;call(new C());",
        ] {
            let project = super::super::super::tests::Project::new();
            let path = project.0.join("main.wi");
            std::fs::write(
                project.0.join("api.wi"),
                format!("{declaration} pub fn invoke(value:{receiver}){{value.step();}}"),
            )
            .unwrap();
            let mut revision = CheckingRevision::default();
            for (body, valid) in [
                ("", true),
                ("yield();", false),
                ("println(1);", true),
                ("yield();", false),
                ("", true),
            ] {
                let source = format!(
                    "import api; class C {} fn main(){{let m=Mutex::new(0);lock m as v{{{invocation}}}}}",
                    implementation.replace("BODY", body)
                );
                compare_edit(&mut revision, &path, &source, valid);
            }
        }
    }
}

#[test]
fn final_wait_dispatch_preserves_contracts_arguments_and_super_calls() {
    let project = super::super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let api = project.0.join("api.wi");
    std::fs::write(&api, "pub open class Base{pub open fn step(self){}}pub fn invoke(value:Base){value.step();} pub fn accept(value:Base,n:i64){value.step();}").unwrap();
    let mut revision = CheckingRevision::default();
    for (body, valid) in [
        ("api::invoke(new C());", false),
        ("new C().parent();", true),
        ("api::accept(new api::Base(),waiting());", false),
    ] {
        let source = format!(
            "import api;class C extends api::Base{{pub override fn step(self){{yield();}}pub fn parent(self){{super.step();}}}}fn waiting()->i64{{yield();return 1;}}fn main(){{let m=Mutex::new(0);lock m as v{{{body}}}}}"
        );
        compare_edit(&mut revision, &path, &source, valid);
    }
    std::fs::write(&api,"pub interface Reader{fn step(self);}@effects(no_wait)pub fn invoke(value:Reader){value.step();}").unwrap();
    compare_edit(
        &mut revision,
        &path,
        "import api;class C implements api::Reader{pub fn step(self){}}fn main(){let m=Mutex::new(0);lock m as v{api::invoke(new C());}}",
        false,
    );
}

#[test]
fn final_wait_dispatch_keeps_unrelated_names_and_instance_keys_separate() {
    for alias in ["api", "library"] {
        let project = super::super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        std::fs::write(project.0.join("api.wi"),"pub interface Reader<T>{fn step(self);}pub fn invoke(value:Reader<i64>){value.step();}").unwrap();
        std::fs::write(
            project.0.join("other.wi"),
            "pub open class Base{pub open fn step(self){yield();}}",
        )
        .unwrap();
        let mut revision = CheckingRevision::default();
        for (body, valid) in [("", true), ("yield();", false), ("", true)] {
            let source = format!(
                "import api as {alias};import other;class C implements {alias}::Reader<i64>{{pub fn step(self){{{body}}}}}class D implements {alias}::Reader<bool>{{pub fn step(self){{yield();}}}}class Base{{pub fn step(self){{}}}}fn main(){{let m=Mutex::new(0);lock m as v{{{alias}::invoke(new C());}}}}"
            );
            compare_edit(&mut revision, &path, &source, valid);
        }
    }
}

#[test]
fn missing_final_wait_inventory_rebuilds_its_full_producer() {
    for missing_entry in [false, true] {
        let project = super::super::super::tests::Project::new();
        let path = project.0.join("main.wi");
        std::fs::write(
            project.0.join("api.wi"),
            "pub open class Base{pub open fn step(self){}}pub fn invoke(value:Base){value.step();}",
        )
        .unwrap();
        let source = "import api;class C extends api::Base{pub override fn step(self){BODY}}fn main(){let m=Mutex::new(0);lock m as v{api::invoke(new C());}}";
        let mut revision = CheckingRevision::default();
        compare_edit(&mut revision, &path, &source.replace("BODY", ""), true);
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
        base.wait_declarations
            .borrow_mut()
            .retain(|unit, _| (*unit == UnitId::ENTRY) != missing_entry);
        compare_edit(
            &mut revision,
            &path,
            &source.replace("BODY", "let n=1;println(n);"),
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
}

#[test]
fn sealed_receivers_preserve_direct_targets_and_argument_effects() {
    for declaration in [
        "pub class Worker{pub fn step(self,n:i64){BODY}}",
        "pub open class Base{pub open fn step(self,n:i64){yield();}}pub class Worker extends Base{pub override fn step(self,n:i64){BODY}}",
        "pub interface Task{fn step(self,n:i64);}pub class Worker implements Task{pub fn step(self,n:i64){BODY}}",
    ] {
        for alias in ["api", "library"] {
            let project = super::super::super::tests::Project::new();
            let path = project.0.join("main.wi");
            let provider = project.0.join("api.wi");
            let mut revision = CheckingRevision::default();
            for (body, argument, valid) in [
                ("", "1", true),
                ("yield();", "1", false),
                ("", "waiting()", false),
                ("", "1", true),
            ] {
                std::fs::write(&provider, declaration.replace("BODY", body)).unwrap();
                let source = format!(
                    "import api as {alias};fn waiting()->i64{{yield();return 1;}}fn main(){{let m=Mutex::new(0);lock m as v{{new {alias}::Worker().step({argument});}}}}"
                );
                compare_edit(&mut revision, &path, &source, valid);
            }
        }
    }
}

#[test]
fn missing_call_classification_cannot_reuse_an_independent_wait_proof() {
    let project = super::super::super::tests::Project::new();
    let path = project.0.join("main.wi");
    let mut revision = CheckingRevision::default();
    compare_edit(
        &mut revision,
        &path,
        "class C{pub fn f(self){}}fn main(){let m=Mutex::new(0);lock m as v{new C().f();}}",
        true,
    );
    let _symbols = revision.symbols.enter();
    let queries = &revision
        .accepted
        .as_ref()
        .unwrap()
        .frontend
        .frontend
        .db
        .effects;
    let mut diagnostics = Vec::new();
    queries
        .finish_wait_judgments()
        .apply(UnitId::ENTRY, &mut diagnostics);
    assert!(diagnostics.is_empty());
    let mut removed = 0;
    {
        let mut units = queries.contract_params.borrow_mut();
        for params in units.values_mut() {
            for (_, contract) in std::sync::Arc::make_mut(params).iter_mut() {
                let Some(export) = &mut std::sync::Arc::make_mut(contract).waits else {
                    continue;
                };
                let bundle = std::sync::Arc::make_mut(&mut export.bundle);
                removed += bundle.dispatch.values().map(HashMap::len).sum::<usize>();
                bundle.dispatch.clear();
                for site in bundle.sites.values_mut().flatten() {
                    site.independently_safe = true;
                }
            }
        }
    }
    assert!(removed > 0);
    queries
        .finish_wait_judgments()
        .apply(UnitId::ENTRY, &mut diagnostics);
    assert!(!diagnostics.is_empty());
}
