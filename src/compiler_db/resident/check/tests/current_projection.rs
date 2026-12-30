use super::*;

fn selected(
    revision: &mut CheckingRevision,
    path: &std::path::Path,
    source: &str,
) -> crate::ai::Snapshot {
    let request = revision.accepted.as_ref().unwrap().request.clone();
    let map = SourceMap::new(path.to_str().unwrap(), source);
    let snapshot = revision
        .effects(None, &request, &map, "invoke", &mut Diagnostics::default())
        .unwrap()
        .unwrap()
        .1;
    snapshot.validate().unwrap();
    let encoded = serde_json::to_vec(&snapshot).unwrap();
    let restored: crate::ai::Snapshot = serde_json::from_slice(&encoded).unwrap();
    restored.validate().unwrap();
    let mut corrupted = restored;
    corrupted.semantic.current_judged.clear();
    if !snapshot.semantic.current_judged.is_empty() {
        assert!(corrupted.validate().is_err());
    }
    snapshot
}

#[test]
fn current_contract_projection_matches_cold_after_dispatch_edits() {
    use crate::semantic::effects::RuntimeEffects as E;
    for (declaration, receiver, implementation) in [
        (
            "pub open class Base{pub open fn step(self){}}",
            "Base",
            "extends API::Base{pub override fn step(self){BODY}}",
        ),
        (
            "pub interface Reader extends Sync{fn step(self);}",
            "Reader",
            "implements API::Reader{pub fn step(self){BODY}}",
        ),
        (
            "pub interface Reader<T> extends Sync{fn step(self);}",
            "Reader<i64>",
            "implements API::Reader<i64>{pub fn step(self){BODY}}",
        ),
    ] {
        for alias in ["api", "library"] {
            for spawned in [false, true] {
                let project = super::super::super::tests::Project::new();
                let path = project.0.join("main.wi");
                std::fs::write(
                    project.0.join("api.wi"),
                    format!(
                        "{declaration} pub fn invoke(value:{receiver}){{{}value.step();}}",
                        if spawned { "spawn " } else { "" }
                    ),
                )
                .unwrap();
                let mut revision = CheckingRevision::default();
                for (body, expected) in [
                    ("", E::NONE),
                    ("println(1);", E::MAY_IO),
                    ("yield();", E::MAY_SUSPEND),
                    ("let ignored=1;println(2);", E::MAY_IO),
                    ("", E::NONE),
                ] {
                    let noise = if receiver == "Reader<i64>" {
                        format!(
                            "class Noise implements {alias}::Reader<bool>{{pub fn step(self){{yield();}}}}"
                        )
                    } else {
                        String::new()
                    };
                    let source = format!(
                        "import api as {alias}; class C {} {noise} fn main(){{}}",
                        implementation.replace("API", alias).replace("BODY", body)
                    );
                    compare_edit(&mut revision, &path, &source, true);
                    let actual = selected(&mut revision, &path, &source);
                    let mut cold = CheckingRevision::default();
                    cold.check(
                        CompilerSession::new(
                            path.to_str().unwrap(),
                            "",
                            &CompilerOptions::debug(),
                            None,
                        ),
                        &mut Diagnostics::default(),
                    )
                    .unwrap();
                    let expected_snapshot = selected(&mut cold, &path, &source);
                    let summaries = |snapshot: &crate::ai::Snapshot| {
                        snapshot
                            .functions
                            .iter()
                            .map(|f| {
                                (
                                    f.id.clone(),
                                    snapshot.semantic.descriptive_judged(&f.id).copied(),
                                )
                            })
                            .collect::<std::collections::BTreeMap<_, _>>()
                    };
                    if summaries(&actual) != summaries(&expected_snapshot) {
                        for f in &actual.functions {
                            println!(
                                "actual {} runtime={} original={:?} current={:?}",
                                f.name,
                                f.runtime_effects,
                                actual.semantic.judged.get(&f.id),
                                actual.semantic.current_judged.get(&f.id)
                            );
                        }
                        let _scope = revision.symbols.enter();
                        for ((unit, id), summary) in revision
                            .accepted
                            .as_ref()
                            .unwrap()
                            .frontend
                            .frontend
                            .db
                            .effects
                            .current_contract_effects()
                            .iter()
                        {
                            if id.name().as_ref() == "invoke" {
                                println!("live projection {unit:?} {id} {:?}", summary.effects());
                            }
                        }
                    }
                    assert_eq!(
                        summaries(&actual),
                        summaries(&expected_snapshot),
                        "{receiver} alias={alias} spawned={spawned} body={body}"
                    );
                    let function = actual
                        .functions
                        .iter()
                        .find(|f| f.name == "invoke")
                        .unwrap();
                    let judged = actual.semantic.descriptive_judged(&function.id).unwrap();
                    assert_eq!(judged.unknown, 0, "{receiver} {body}: {judged:?}");
                    assert_eq!(
                        judged.may() & E::MAY_IO.bits() != 0,
                        expected == E::MAY_IO,
                        "{receiver}: {body}: {judged:?}"
                    );
                    assert_eq!(
                        judged.may() & E::MAY_SUSPEND.bits() != 0,
                        !spawned && expected == E::MAY_SUSPEND,
                        "{receiver}: {body}: {judged:?}"
                    );
                }
            }
        }
    }
}
