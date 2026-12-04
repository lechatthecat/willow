use crate::environment::*;
use std::ffi::OsString;
use std::process::Command;

#[test]
fn catalogue_names_are_unique_and_documented() {
    let mut names = std::collections::BTreeSet::new();
    let documentation = include_str!("../../ENVIRONMENT.md");
    for setting in Setting::ALL {
        assert!(names.insert(setting.name()), "{}", setting.name());
        assert!(documentation.contains(setting.name()), "{}", setting.name());
    }
}

#[test]
fn catalogue_routes_each_name_and_preserves_os_values() {
    // This harness key is not a supported configuration input.
    const CHILD: &str = "WILLOW_CATALOGUE_TEST_CHILD";
    if let Ok(case) = std::env::var(CHILD) {
        for (index, setting) in Setting::ALL.iter().enumerate() {
            let expected = match case.as_str() {
                "absent" => None,
                "unique" => Some(OsString::from(format!("setting-{index}"))),
                "empty" => Some(OsString::new()),
                "nonunicode" => Some(nonunicode()),
                _ => unreachable!(),
            };
            assert_eq!(setting.os(), expected, "{}", setting.name());
            match expected {
                None => assert_eq!(setting.unicode(), Err(std::env::VarError::NotPresent)),
                Some(raw) => match raw.into_string() {
                    Ok(text) => assert_eq!(setting.unicode(), Ok(text)),
                    Err(raw) => {
                        assert_eq!(setting.unicode(), Err(std::env::VarError::NotUnicode(raw)))
                    }
                },
            }
        }
        return;
    }
    for case in ["absent", "unique", "empty", "nonunicode"] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "environment_tests::catalogue_routes_each_name_and_preserves_os_values",
            ])
            .env(CHILD, case);
        for (index, setting) in Setting::ALL.iter().enumerate() {
            command.env_remove(setting.name());
            match case {
                "unique" => {
                    command.env(setting.name(), format!("setting-{index}"));
                }
                "empty" => {
                    command.env(setting.name(), "");
                }
                "nonunicode" => {
                    command.env(setting.name(), nonunicode());
                }
                _ => {}
            }
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{case}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
fn nonunicode() -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(vec![0xff])
}

#[cfg(windows)]
fn nonunicode() -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(&[0xd800])
}
