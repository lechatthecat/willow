//! Reference locals live across suspensions under GC stress and parallel
//! workers. Task frames are old-region objects addressed by payload start,
//! so stores into their slots reuse the inline header-flag barrier filter of
//! object field stores.
//!
//! Perspectives covered here and by `tests/regressions/async_frame_store.wi`:
//! 1. young value into a frame slot across awaits (`repeated_stores`);
//! 2. a young chain built through one slot stays reachable;
//! 3. minor collections between stores clear and re-arm the remembered flag;
//! 4. class, String, Option and Array locals in frames (`shapes`);
//! 5. Option::None (null-like) and Some stores;
//! 6. values stored after the frame was remembered survive a minor collection;
//! 7. parallel workers storing into their own frames (`build`);
//! 8. stores during concurrent major marking (SATB deletions);
//! 9. debug build; 10. release build;
//! 11. `WILLOW_GC_STRESS=all`; 12. `minor`; 13. `relocate`;
//! 14. `WILLOW_GC_VERIFY_BARRIER` (remembered-set completeness);
//! 15. barrier verification under minor stress;
//! 16. four workers with a one-poll task budget (frequent migration);
//! 17. barrier verification with four workers during marking.

use super::support::*;
use std::time::Duration;

const EXAMPLE_OUTPUT: &str = "201200\n106\n1835976\n";

#[test]
fn async_frame_store_example_in_debug_release_and_gc_stress() {
    let source = include_str!("../../tests/regressions/async_frame_store.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_gc_stress(source),
        compile_and_run_gc_stress_mode(source, "minor"),
        compile_and_run_gc_stress_mode(source, "relocate"),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, EXAMPLE_OUTPUT);
    }
}

#[test]
fn async_frame_store_example_passes_barrier_verification() {
    let source = include_str!("../../tests/regressions/async_frame_store.wi");
    for env in [
        &[("WILLOW_GC_VERIFY_BARRIER", "1")][..],
        &[
            ("WILLOW_GC_VERIFY_BARRIER", "1"),
            ("WILLOW_GC_STRESS", "minor"),
        ][..],
        &[("WILLOW_WORKERS", "4"), ("WILLOW_TASK_BUDGET", "1")][..],
        &[("WILLOW_WORKERS", "4"), ("WILLOW_GC_VERIFY_BARRIER", "1")][..],
    ] {
        let (out, ok) = compile_and_run_with_runtime_env(source, env, Duration::from_secs(120));
        assert!(ok, "{env:?}: {out}");
        assert_eq!(out, EXAMPLE_OUTPUT, "{env:?}");
    }
}
