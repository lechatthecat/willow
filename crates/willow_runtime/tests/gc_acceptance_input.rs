#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

#[path = "../examples/gc_acceptance/input.rs"]
mod input;

fn plan(
    shape: &str,
    bytes: usize,
    work: usize,
    workers: usize,
) -> Result<input::Plan, &'static str> {
    let args = [
        "probe".into(),
        shape.into(),
        bytes.to_string(),
        "1".into(),
        "0".into(),
        "1".into(),
    ];
    input::parse(&args, &workers.to_string(), &work.to_string())?.plan()
}

#[test]
fn gc_acceptance_workload_metric_boundaries() {
    let scalar_limit = 1usize << 32;
    assert!(plan("catalog", 256, scalar_limit, 1).is_ok());
    assert_eq!(
        plan("catalog", 256, scalar_limit + 1, 1).err(),
        Some("workload checksum exceeds u64")
    );
    assert!(plan("linked", scalar_limit * 256, 1, 1).is_ok());
    assert_eq!(
        plan("linked", scalar_limit * 256 + 1, 1, 1).err(),
        Some("retained graph checksum exceeds u64")
    );
    assert!(plan("fragmented", 256, i32::MAX as usize, 1).is_ok());
    assert_eq!(
        plan("fragmented", 256, i32::MAX as usize + 1, 1).err(),
        Some("fragmented root count exceeds i32::MAX")
    );
    assert!(plan("workers", 256, scalar_limit, 1).is_ok());
    assert_eq!(
        plan("workers", 256, scalar_limit, 2).err(),
        Some("workload checksum exceeds u64")
    );
    assert!(plan("churn", 256, usize::MAX - 1, 1).is_ok());
    assert_eq!(
        plan("churn", 256, usize::MAX, 1).err(),
        Some("sample operation count exceeds usize")
    );
    let worker_limit = (usize::MAX - 257) / 2;
    assert!(plan("overload", 256, 2, worker_limit).is_ok());
    assert_eq!(
        plan("overload", 256, 2, worker_limit + 1).err(),
        Some("sample operation count exceeds usize")
    );
    for (shape, payload, count, allocations, operations) in [
        ("linked", 256, 5, 256, 261),
        ("array", 65536, 1, 256, 257),
        ("fanout", 256, 5, 256, 261),
        ("burst", 256, 5, 3, 8),
        ("fragmented", 256, 5, 256, 264),
        ("tasks", 256, 5, 256, 264),
        ("cancellation", 256, 5, 256, 264),
        ("pingpong", 256, 5, 256, 264),
        ("fanin", 256, 5, 256, 264),
        ("producer_consumer", 256, 5, 256, 264),
        ("young", 256, 5, 256, 264),
        ("young_overlap", 256, 5, 256, 264),
        ("sweep_overlap", 256, 5, 256, 267),
        ("ffi_pins", 256, 5, 256, 264),
        ("catalog", 256, 5, 256, 264),
        ("workers", 256, 5, 256, 267),
        ("overload", 1024, 2, 256, 264),
        ("cyclic", 256, 5, 256, 261),
        ("churn", 256, 5, 3, 8),
    ] {
        let actual = plan(shape, 1025, 3, 2).unwrap();
        assert_eq!(
            (
                actual.payload,
                actual.count,
                actual.allocations,
                actual.operations
            ),
            (payload, count, allocations, operations),
            "{shape}"
        );
    }
}

#[test]
fn gc_acceptance_overload_payload_validation() {
    use std::ffi::OsStr;
    assert_eq!(input::overload_payload(None), Ok(128));
    for value in [
        "",
        "abc",
        "-1",
        "0",
        "1",
        "7",
        "8.0",
        " 8",
        "9223372036854775808",
    ] {
        assert!(
            input::overload_payload(Some(OsStr::new(value))).is_err(),
            "{value}"
        );
    }
    for (value, expected) in [
        ("8", 8),
        ("9", 9),
        ("128", 128),
        ("9223372036854775807", i64::MAX),
    ] {
        assert_eq!(
            input::overload_payload(Some(OsStr::new(value))),
            Ok(expected)
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        assert!(input::overload_payload(Some(OsStr::from_bytes(b"\xff"))).is_err());
    }
}

#[test]
fn gc_acceptance_input_validation() {
    let valid: Vec<_> = ["probe", "linked", "256", "1", "0", "1"]
        .map(str::to_owned)
        .into();
    let parsed = input::parse(&valid, "1", "1024").unwrap();
    assert_eq!(
        (
            parsed.shape,
            parsed.bytes,
            parsed.roots,
            parsed.warmup,
            parsed.cycles,
            parsed.workers,
            parsed.work
        ),
        ("linked", 256, 1, 0, 1, 1, 1024)
    );
    for len in 0..6 {
        assert!(input::parse(&valid[..len], "1", "1").is_err());
    }
    for (index, value) in [
        (1, "unknown"),
        (2, "abc"),
        (2, "-1"),
        (3, "0"),
        (3, "2147483648"),
        (4, "abc"),
        (5, "0"),
    ] {
        let mut args = valid.clone();
        args[index] = value.into();
        assert!(input::parse(&args, "1", "1").is_err());
    }
    for (workers, work) in [("0", "1"), ("1", "0"), ("abc", "1"), ("1", "-1")] {
        assert!(input::parse(&valid, workers, work).is_err());
    }
    let mut overflow = valid.clone();
    overflow[4] = usize::MAX.to_string();
    assert_eq!(
        input::parse(&overflow, "1", "1").err(),
        Some("warmup plus measured cycles exceeds usize")
    );
}
