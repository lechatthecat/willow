use super::*;
use std::ffi::OsString;
use std::process::Command;

const CHILD: &str = "WILLOW_DIAGNOSTIC_SETTINGS_TEST_CASE";

thread_local! {
    static STRESS_CLASSIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn record_stress_classification() {
    STRESS_CLASSIFICATIONS.with(|count| count.set(count.get() + 1));
}

fn classifications() -> usize {
    STRESS_CLASSIFICATIONS.with(std::cell::Cell::get)
}

#[test]
fn stress_membership_preserves_all_supported_combinations() {
    let names = ["alloc", "minor", "relocate", "await", "scheduler", "all"];
    for selected in 0..64 {
        let mut tokens = vec!["unknown", "", "ALLoC", " alligator ", "不明"];
        for (index, name) in names.iter().enumerate() {
            if selected & (1 << index) != 0 {
                tokens.extend([name, name]);
            }
        }
        let modes = parse_gc_stress_modes(&tokens.join(", \t"));
        let all = selected & 32 != 0;
        for (index, kind) in [
            StressKind::Alloc,
            StressKind::Minor,
            StressKind::Relocate,
            StressKind::Await,
            StressKind::Scheduler,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(modes.enabled(kind), all || selected & (1 << index) != 0);
        }
        assert_eq!(
            modes.enabled(StressKind::MinorOrRelocate),
            all || selected & 6 != 0
        );
        assert_eq!(modes.verifies_publication(), selected != 0);
    }
}

#[test]
fn stress_enabled_work_is_independent_of_configured_token_count() {
    use crate::scheduler::scaling_measurements::counting_allocator as allocations;

    assert_eq!(std::mem::size_of::<StressModes>(), 1);
    for tokens in [1, 8, 64, 1024] {
        for repeated in ["unknown,", "alloc,"] {
            let text = format!("{}scheduler", repeated.repeat(tokens));
            let before = classifications();
            let allocated = allocations::thread_allocations();
            let modes = parse_gc_stress_modes(&text);
            assert_eq!(allocations::thread_allocations() - allocated, 0);
            assert_eq!(classifications() - before, tokens + 1);
            let mut configured = RuntimeDiagnostics::new();
            configured.gc_stress_modes = LazyLock::new(StressModes::default);
            *LazyLock::force_mut(&mut configured.gc_stress_modes) = modes;
            configured.initialize_stress();
            // The test-only override mutex lazily allocates its native lock on macOS.
            // Initialize that instrumentation before measuring production membership reads.
            drop(configured.stress_override.lock().unwrap());
            let mut overridden = RuntimeDiagnostics::new();
            overridden.gc_stress_modes = LazyLock::new(|| panic!("override must bypass source"));
            *overridden.stress_override.lock().unwrap() = Some(modes);
            for reads in [1, 8, 64, 1024] {
                for diagnostics in [&configured, &overridden] {
                    let before = classifications();
                    let allocated = allocations::thread_allocations();
                    for _ in 0..reads {
                        assert!(
                            diagnostics.stress_enabled(std::hint::black_box(StressKind::Scheduler))
                        );
                        assert!(
                            !diagnostics.stress_enabled(std::hint::black_box(StressKind::Relocate))
                        );
                    }
                    assert_eq!(classifications() - before, 0);
                    assert_eq!(allocations::thread_allocations() - allocated, 0);
                }
                println!(
                    "stress-membership tokens={} reads={reads} classifications=0 per_owner",
                    tokens + 1
                );
            }
        }
    }
}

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
    "WILLOW_GC_HANDSHAKE_TIMEOUT_SECS",
    "WILLOW_GC_LOG",
    "WILLOW_GC_PROFILE",
    "WILLOW_GC_VERIFY_BARRIER",
    "WILLOW_GC_VERIFY_REGIONS",
    "WILLOW_GC_VERIFY_PUBLICATION",
    "WILLOW_GC_PUBLICATION_STATS",
    "WILLOW_GC_NOTIFY",
    "WILLOW_GC_MEASURE",
    "WILLOW_SCHED_TRACE",
    "WILLOW_TASK_TRACE",
    "WILLOW_GC_TRACE_VERSION",
    "WILLOW_GC_STRESS",
    "WILLOW_GC_VERIFY_NO_PIN",
    "WILLOW_GC_TRACE",
    "WILLOW_GC_TRACE_CAPACITY",
    "WILLOW_GC_STOP_TRACE_CAPACITY",
];

