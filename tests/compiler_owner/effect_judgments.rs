use super::{Project, compare_revision, fs};
use serde_json::Value;

fn compare_judged(project: &Project, selector: &str, checked_panic: bool) {
    let checked = compare_revision(project, &["check", "main.wi"]);
    assert!(checked.status.success());
    let result = compare_revision(
        project,
        &[
            "effects",
            selector,
            "--source",
            "main.wi",
            "--format",
            "json",
            "--explain",
            "--show-id",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    let output: Value = serde_json::from_slice(&result.stdout).unwrap();
    let judged = &output["result"]["bounds"]["judged"];
    assert_eq!(judged["unknown"], 0, "{output}");
    assert_eq!(
        judged["proven"].as_u64().unwrap() & 32 != 0,
        checked_panic,
        "{output}"
    );
}

#[test]
fn recursive_component_judgments_remove_and_restore_effects() {
    for size in [1, 2, 8] {
        for fanout in [1, 4] {
            let project = Project::new();
            for expression in ["x", "x+x", "x", "x+x"] {
                let mut source = format!("fn leaf0(x:i64)->i64{{return {expression};}}");
                for leaf in 1..fanout {
                    source += &format!("fn leaf{leaf}(x:i64)->i64{{return x;}}");
                }
                for node in 0..size {
                    source += &format!("fn ring{node}(x:i64)->i64{{");
                    for leaf in 0..fanout {
                        source += &format!("leaf{leaf}(x);");
                    }
                    source +=
                        &format!("if x==0{{return x;}}return ring{}(x);}}", (node + 1) % size);
                }
                source += "fn main(){ring0(0);}";
                fs::write(project.0.join("main.wi"), source).unwrap();
                compare_judged(&project, "ring0", expression == "x+x");
            }
        }
    }
}

#[test]
fn checked_memberwise_layouts_survive_body_removal_and_reintroduction() {
    for (declarations, construction, selected) in [
        ("class Box{pub f:fn(i64)->i64;}", "new Box(TARGET)", "b.f"),
        (
            "open class Base{pub f:fn(i64)->i64;}class Box extends Base{pub marker:bool;}",
            "new Box(TARGET,true)",
            "b.f",
        ),
        ("", "new prov::Box(TARGET)", "b.f"),
        (
            "class Box<T>{pub f:fn(T)->T;}",
            "new Box<i64>(TARGET)",
            "b.f",
        ),
        (
            "class Inner{pub f:fn(i64)->i64;}class Box{pub inner:Inner;}",
            "new Box(new Inner(TARGET))",
            "b.inner.f",
        ),
    ] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "pub class Box{pub f:fn(i64)->i64;}",
        )
        .unwrap();
        for target in [
            None,
            Some("pure"),
            None,
            Some("pure"),
            Some("risk"),
            Some("pure"),
        ] {
            let body = target.map_or_else(String::new, |target| {
                format!(
                    "let b={};let g={selected};g(1);",
                    construction.replace("TARGET", target)
                )
            });
            let source = format!(
                "import prov;fn pure(x:i64)->i64{{return x;}}fn risk(x:i64)->i64{{return x+1;}}{declarations}fn read(){{{body}}}fn main(){{read();}}"
            );
            fs::write(project.0.join("main.wi"), source).unwrap();
            compare_judged(&project, "read", target == Some("risk"));
        }
    }
}
