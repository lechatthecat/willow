#![allow(
    clippy::unwrap_used,
    reason = "Standalone runtime measurement and acceptance fixtures fail fast like tests"
)]
#![no_main]

use willow_runtime::gc::willow_gc_collect;
use willow_runtime::gc_telemetry::milestones::{GcStage, snapshot};

#[unsafe(no_mangle)]
pub extern "C" fn willow_user_main() {
    // This single-threaded example observes the synchronous collection through
    // the production snapshot API. Test-only tickets are not a runtime API.
    willow_gc_collect();
    let event = snapshot();
    assert_ne!(event.epoch, 0);
    assert_eq!(event.aborted, 0);
    assert_eq!(event.stage, GcStage::Quiescent as u32);
    for stage in [
        GcStage::MarkComplete,
        GcStage::SweepComplete,
        GcStage::Quiescent,
    ] {
        println!(
            "epoch={} stage={stage:?} mark_ns={} sweep_ns={} quiescent_ns={}",
            event.epoch, event.mark_complete_ns, event.sweep_complete_ns, event.quiescent_ns
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn __willow_static_init() {}
