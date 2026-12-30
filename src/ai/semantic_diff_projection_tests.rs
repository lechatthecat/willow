use super::*;

#[test]
fn current_revision_imported_dispatch_edits_match_cold_semantic_diff() {
    for (declaration, receiver, implementation) in [
        (
            "pub open class Base {pub open fn step(self){}}",
            "Base",
            "extends api::Base {pub override fn step(self){BODY}}",
        ),
        (
            "pub interface Reader<T> {fn step(self);}",
            "Reader<i64>",
            "implements api::Reader<i64> {pub fn step(self){BODY}}",
        ),
    ] {
        for operation in ["println(1);", "yield();", "let xs=[1,2];"] {
            for reverse in [false, true] {
                let capture = |retained: bool| {
                    let scratch = tree::Scratch::new().unwrap();
                    let options = Options {
                        root: scratch.0.clone(),
                        entry: Some("main.wi".into()),
                        project: false,
                        base: String::new(),
                        fail_on_growth: false,
                        fail_on_contract_removal: false,
                        fail_on_result_change: false,
                    };
                    std::fs::write(scratch.0.join("api.wi"), format!("{declaration} pub fn invoke(value:{receiver}){{value.step();}}pub fn relay(value:{receiver}){{invoke(value);}}")).unwrap();
                    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
                    let source = |body| {
                        format!(
                            "import api;class C {} fn main(){{}}",
                            implementation.replace("BODY", body)
                        )
                    };
                    let (before, after) = if reverse {
                        (operation, "")
                    } else {
                        ("", operation)
                    };
                    std::fs::write(scratch.0.join("main.wi"), source(before)).unwrap();
                    let a =
                        analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
                    if !retained {
                        revision = Default::default();
                    }
                    std::fs::write(scratch.0.join("main.wi"), source(after)).unwrap();
                    let b =
                        analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
                    serde_json::to_value(compare(&a, &b, false).unwrap()).unwrap()
                };
                assert_eq!(
                    capture(true),
                    capture(false),
                    "{receiver} {operation} reverse={reverse}"
                );
            }
        }
    }
}