fn check(case: usize) {
    let present = case != 0;
    let unicode = present && case != 10;
    let one = case == 3;
    assert_eq!(
        *crate::runtime::current().diagnostics.publication_stats,
        one
    );
    assert_eq!(
        crate::runtime::current()
            .diagnostics
            .publication_verifier_enabled(),
        present
    );
    // Test runtimes explicitly enable barrier counters; fresh diagnostic owners follow the flag.
    assert_eq!(RuntimeDiagnostics::new().barrier_counting(), present);
    let expected = Presence {
        os: present,
        unicode,
        one,
    };
    let version = match case {
        5 => 2,
        6 => 3,
        7 => 4,
        _ => 1,
    };
    let capacity = match case {
        3 => Some(1),
        5 => Some(2),
        6 => Some(3),
        7 => Some(4),
        _ => None,
    };
    let timeout = match case {
        2 => None,
        3 => Some(1),
        5 => Some(2),
        6 => Some(3),
        7 => Some(4),
        9 => Some(524289),
        _ => Some(120),
    }
    .map(std::time::Duration::from_secs);
    let modes = if case == 8 {
        parse_gc_stress_modes("alloc,relocate")
    } else {
        StressModes::default()
    };
    for reads in [1, 8, 64, 1024] {
        for _ in 0..reads {
            assert_eq!(
                *crate::runtime::current().diagnostics.gc_handshake_timeout,
                timeout
            );
            assert_eq!(*crate::runtime::current().diagnostics.gc_log, expected);
            assert_eq!(*crate::runtime::current().diagnostics.gc_profile, expected);
            assert_eq!(
                *crate::runtime::current().diagnostics.verify_barrier,
                expected
            );
            assert_eq!(
                *crate::runtime::current().diagnostics.verify_regions,
                unicode
            );
            assert_eq!(*crate::runtime::current().diagnostics.gc_notify, one);
            assert_eq!(*crate::runtime::current().diagnostics.gc_measure, one);
            assert_eq!(*crate::runtime::current().diagnostics.sched_trace, present);
            assert_eq!(*crate::runtime::current().diagnostics.task_trace, present);
            assert_eq!(
                *crate::runtime::current().diagnostics.gc_verify_no_pin,
                present && case != 1 && case != 2
            );
            assert_eq!(
                *crate::runtime::current().diagnostics.gc_trace_version,
                version
            );
            assert_eq!(
                crate::runtime::current().diagnostics.trace_stops(),
                version >= 2
            );
            assert_eq!(
                crate::runtime::current().diagnostics.trace_milestones(),
                version >= 3
            );
            assert_eq!(
                crate::runtime::current().diagnostics.trace_observations(),
                version == 4
            );
            assert_eq!(
                crate::runtime::current().diagnostics.gc_observations(),
                one || version == 4
            );
            assert_eq!(
                *crate::runtime::current().diagnostics.gc_trace_capacity,
                if case == 0 { Some(4096) } else { capacity }
            );
            assert_eq!(
                crate::diagnostic_settings::stop_trace_capacity(),
                if case == 0 { Some(64) } else { capacity }
            );
            assert_eq!(
                *crate::runtime::current().diagnostics.gc_stress_modes,
                modes
            );
        }
        assert!(std::ptr::eq(
            LazyLock::force(&crate::runtime::current().diagnostics.gc_log),
            LazyLock::get(&crate::runtime::current().diagnostics.gc_log).unwrap()
        ));
    }
    assert_eq!(
        gc_trace_path(),
        cases()[case].clone().filter(|v| !v.is_empty())
    );
}

#[test]
fn private_runtime_barrier_diagnostic_sources_are_independent() {
    let mut first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let mut second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    second.diagnostics.verify_barrier = LazyLock::new(|| Presence::parse(Some(OsStr::new("1"))));
    first.diagnostics.verify_barrier = LazyLock::new(|| Presence::parse(None));
    std::thread::scope(|scope| {
        for owner in [&first, &second] {
            scope.spawn(crate::runtime::serving(move || {
                for _ in 0..1024 {
                    let _ = *owner.diagnostics.verify_barrier;
                }
            }));
        }
    });
    assert!(!first.diagnostics.verify_barrier.os);
    assert!(second.diagnostics.verify_barrier.one);
    assert!(LazyLock::get(&first.gc).is_none());
    assert!(LazyLock::get(&second.gc).is_none());
}

#[test]
fn private_runtime_gc_diagnostics_preserve_independent_lazy_sources() {
    let mut first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let mut second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    first.diagnostics.gc_log = LazyLock::new(|| Presence::parse(None));
    first.diagnostics.gc_profile = LazyLock::new(|| Presence::parse(None));
    first.diagnostics.verify_regions = LazyLock::new(|| false);
    second.diagnostics.gc_log = LazyLock::new(|| Presence::parse(Some(OsStr::new("1"))));
    second.diagnostics.gc_profile = LazyLock::new(|| Presence::parse(Some(OsStr::new("1"))));
    second.diagnostics.verify_regions = LazyLock::new(|| true);
    std::thread::scope(|scope| {
        for (owner, enabled) in [(&first, false), (&second, true)] {
            scope.spawn(crate::runtime::serving(move || {
                for _ in 0..1024 {
                    assert_eq!(owner.diagnostics.gc_log.os, enabled);
                    assert_eq!(owner.diagnostics.gc_profile.one, enabled);
                    assert_eq!(*owner.diagnostics.verify_regions, enabled);
                }
                assert!(LazyLock::get(&owner.gc).is_none());
            }));
        }
    });
}

