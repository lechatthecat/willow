use super::*;
use std::ffi::OsString;
use std::process::Command;

const CHILD: &str = "WILLOW_DIAGNOSTIC_SETTINGS_TEST_CASE";

fn cases() -> Vec<Option<OsString>> {
    let mut cases: Vec<_> = [
        None,
        Some(""),
        Some("0"),
        Some("1"),
        Some("false"),
        Some("2"),
        Some("3"),
        Some("4"),
        Some(" alloc, ,relocate,alloc "),
        Some("524289"),
    ]
    .into_iter()
    .map(|value| value.map(OsString::from))
    .collect();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        cases.push(Some(OsString::from_vec(vec![0xff])));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        cases.push(Some(OsString::from_wide(&[0xd800])));
    }
    cases
}

#[test]
fn environment_matrix() {
    if let Ok(case) = std::env::var(CHILD) {
        check(case.parse().unwrap());
        return;
    }
    for (case, value) in cases().into_iter().enumerate() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "diagnostic_settings::tests::environment_matrix",
                "--nocapture",
            ])
            .env(CHILD, case.to_string());
        for name in NAMES {
            if let Some(value) = &value {
                command.env(name, value);
            } else {
                command.env_remove(name);
            }
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "case {case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

const NAMES: &[&str] = &[
    "WILLOW_LIR_LOG",
    "WILLOW_VERIFY_DEBUG",
    "WILLOW_PANIC_DEPTH_LOAD_LOG",
    "WILLOW_PANIC_EFFECTS_LOG",
    "WILLOW_QUERY_STATS",
    "WILLOW_QUERY_LOG",
    "WILLOW_QUERY_CACHE_STATS",
    "WILLOW_RETAIN_PROFILE",
    "WILLOW_INCREMENTAL_VERIFY",
    "WILLOW_KEEP_OBJECT",
    "WILLOW_UNIT_MEMORY_LOG",
];

fn check(case: usize) {
    // Empty and `0` still enable presence-based logging. Arbitrary text does
    // not enable `1` switches. Non-Unicode counts only for OS-presence flags.
    let present = case != 0;
    let unicode = present && case != 10;
    let one = case == 3;
    let nonzero = present && case != 2;
    assert_eq!(*QUERY_LOG, if one { QueryLog::Text } else { QueryLog::Off });
    let flags = [
        (&LIR_LOG, unicode),
        (&VERIFY_DEBUG, unicode),
        (&PANIC_DEPTH_LOAD_LOG, present),
        (&PANIC_EFFECTS_LOG, present),
        (&QUERY_STATS, one),
        (&QUERY_CACHE_STATS, one),
        (&RETAIN_PROFILE, one),
        (&INCREMENTAL_VERIFY, one),
        (&KEEP_OBJECT, nonzero),
        (&UNIT_MEMORY_LOG, nonzero),
    ];
    for reads in [1, 8, 64, 1024] {
        for (flag, expected) in flags {
            for _ in 0..reads {
                assert_eq!(**flag, expected);
            }
            // The same initialized storage serves all subsequent accesses.
            assert!(std::ptr::eq(
                LazyLock::force(flag),
                LazyLock::get(flag).unwrap()
            ));
        }
    }
}

#[test]
fn unified_query_log_selects_formats_and_ignores_retired_switch() {
    const CHILD: &str = "WILLOW_QUERY_LOG_TEST_CHILD";
    if let Ok(mode) = std::env::var(CHILD) {
        let expected = match mode.as_str() {
            "1" | "text" => (true, false),
            "json" => (false, true),
            "both" => (true, true),
            _ => (false, false),
        };
        assert_eq!((QUERY_LOG.text(), QUERY_LOG.json()), expected);
        let _session = crate::query_stats::Session::enter();
        crate::query_stats::tracked_event(
            &crate::compiler_db::tracked::QueryNode::CompilerEnvironment,
            "probe",
            1,
        );
        return;
    }
    for mode in [
        "unset", "", "0", "1", "text", "json", "both", "false", " text ",
    ] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "diagnostic_settings::tests::unified_query_log_selects_formats_and_ignores_retired_switch", "--nocapture"])
            .env(CHILD, mode).env("WILLOW_QUERY_TRACE", "1")
            .env_remove("WILLOW_QUERY_STATS");
        if mode == "unset" {
            cmd.env_remove("WILLOW_QUERY_LOG");
        } else {
            cmd.env("WILLOW_QUERY_LOG", mode);
        }
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {stderr}");
        assert_eq!(
            stderr.contains("[query-log] probe"),
            matches!(mode, "1" | "text" | "both")
        );
        assert_eq!(
            stderr.contains("\"event\":\"probe\""),
            matches!(mode, "json" | "both")
        );
    }
}
