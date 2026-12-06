#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

#[path = "../examples/preemption_gate/input.rs"]
mod input;

fn parse(args: &[&str], workers: Option<&str>) -> Result<u64, &'static str> {
    let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
    input::parse(&args, workers).map(|(_, count)| count)
}

#[test]
fn preemption_gate_input_validation() {
    for mode in [
        "control",
        "never",
        "task-control",
        "task-helper",
        "wake",
        "async",
    ] {
        assert_eq!(parse(&["probe", mode, "1"], Some("1")), Ok(1));
    }
    for workers in [None, Some("0"), Some("2"), Some("")] {
        assert_eq!(
            parse(&["probe", "control", "1"], workers),
            Err("WILLOW_WORKERS must be 1")
        );
    }
    for args in [
        &["probe"][..],
        &["probe", "control"],
        &["probe", "control", "1", "extra"],
    ] {
        assert_eq!(parse(args, Some("1")), Err("expected MODE ITERATIONS"));
    }
    assert_eq!(
        parse(&["probe", "invalid", "1"], Some("1")),
        Err("unknown mode")
    );
    for count in ["0", "-1", "abc", "18446744073709551616"] {
        assert_eq!(
            parse(&["probe", "control", count], Some("1")),
            Err("iterations must be a positive u64")
        );
    }
    assert_eq!(
        parse(&["probe", "async", "9223372036854775807"], Some("1")),
        Err("async operation count exceeds u64")
    );
    assert_eq!(
        parse(&["probe", "async", "9223372036854775806"], Some("1")),
        Ok(9223372036854775806)
    );
    assert_eq!(
        parse(&["probe", "control", "18446744073709551615"], Some("1")),
        Ok(u64::MAX)
    );
}