#[test]
fn private_runtime_trace_settings_keep_sources_and_owned_modes_separate() {
    let mut first = RuntimeDiagnostics::new();
    let mut second = RuntimeDiagnostics::new();
    for (owner, source) in [
        (&mut first, (|| false) as fn() -> bool),
        (&mut second, (|| true) as fn() -> bool),
    ] {
        owner.gc_notify = LazyLock::new(source);
        owner.gc_measure = LazyLock::new(source);
        owner.sched_trace = LazyLock::new(source);
        owner.task_trace = LazyLock::new(source);
        owner.gc_verify_no_pin = LazyLock::new(source);
    }
    first.gc_trace_version = LazyLock::new(|| 1);
    second.gc_trace_version = LazyLock::new(|| 4);
    first.gc_stress_modes = LazyLock::new(|| parse_gc_stress_modes("minor"));
    second.gc_stress_modes = LazyLock::new(|| parse_gc_stress_modes("scheduler"));
    first.initialize_stress();
    second.initialize_stress();
    std::thread::scope(|scope| {
        for (owner, expected) in [(&first, false), (&second, true)] {
            scope.spawn(crate::runtime::serving(move || {
                for _ in 0..64 {
                    for flag in [
                        &owner.gc_notify,
                        &owner.gc_measure,
                        &owner.sched_trace,
                        &owner.task_trace,
                        &owner.gc_verify_no_pin,
                    ] {
                        assert_eq!(**flag, expected);
                    }
                }
            }));
        }
    });
    assert_eq!(*first.gc_trace_version, 1);
    assert_eq!(*second.gc_trace_version, 4);
    assert!(first.stress_enabled(StressKind::Minor));
    assert!(!first.stress_enabled(StressKind::Scheduler));
    assert!(second.stress_enabled(StressKind::Scheduler));
    assert!(!second.stress_enabled(StressKind::Minor));
}

#[test]
fn private_runtime_derived_trace_flags_follow_their_own_sources() {
    let mut first = RuntimeDiagnostics::new();
    let mut second = RuntimeDiagnostics::new();
    first.gc_trace_version = LazyLock::new(|| 1);
    first.gc_measure = LazyLock::new(|| false);
    second.gc_trace_version = LazyLock::new(|| 4);
    second.gc_measure = LazyLock::new(|| true);
    std::thread::scope(|scope| {
        for (owner, expected) in [(&first, false), (&second, true)] {
            scope.spawn(crate::runtime::serving(move || {
                for _ in 0..1024 {
                    assert_eq!(owner.trace_stops(), expected);
                    assert_eq!(owner.trace_milestones(), expected);
                    assert_eq!(owner.trace_observations(), expected);
                    assert_eq!(owner.gc_observations(), expected);
                }
            }));
        }
    });
    // Derived flags retain their first-use result even if a fixture replaces a source.
    first.gc_trace_version = LazyLock::new(|| 4);
    assert!(!first.trace_stops());
    assert!(second.trace_stops());
}

#[test]
fn private_runtime_history_limits_and_timeout_are_independent() {
    let mut first = RuntimeDiagnostics::new();
    let mut second = RuntimeDiagnostics::new();
    first.gc_trace_capacity = LazyLock::new(|| Some(17));
    first.gc_handshake_timeout = LazyLock::new(|| None);
    second.gc_trace_capacity = LazyLock::new(|| None);
    second.gc_handshake_timeout = LazyLock::new(|| Some(std::time::Duration::from_secs(7)));
    assert!(LazyLock::get(&first.gc_trace_capacity).is_none());
    std::thread::scope(|scope| {
        for (owner, capacity, timeout) in [
            (&first, Some(17), None),
            (&second, None, Some(std::time::Duration::from_secs(7))),
        ] {
            scope.spawn(crate::runtime::serving(move || {
                for _ in 0..1024 {
                    assert_eq!(*owner.gc_trace_capacity, capacity);
                    assert_eq!(*owner.gc_handshake_timeout, timeout);
                }
            }));
        }
    });
    drop(first);
    assert_eq!(
        *second.gc_handshake_timeout,
        Some(std::time::Duration::from_secs(7))
    );
}

