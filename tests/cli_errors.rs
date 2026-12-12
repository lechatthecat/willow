#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use std::process::{Command, Output};

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
    command.args(args);
    // Only change child environments, so parallel tests and callers are isolated.
    for name in [
        "RUST_BACKTRACE",
        "RUST_LIB_BACKTRACE",
        "WILLOW_DEBUG_ERRORS",
    ] {
        command.env_remove(name);
    }
    command
}

fn assert_no_internal_trace(output: &Output) {
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for marker in [
            "Stack backtrace:",
            "stack backtrace:",
            "anyhow::",
            "willow::cli::",
        ] {
            assert!(!text.contains(marker), "unexpected {marker}: {text}");
        }
    }
}

#[test]
fn cli_errors_ignore_ambient_backtrace_settings() {
    for rust in [None, Some("0"), Some("1"), Some("full")] {
        for lib in [None, Some("0"), Some("1"), Some("full")] {
            for opt_in in [None, Some("0"), Some(""), Some("true")] {
                let mut command = command(&["version", "extra"]);
                for (name, value) in [
                    ("RUST_BACKTRACE", rust),
                    ("RUST_LIB_BACKTRACE", lib),
                    ("WILLOW_DEBUG_ERRORS", opt_in),
                ] {
                    if let Some(value) = value {
                        command.env(name, value);
                    }
                }
                let output = command.output().unwrap();
                assert_eq!(output.status.code(), Some(1));
                assert!(output.stdout.is_empty());
                assert_eq!(output.stderr, b"Error: version accepts no arguments\n");
            }
        }
    }
}

#[test]
fn cli_errors_preserve_context_and_root_cause() {
    let output = command(&["build", "--overflow-checks", "invalid"])
        .env("RUST_BACKTRACE", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("invalid `--overflow-checks` value `invalid` (expected true or false)")
    );
    assert_no_internal_trace(&output);

    // Read failure must retain both Willow's path context and the OS cause.
    let missing = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/missing-cli-error-source.wi");
    let cause = std::fs::read_to_string(&missing).unwrap_err().to_string();
    let output = command(&["build", missing.to_str().unwrap()])
        .env("RUST_BACKTRACE", "full")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        format!("Error: cannot read {}: {cause}\n", missing.display())
    );
    assert_no_internal_trace(&output);
}

#[test]
fn cli_errors_debug_reports_require_explicit_opt_in() {
    for (name, value) in [
        ("RUST_BACKTRACE", "1"),
        ("RUST_BACKTRACE", "full"),
        ("RUST_LIB_BACKTRACE", "1"),
    ] {
        let output = command(&["version", "extra"])
            .env("WILLOW_DEBUG_ERRORS", "1")
            .env(name, value)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with("Error: version accepts no arguments\n"));
        assert!(stderr.contains("Stack backtrace:"), "{stderr}");
    }
}

#[test]
fn cli_errors_structured_output_stays_trace_free() {
    for opt_in in ["0", "1"] {
        for args in [
            vec!["metadata", "--bad", "--format", "json"],
            vec!["metadata", "--bad", "--format", "ndjson"],
            vec!["check", "--bad", "--format", "ndjson"],
            vec!["refs", "--bad", "--format", "json"],
            vec!["overview", "--depth=9", "--format", "json"],
        ] {
            let output = command(&args)
                .env("RUST_BACKTRACE", "1")
                .env("RUST_LIB_BACKTRACE", "1")
                .env("WILLOW_DEBUG_ERRORS", opt_in)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{args:?}");
            assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
            let stdout = String::from_utf8(output.stdout.clone()).unwrap();
            assert!(!stdout.is_empty(), "{args:?}");
            for line in stdout.lines() {
                serde_json::from_str::<serde_json::Value>(line).unwrap();
            }
            assert_no_internal_trace(&output);
        }
    }
}

#[test]
fn cli_errors_opt_in_is_documented_and_success_stays_quiet() {
    let output = command(&["--help"]).output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("WILLOW_DEBUG_ERRORS=1 and RUST_LIB_BACKTRACE=1"));
    let output = command(&["version"])
        .env("RUST_BACKTRACE", "1")
        .env("WILLOW_DEBUG_ERRORS", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("willow "));
}
