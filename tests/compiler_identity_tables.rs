#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Observable order must not depend on compiler fact-table bucket order.
use std::process::Command;

fn willow(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(args)
        .output()
        .unwrap()
}

fn protocol_events(output: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(output)
        .lines()
        .map(|line| {
            let mut event: serde_json::Value = serde_json::from_str(line).unwrap();
            // The protocol deliberately assigns a fresh identity to each process.
            event.as_object_mut().unwrap().remove("stream_id");
            event
        })
        .collect()
}

#[test]
fn identity_tables_keep_hir_lir_and_diagnostics_stable_across_processes() {
    let source = "example/compiler_identity_tables.wi";
    for mode in ["--emit-hir", "--emit-lir"] {
        let expected = willow(&["build", source, mode]);
        assert!(expected.status.success(), "{expected:?}");
        assert!(!expected.stdout.is_empty());
        for _ in 0..3 {
            let actual = willow(&["build", source, mode]);
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, expected.stdout, "{mode}");
            assert_eq!(actual.stderr, expected.stderr, "{mode}");
        }
    }

    let directory = std::env::temp_dir().join(format!(
        "willow-identity-diagnostics-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let source = directory.join("main.wi");
    std::fs::write(
        &source,
        "fn main() { let a: i64 = true; let f = |x: i64| { let b: bool = 7; return x; }; let c: String = 3; }",
    )
    .unwrap();
    let args = ["check", source.to_str().unwrap(), "--format", "ndjson"];
    let expected = willow(&args);
    assert!(!expected.status.success(), "{expected:?}");
    assert!(!expected.stdout.is_empty());
    for _ in 0..3 {
        let actual = willow(&args);
        assert!(!actual.status.success(), "{actual:?}");
        assert_eq!(
            protocol_events(&actual.stdout),
            protocol_events(&expected.stdout)
        );
        assert_eq!(actual.stderr, expected.stderr);
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn identity_tables_example_runs_with_calls_captures_and_patterns() {
    let output = willow(&["run", "example/compiler_identity_tables.wi"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"42\n7\n");
}