#[test]
fn private_stress_overrides_do_not_change_other_runtime_settings() {
    std::thread::scope(|scope| {
        for (mode, kind) in [
            ("minor", StressKind::Minor),
            ("relocate", StressKind::Relocate),
        ] {
            scope.spawn(crate::runtime::serving(move || {
                let first = RuntimeDiagnostics::new();
                let second = RuntimeDiagnostics::new();
                *first.stress_override.lock().unwrap() = Some(parse_gc_stress_modes(mode));
                *second.stress_override.lock().unwrap() = Some(StressModes::default());
                assert!(first.stress_enabled(kind));
                assert!(!second.stress_enabled(kind));
                assert!(!first.stress_enabled(StressKind::Alloc));
                *first.stress_override.lock().unwrap() = Some(parse_gc_stress_modes("all"));
                assert!(first.stress_enabled(StressKind::Alloc));
                assert!(!second.stress_enabled(StressKind::Alloc));
            }));
        }
    });
}

#[test]
fn derived_diagnostics_share_cached_sources() {
    let mut diagnostics = RuntimeDiagnostics::new();
    diagnostics.verify_barrier = LazyLock::new(|| Presence::parse(None));
    assert!(!diagnostics.barrier_counting());
    diagnostics.verify_barrier = LazyLock::new(|| Presence::parse(Some(OsStr::new("1"))));
    assert!(
        !diagnostics.barrier_counting(),
        "derived value stays cached"
    );
}

#[test]
fn publication_stress_implication_without_explicit_flag() {
    const CHILD: &str = "WILLOW_PUBLICATION_SETTINGS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        // Increasing input/read counts: one parsed source and one derived result.
        // Replacing all modes after initialization must never trigger a rescan.
        for count in [1, 8, 64, 1024] {
            let source = format!("{}alloc", "unknown,".repeat(count - 1));
            let modes = parse_gc_stress_modes(&source);
            assert_eq!(modes, parse_gc_stress_modes("alloc"));
            let mut diagnostics = RuntimeDiagnostics::new();
            *LazyLock::force_mut(&mut diagnostics.gc_stress_modes) = modes;
            assert!(diagnostics.publication_verifier_enabled());
            *LazyLock::force_mut(&mut diagnostics.gc_stress_modes) = StressModes::default();
            for _ in 0..count {
                assert!(diagnostics.publication_verifier_enabled());
            }
        }
        for (mode, expected) in [
            ("all", true),
            ("alloc", true),
            ("await", true),
            ("minor", true),
            ("relocate", true),
            ("scheduler", true),
            ("unknown", false),
        ] {
            let mut diagnostics = RuntimeDiagnostics::new();
            *LazyLock::force_mut(&mut diagnostics.gc_stress_modes) = parse_gc_stress_modes(mode);
            assert_eq!(
                diagnostics.publication_verifier_enabled(),
                expected,
                "{mode}"
            );
            *LazyLock::force_mut(&mut diagnostics.gc_stress_modes) = StressModes::default();
            assert_eq!(
                diagnostics.publication_verifier_enabled(),
                expected,
                "cached {mode}"
            );
        }
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "diagnostic_settings::tests::publication_stress_implication_without_explicit_flag",
        ])
        .env(CHILD, "1")
        .env_remove("WILLOW_GC_VERIFY_PUBLICATION")
        .env_remove("WILLOW_GC_STRESS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stress_startup_samples_once_and_publishes_to_workers() {
    const CHILD: &str = "WILLOW_STRESS_STARTUP_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let owner = crate::runtime::current();
        let before = classifications();
        // SAFETY: this subprocess has no live heap, roots, or worker threads.
        unsafe { crate::gc::willow_gc_init() };
        assert_eq!(classifications() - before, 3);
        assert!(owner.diagnostics.stress_enabled(StressKind::Alloc));
        assert!(owner.diagnostics.stress_enabled(StressKind::Scheduler));
        assert!(
            !owner
                .diagnostics
                .stress_enabled(StressKind::MinorOrRelocate)
        );
        // SAFETY: this subprocess is still single-threaded; its configuration is cached.
        unsafe { std::env::set_var("WILLOW_GC_STRESS", "minor,relocate") };
        // SAFETY: no allocations or workers have been created since initialization.
        unsafe { crate::gc::willow_gc_init() };
        assert_eq!(classifications() - before, 3);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(crate::runtime::serving(move || {
                    for _ in 0..1024 {
                        assert!(owner.diagnostics.stress_enabled(StressKind::Alloc));
                        assert!(owner.diagnostics.stress_enabled(StressKind::Scheduler));
                        assert!(
                            !owner
                                .diagnostics
                                .stress_enabled(StressKind::MinorOrRelocate)
                        );
                    }
                    assert_eq!(classifications(), 0);
                }));
            }
        });
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "diagnostic_settings::tests::stress_startup_samples_once_and_publishes_to_workers",
        ])
        .env(CHILD, "1")
        .env("WILLOW_GC_STRESS", "alloc,unknown,scheduler")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
