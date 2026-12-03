//! Stopped ownership transfer seals SATB producers; mark work is drained
//! concurrently, then stopped remark publishes phase Inactive.
use super::*;

#[cfg(test)]
pub(super) fn finish(
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    finish_in(crate::runtime::current(), cycle, started)
}

pub(super) fn finish_in(
    owner: &crate::runtime::Runtime,
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    #[cfg(feature = "gc-notification-prototype")]
    if *owner.diagnostics.gc_notify {
        return finish_with_policy_in(
            owner,
            cycle,
            started,
            DRAIN_WAVE_BUDGET,
            std::thread::sleep,
            || {},
            true,
        );
    }
    finish_with_policy_in(
        owner,
        cycle,
        started,
        DRAIN_WAVE_BUDGET,
        std::thread::sleep,
        || {},
        false,
    )
}

/// Tests choose the per-wave drain time, so wave counts do not depend on how
/// fast the test host traces (a debug build is several times slower).
#[cfg(test)]
pub(super) fn finish_with_wave_budget(
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    wave_budget: std::time::Duration,
    wait: impl FnMut(std::time::Duration),
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    finish_with_policy_in(
        crate::runtime::current(),
        cycle,
        started,
        wave_budget,
        wait,
        || {},
        false,
    )
}

#[cfg(test)]
// Separate waiting from policy so contention duration can be tested with
// deterministic virtual waits, without scheduler-dependent timing assertions.
pub(super) fn finish_with_wait(
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    wait: impl FnMut(std::time::Duration),
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    finish_with_hooks(cycle, started, wait, || {})
}

// The first seal and one optimistic recheck are the only normal remark stops.
// Exhaustion then enters separately observed, budgeted Recovery slices. Recovery
// preserves its cursors and resumes mutators between stops; it has no full walk.
pub(crate) const MAX_REMARK_ROUNDS: usize = 3;
pub(super) const MAX_DRAIN_WAVES: usize = 128;
/// Consecutive waves in which no drain completed a work item, no native slice
/// retried and no other drain held work, before closure escalates to the
/// stopped path. Nothing can change such a wave's outcome except an owner that
/// only a stop makes visible, so waiting longer cannot help. Native Retry
/// contention is progress that a lock holder can release; it keeps the paced
/// `MAX_DRAIN_WAVES` allowance before Recovery's own per-cursor allowance.
pub(super) const MAX_STALLED_DRAIN_WAVES: usize = 8;
/// Collector drain time per wave. A wave keeps claiming 256-item drains while
/// they make progress, so queued closure work is not paced at 256 items per
/// wait; the CPU spent is then repaid before the next unfinished wave.
const DRAIN_WAVE_BUDGET: std::time::Duration = std::time::Duration::from_millis(1);
const DRAIN_WAVE_ITEMS: usize = 256;

/// Per-cycle closure wave outcomes. The collector counts locally and publishes
/// once when closure returns, so waves pay no shared-counter traffic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ClosureWaves {
    /// Drain waves run (each ends with one closure predicate check).
    pub(super) waves: u64,
    /// Bounded collector drains, including continuations within a wave.
    pub(super) drains: u64,
    /// Waves whose check found queued work outstanding.
    pub(super) queue_pending: u64,
    /// Waves whose queue was drained while another drain still held work.
    pub(super) active_drains: u64,
    /// Waves whose optimistic remark election failed (ownership or
    /// generation churn, or a source refilled after the check).
    pub(super) candidate_rejected: u64,
    /// Remark recheck stops that rejected the candidate under the stop.
    pub(super) recheck_rejected: u64,
    /// Waves with no completed work, Retry or other drain (see
    /// `MAX_STALLED_DRAIN_WAVES`); a closure that finds everything already
    /// drained counts its single wave here too.
    pub(super) stalled: u64,
    /// 1 when closure escalated after `MAX_STALLED_DRAIN_WAVES`.
    pub(super) stall_escalations: u64,
    /// 1 when closure used every `MAX_DRAIN_WAVES` wave.
    pub(super) cap_exhausted: u64,
}

impl ClosureWaves {
    fn add(&mut self, other: Self) {
        self.waves += other.waves;
        self.drains += other.drains;
        self.queue_pending += other.queue_pending;
        self.active_drains += other.active_drains;
        self.candidate_rejected += other.candidate_rejected;
        self.recheck_rejected += other.recheck_rejected;
        self.stalled += other.stalled;
        self.stall_escalations += other.stall_escalations;
        self.cap_exhausted += other.cap_exhausted;
    }
}

// Publishes on every return, including the stopped-fallback and unwind paths.
struct WaveRecorder<'a> {
    cycle: &'a ConcurrentCycle,
    counts: ClosureWaves,
}

impl Drop for WaveRecorder<'_> {
    fn drop(&mut self) {
        self.cycle
            .closure_waves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add(self.counts);
    }
}

#[cfg(test)]
#[path = "mark_closure_poison_tests.rs"]
mod poison_tests;

// Queue outstanding counts private segments and work in hand. Flushing once
// at the seal makes hidden jobs stealable; the election does not repeatedly
// scan worker slots or mutator buffers. Ownership covers pre-enqueue claims,
// root enumeration and metadata merges after the last queue item completes.
fn request_remark(cycle: &ConcurrentCycle) -> bool {
    request_remark_with(cycle, cycle.satb_shards.is_drained())
}

/// Optimistic election while mutators run. The first stopped seal reopened
/// private publication, so shards are not drained here; the recheck stop
/// reseals them and elects again with [`request_remark`] before completion.
fn request_remark_candidate(cycle: &ConcurrentCycle) -> bool {
    request_remark_with(cycle, true)
}

fn request_remark_with(cycle: &ConcurrentCycle, sources_sealed: bool) -> bool {
    let generation = cycle.termination.sample();
    let publication = cycle.queue.publication_generation();
    cycle.termination.request(
        generation,
        cycle.closing.load(Ordering::Acquire)
            && sources_sealed
            && cycle.queue.current_epoch() == cycle.mark_epoch
            && cycle.queue.snapshot().is_drained()
            && cycle.active_drains.load(Ordering::Acquire) == 0
            && cycle.queue.publication_generation() == publication,
    )
}

fn require_stopped_completion(
    cycle: &ConcurrentCycle,
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    cycle
        .stopped_completion_required
        .store(true, Ordering::Release);
    None
}

#[cfg(test)]
pub(super) fn finish_with_hooks(
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    wait: impl FnMut(std::time::Duration),
    before_recheck: impl FnMut(),
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    finish_with_policy(cycle, started, wait, before_recheck, false)
}

#[cfg(test)]
pub(super) fn finish_with_policy(
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    wait: impl FnMut(std::time::Duration),
    before_recheck: impl FnMut(),
    notification: bool,
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    finish_with_policy_in(
        crate::runtime::current(),
        cycle,
        started,
        DRAIN_WAVE_BUDGET,
        wait,
        before_recheck,
        notification,
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "one mark-closure protocol keeps drain budgets, source sealing and stopped re-election beside heap-lock and barrier transitions, making every fallback and successful sweep handoff auditable"
)]
fn finish_with_policy_in(
    owner: &crate::runtime::Runtime,
    cycle: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    wave_budget: std::time::Duration,
    mut wait: impl FnMut(std::time::Duration),
    mut before_recheck: impl FnMut(),
    notification: bool,
) -> Option<(crate::gc_telemetry::MarkWork, sweep::SweepPlan)> {
    #[cfg(not(any(test, feature = "gc-notification-prototype")))]
    let _ = notification;
    if !seal_closing_sources_in(owner, cycle) {
        return require_stopped_completion(cycle);
    }
    let mut remark_rounds = 1;
    let mut recorder = WaveRecorder {
        cycle,
        counts: ClosureWaves::default(),
    };
    let mut progress = mark_progress(cycle);
    let mut stalled_waves = 0;
    for wave in 0..MAX_DRAIN_WAVES {
        minor::service_pending_in(owner);
        if cycle_wait::take_recovery_request(&owner.gc) {
            return require_stopped_completion(cycle);
        }
        if cycle.worker_failed.load(Ordering::Acquire)
            || !cycle
                .deferred
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            return None; // Explicit stopped native-hook/failure fallback.
        }
        let wave_start = std::time::Instant::now();
        let cpu_start = crate::gc_telemetry::workers::thread_cpu_ns();
        // Tests can disable the clock without inventing a large real deadline.
        #[cfg(test)]
        let deadline = (wave_budget != std::time::Duration::MAX).then(|| wave_start + wave_budget);
        #[cfg(not(test))]
        let deadline = Some(wave_start + wave_budget);
        recorder.counts.waves += 1;
        // Keep claiming while drains complete items and wave time remains.
        // Items, not bytes: a zero-slot native continuation is progress too.
        // A drain without items (nothing claimable, an admitted assist owns
        // progress), any native Retry contention or a minor request ends the
        // wave at once, so contended slices keep one paced drain per wave.
        loop {
            recorder.counts.drains += 1;
            let retries = cycle.native_retries.load(Ordering::Acquire);
            let (items, _) = cycle.drain_checked_items_until_in(owner, DRAIN_WAVE_ITEMS, deadline);
            if items == 0
                || cycle.native_retries.load(Ordering::Acquire) != retries
                || cycle.queue.snapshot().is_drained()
                || minor::requested(&owner.gc)
                || deadline.is_some_and(|end| std::time::Instant::now() >= end)
            {
                break;
            }
        }
        // Repay this collector's measured CPU before another unfinished wave.
        // Missing/regressing CPU samples use elapsed wall time conservatively.
        // The 1ms floor also bounds empty-reader polling and fast Retry work.
        let repayment = cpu_start
            .zip(crate::gc_telemetry::workers::thread_cpu_ns())
            .and_then(|(start, end)| end.checked_sub(start))
            .map(std::time::Duration::from_nanos)
            .unwrap_or_else(|| wave_start.elapsed());
        let delay = repayment.max(std::time::Duration::from_millis(1));
        // Sample after our own drain publishes, before checking idle sources.
        // Owners bracket queue publication and the final reader/accounting merge.
        #[cfg(any(test, feature = "gc-notification-prototype"))]
        let generation = cycle.termination.sample();
        let queue_pending = !cycle.queue.snapshot().is_drained();
        let others_draining = cycle.active_drains.load(Ordering::Acquire) != 0;
        // No work item or mark byte completed and no native slice retried
        // anywhere since the previous wave, and no other drain can be about to publish.
        let now = mark_progress(cycle);
        let stalled = now == progress && !others_draining;
        progress = now;
        if stalled {
            recorder.counts.stalled += 1;
            stalled_waves += 1;
        } else {
            stalled_waves = 0;
        }
        if queue_pending || others_draining {
            if queue_pending {
                recorder.counts.queue_pending += 1;
            } else {
                recorder.counts.active_drains += 1;
            }
            RuntimeWaitObservation::reader_wait(|| {
                (
                    &owner.gc.wait_observation,
                    cycle.active_drains.load(Ordering::Acquire) != 0,
                )
            });
            if stalled_waves == MAX_STALLED_DRAIN_WAVES {
                recorder.counts.stall_escalations += 1;
                return require_stopped_completion(cycle);
            }
            if wave + 1 == MAX_DRAIN_WAVES {
                recorder.counts.cap_exhausted += 1;
                return require_stopped_completion(cycle);
            }
            #[cfg(any(test, feature = "gc-notification-prototype"))]
            if notification && cycle.queue.snapshot().is_drained() {
                // Notifications cannot forgive CPU already consumed. Only the
                // idle remainder is interruptible; runnable Retry work retains
                // its original 1ms pacing and recovery bounds.
                wait(repayment);
                cycle
                    .termination
                    .wait_for_change(generation, delay.saturating_sub(repayment));
                continue;
            }
            wait(delay);
            continue;
        }
        if remark_rounds >= MAX_REMARK_ROUNDS - 1 {
            return require_stopped_completion(cycle);
        }
        cycle.termination.restart();
        if !request_remark_candidate(cycle) {
            recorder.counts.candidate_rejected += 1;
            if stalled_waves == MAX_STALLED_DRAIN_WAVES {
                recorder.counts.stall_escalations += 1;
                return require_stopped_completion(cycle);
            }
            if wave + 1 == MAX_DRAIN_WAVES {
                recorder.counts.cap_exhausted += 1;
                return require_stopped_completion(cycle);
            }
            wait(delay);
            continue;
        }
        sweep::publish_regions_concurrently_in(owner, cycle);
        before_recheck();
        cycle
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .transition(old_cycle::Phase::RemarkRequested);
        remark_rounds += 1;
        let finished = safepoint::with_stw_in(
            owner,
            crate::gc_telemetry::stops::StopReason::Remark,
            |coord, stop_work| {
                cycle
                    .phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .transition(old_cycle::Phase::RemarkSTW);
                let mut budget =
                    old_cycle::RemarkBudget::configured(crate::gc_telemetry::timestamp_ns());
                let mut state = owner
                    .gc
                    .heap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                owner.gc.mark_phase().store(2, Ordering::Release);
                // Reseal the private buffers reopened by the previous seal and
                // drain them (and heap-locked fallback entries) before the
                // election: buffered values that are not yet claimed become
                // queue work and reject the candidate. A budget-rejected
                // transfer keeps the shards sealed and the untouched entries
                // for the stopped completion's authoritative seal.
                let sealed = cycle
                    .satb_shards
                    .seal_stopped_bounded(coord, &mut budget, |values| {
                        cycle.enqueue_satb_batch(values)
                    })
                    && state.satb.flush_all_bounded(coord, &mut budget, |values| {
                        cycle.enqueue_satb_batch(values)
                    });
                // Owners are parked (enrolled) or find the shards sealed under
                // their buffer lock and wait for this heap lock (unenrolled), so
                // no publication can follow the drain until the phase changes.
                let reopen = |cycle: &ConcurrentCycle| {
                    if sealed {
                        reopen_buffers_stopped(coord, cycle);
                    }
                };
                // Rendezvous publications can invalidate the optimistic
                // candidate. Elect again under the stopped producer boundary.
                cycle.termination.restart();
                if sealed && request_remark(cycle) && cycle.termination.requested() {
                    // Read exception state after the reader acquire. A finishing drain
                    // can merge a deferred hook just before dropping its reader count.
                    if cycle.worker_failed.load(Ordering::Acquire)
                        || !cycle
                            .deferred
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_empty()
                    {
                        reopen(cycle);
                        owner.gc.mark_phase().store(1, Ordering::Release);
                        cycle
                            .phase
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .transition(old_cycle::Phase::ConcurrentMark);
                        return None;
                    }
                    // Engine merges precede active_drains reaching zero. Every mutator
                    // publication after the seal requires this heap lock, so empty
                    // cannot be invalidated between the check and the phase transition.
                    // A late empty assist may enroll but cannot acquire an object after
                    // end_epoch().
                    #[cfg(debug_assertions)]
                    {
                        let mut error = None;
                        for &address in cycle
                            .unindexed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .iter()
                        {
                            if !budget.reserve(
                                1,
                                std::mem::size_of::<usize>() as u64,
                                crate::gc_telemetry::timestamp_ns(),
                            ) {
                                cycle.termination.restart();
                                reopen(cycle);
                                owner.gc.mark_phase().store(1, Ordering::Release);
                                cycle
                                    .phase
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .transition(old_cycle::Phase::ConcurrentMark);
                                return None;
                            }
                            error =
                                validate_payload_pointer_locked(&state, address as *mut u8).err();
                            if error.is_some() {
                                break;
                            }
                        }
                        if let Some(message) = error {
                            drop(state); // Invalid user roots must not poison the heap.
                            crate::gc_telemetry::failure_record::emit_in(
                                owner,
                                "invariant",
                                &message,
                            );
                            panic!(
                                "willow gc: invalid GC pointer in concurrent closure: {message}"
                            );
                        }
                    }
                    let mut work = *cycle
                        .work
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    work.mark_ns = crate::gc_telemetry::elapsed_ns(started);
                    // Rejected metadata chunks leave both barrier and allocation
                    // coloring active. Partially published sweep flags only retain
                    // extra objects; no free storage is exposed before success.
                    let Some(plan) = sweep::prepare_bounded_in(
                        owner,
                        &mut state,
                        cycle.clone(),
                        &mut budget,
                        stop_work,
                    ) else {
                        cycle.termination.restart();
                        reopen(cycle);
                        owner.gc.mark_phase().store(1, Ordering::Release);
                        cycle
                            .phase
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .transition(old_cycle::Phase::ConcurrentMark);
                        return None;
                    };
                    owner.gc.mark_phase().store(0, Ordering::Release);
                    marking::set_concurrent_cycle_in(&owner.gc, &mut state, None);
                    assert_eq!(
                        cycle.queue.end_epoch(),
                        0,
                        "concurrent closure lost a publisher"
                    );
                    cycle
                        .phase
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .transition(old_cycle::Phase::Sweep);
                    owner
                        .telemetry
                        .milestones
                        .reached(crate::gc_telemetry::GcStage::MarkComplete);
                    return Some((work, plan));
                }
                cycle.termination.restart();
                reopen(cycle);
                owner.gc.mark_phase().store(1, Ordering::Release);
                cycle
                    .phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .transition(old_cycle::Phase::ConcurrentMark);
                None
            },
        );
        if finished.is_some()
            || cycle.worker_failed.load(Ordering::Acquire)
            || !cycle
                .deferred
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            return finished;
        }
        recorder.counts.recheck_rejected += 1;
        if remark_rounds >= MAX_REMARK_ROUNDS - 1 {
            return require_stopped_completion(cycle);
        }
        wait(delay);
    }
    recorder.counts.cap_exhausted += 1;
    require_stopped_completion(cycle)
}

/// Enter closure and run its first stop: seal and transfer every SATB source
/// into the queue, then reopen private buffers for the rest of the closing
/// epoch. Returns false when the remark budget rejected the transfer; the
/// shards then stay sealed and publication revoked for stopped completion.
pub(super) fn seal_closing_sources_in(
    owner: &crate::runtime::Runtime,
    cycle: &Arc<ConcurrentCycle>,
) -> bool {
    // Owners continue publishing their own buffers at safepoints/unregister.
    // Until the stopped seal below, closing redirects deletion publications
    // to the queue under the heap lock; foreign buffers are inspected only at
    // that COORD boundary, which then reopens the drained private buffers.
    cycle.close();
    // Preserve the first-slice stopped boundary, with no buffered graph work.
    cycle
        .phase
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .transition(old_cycle::Phase::RemarkRequested);
    safepoint::with_stw_in(
        owner,
        crate::gc_telemetry::stops::StopReason::Remark,
        |coord, _| {
            let mut budget =
                old_cycle::RemarkBudget::configured(crate::gc_telemetry::timestamp_ns());
            cycle
                .phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .transition(old_cycle::Phase::RemarkSTW);
            owner.gc.mark_phase().store(2, Ordering::Release);
            let mut state = owner
                .gc
                .heap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let transferred =
                cycle
                    .satb_shards
                    .seal_stopped_bounded(coord, &mut budget, |values| {
                        cycle.enqueue_satb_batch(values)
                    })
                    && state.satb.flush_all_bounded(coord, &mut budget, |values| {
                        cycle.enqueue_satb_batch(values)
                    });
            drop(state);
            cycle.queue.flush_all_locals();
            if transferred {
                // Every owner is stopped and every buffer drained: closing
                // stores now batch in private buffers (O(S / capacity) shared
                // publications for S stores) instead of serializing on the
                // heap lock. Each recheck stop reseals before its election.
                reopen_buffers_stopped(coord, cycle);
            }

            owner.gc.mark_phase().store(1, Ordering::Release);
            if !budget.reserve(0, 0, crate::gc_telemetry::timestamp_ns()) {
                cycle.termination.restart();
            }
            cycle
                .phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .transition(old_cycle::Phase::ConcurrentMark);
            transferred
        },
    )
}

/// Resume private SATB publication for the rest of a closing epoch. Requires
/// the stopped boundary that drained every shard buffer; the cycle must still
/// be closing, and a revoked stopped completion never reopens.
fn reopen_buffers_stopped(coord: &GcCoord, cycle: &ConcurrentCycle) {
    debug_assert!(cycle.closing.load(Ordering::Acquire));
    debug_assert!(!cycle.recovering.load(Ordering::Acquire));
    cycle.satb_shards.reopen_stopped(coord);
    cycle.buffers_revoked.store(false, Ordering::Release);
}

/// Completed work items and mark bytes from every drain, and native Retry
/// results so far. Every traced object, native or bitmap slice (including a
/// zero-slot continuation) counts one completed item.
fn mark_progress(cycle: &ConcurrentCycle) -> (u64, u64, u64) {
    let work = cycle
        .work
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (
        work.objects,
        work.marked_bytes
            .saturating_add(work.scanned_bytes)
            .saturating_add(work.descriptor_bytes),
        cycle.native_retries.load(Ordering::Acquire),
    )
}

/// Recovery keeps the original SATB epoch alive. Only ownership transfer and
/// publication run stopped; graph work (including native slices) runs resumed.
/// A fixed reserve independent of normal remark tuning guarantees that tiny
/// diagnostic settings cannot force an unbounded authoritative fallback.
pub(super) const RECOVERY_SLOTS: u64 = 256;
pub(super) const RECOVERY_BYTES: u64 = 16 * 1024;
/// Maximum consecutive Retry results at one native cursor during recovery.
/// Each admitted retry is separated by a resumed 1 ms collector wait.
pub(super) const MAX_NATIVE_RECOVERY_RETRIES: usize = 128;

#[cfg(test)]
pub(super) fn finish_stopped(
    marking: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
) -> (
    crate::gc_telemetry::MarkWork,
    Option<sweep::SweepPlan>,
    usize,
) {
    finish_stopped_in(crate::runtime::current(), marking, started)
}

pub(super) fn finish_stopped_in(
    owner: &crate::runtime::Runtime,
    marking: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
) -> (
    crate::gc_telemetry::MarkWork,
    Option<sweep::SweepPlan>,
    usize,
) {
    finish_recovery_with_wait_in(owner, marking, started, std::thread::sleep)
}

#[cfg(test)]
pub(super) fn finish_recovery_with_wait(
    marking: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    wait: impl FnMut(std::time::Duration),
) -> (
    crate::gc_telemetry::MarkWork,
    Option<sweep::SweepPlan>,
    usize,
) {
    finish_recovery_with_wait_in(crate::runtime::current(), marking, started, wait)
}

fn finish_recovery_with_wait_in(
    owner: &crate::runtime::Runtime,
    marking: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
    mut wait: impl FnMut(std::time::Duration),
) -> (
    crate::gc_telemetry::MarkWork,
    Option<sweep::SweepPlan>,
    usize,
) {
    if !old_cycle::concurrent_enabled() {
        return finish_feature_off(owner, marking, started);
    }
    marking.recovering.store(true, Ordering::Release);
    marking.close();
    loop {
        // An unwound consumer may have lost its in-hand item. Continuing would
        // collect reachable children; unrestricted legacy retracing is forbidden.
        if marking.worker_failed.load(Ordering::Acquire) {
            crate::failure::fatal_invariant(
                "concurrent GC native tracing failed; bounded recovery cannot retry a partial callback",
            );
        }
        if !marking
            .deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            crate::failure::fatal_invariant(
                "concurrent GC requires SliceConcurrentSafe native tracing",
            );
        }
        marking
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .transition(old_cycle::Phase::RemarkRequested);
        sweep::publish_regions_concurrently_in(owner, marking);
        let plan = safepoint::with_stw_in(
            owner,
            crate::gc_telemetry::stops::StopReason::Recovery,
            |coord, stop_work| {
                marking
                    .phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .transition(old_cycle::Phase::RemarkSTW);
                owner.gc.mark_phase().store(2, Ordering::Release);
                let mut budget = old_cycle::RemarkBudget::new(
                    RECOVERY_SLOTS,
                    RECOVERY_BYTES,
                    1_000_000,
                    crate::gc_telemetry::timestamp_ns(),
                );
                let mut state = owner
                    .gc
                    .heap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let sealed =
                    marking
                        .satb_shards
                        .seal_stopped_bounded(coord, &mut budget, |values| {
                            marking.enqueue_satb_batch(values)
                        })
                        && state.satb.flush_all_bounded(coord, &mut budget, |values| {
                            marking.enqueue_satb_batch(values)
                        });
                marking.termination.restart();
                let plan = if sealed && request_remark(marking) {
                    // Final readers publish their error before releasing ownership.
                    if marking.worker_failed.load(Ordering::Acquire)
                        || !marking
                            .deferred
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_empty()
                    {
                        crate::failure::fatal_invariant(
                            "concurrent GC requires a successful bounded native trace",
                        );
                    }
                    sweep::prepare_bounded_in(
                        owner,
                        &mut state,
                        marking.clone(),
                        &mut budget,
                        stop_work,
                    )
                } else {
                    None
                };
                if plan.is_some() {
                    owner.gc.mark_phase().store(0, Ordering::Release);
                    marking::set_concurrent_cycle_in(&owner.gc, &mut state, None);
                    assert_eq!(marking.queue.end_epoch(), 0, "recovery lost a publisher");
                    marking
                        .phase
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .transition(old_cycle::Phase::Sweep);
                    owner
                        .telemetry
                        .milestones
                        .reached(crate::gc_telemetry::GcStage::MarkComplete);
                } else {
                    owner.gc.mark_phase().store(1, Ordering::Release);
                    marking
                        .phase
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .transition(old_cycle::Phase::ConcurrentMark);
                }
                RuntimeWaitObservation::recovery_sample(|| {
                    let [slots, bytes, regions] = budget.counts();
                    (
                        &owner.gc.wait_observation,
                        [slots, bytes, regions, stop_work.metadata_objects],
                    )
                });
                plan
            },
        );
        if let Some(plan) = plan {
            let mut work = *marking
                .work
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            work.mark_ns = crate::gc_telemetry::elapsed_ns(started);
            return (work, Some(plan), 0);
        }
        // Keep mutators resumed while graph work is pending. A Retry cannot
        // trigger another global stop or monopolize a drain of 256 attempts.
        while !marking.queue.snapshot().is_drained()
            || marking.active_drains.load(Ordering::Acquire) != 0
        {
            minor::service_pending_in(owner);
            if marking.worker_failed.load(Ordering::Acquire)
                || !marking
                    .deferred
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            {
                crate::failure::fatal_invariant(
                    "concurrent GC requires a successful bounded native trace",
                );
            }
            // Recovery, like remark, awaits in-flight readers resumed.
            RuntimeWaitObservation::reader_wait(|| {
                (
                    &owner.gc.wait_observation,
                    marking.active_drains.load(Ordering::Acquire) != 0,
                )
            });
            let before = marking.recovery_retry_generation.load(Ordering::Acquire);
            marking.drain_checked_until_in(
                owner,
                256,
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1)),
            );
            if marking.recovery_retry_generation.load(Ordering::Acquire) != before
                || marking.active_drains.load(Ordering::Acquire) != 0
            {
                wait(std::time::Duration::from_millis(1));
            }
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
/// Cancel an unwinding epoch without an unbounded cleanup stop. There is no
/// reclamation: once publishers/readers leave, header cleanup can run resumed
/// under the heap lock while collector serialization excludes another cycle.
pub(super) fn cancel(marking: &Arc<ConcurrentCycle>) {
    cancel_in(crate::runtime::current(), marking);
}

pub(super) fn cancel_in(owner: &crate::runtime::Runtime, marking: &Arc<ConcurrentCycle>) {
    marking.close();
    let mut region_cursor = 0;
    loop {
        let done = safepoint::with_stw_in(
            owner,
            crate::gc_telemetry::stops::StopReason::Recovery,
            |coord, work| {
                let mut budget = old_cycle::RemarkBudget::new(
                    RECOVERY_SLOTS,
                    RECOVERY_BYTES,
                    1_000_000,
                    crate::gc_telemetry::timestamp_ns(),
                );
                let mut state = owner
                    .gc
                    .heap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.sweeping.is_some() {
                    crate::failure::fatal_invariant("cannot cancel a partially reclaimed GC sweep");
                }
                let mut done = marking
                    .satb_shards
                    .seal_stopped_bounded(coord, &mut budget, |_| {})
                    && state.satb.flush_all_bounded(coord, &mut budget, |_| {})
                    && old_lab::retire_bounded_in(&owner.gc, &mut state, &mut budget, work)
                    && marking.active_drains.load(Ordering::Acquire) == 0;
                if done {
                    // Undo partial publication before dropping the epoch. Retire
                    // cached LAB flags first; resumed refills see the new flags.
                    while region_cursor < state.old_regions.len() {
                        if !budget.reserve(
                            1,
                            sweep::REGION_PUBLICATION_BYTES,
                            crate::gc_telemetry::timestamp_ns(),
                        ) {
                            done = false;
                            break;
                        }
                        let region = &mut state.old_regions[region_cursor];
                        region.sweep_pending = false;
                        region.sweep_quarantined = false;
                        index_old_region(&mut state, region_cursor);
                        region_cursor += 1;
                    }
                }
                if done {
                    owner.gc.mark_phase().store(0, Ordering::Release);
                    marking::set_concurrent_cycle_in(&owner.gc, &mut state, None);
                }
                done
            },
        );
        if done {
            break;
        }
        std::thread::yield_now();
    }
    marking.queue.end_epoch();
    let state = owner
        .gc
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Concurrent tracing never marks TLAB headers. Old allocations made after
    // partial sweep publication can have header marks; clear only those indexed
    // old objects. Generated TLABs may still be active or deliberately unindexed.
    for object in old_region_objects(&state) {
        object.clear_mark();
    }
}

/// Explicit feature-off baseline retains its stopped native tracing semantics.
fn finish_feature_off(
    owner: &crate::runtime::Runtime,
    marking: &Arc<ConcurrentCycle>,
    started: std::time::Instant,
) -> (
    crate::gc_telemetry::MarkWork,
    Option<sweep::SweepPlan>,
    usize,
) {
    marking
        .phase
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .transition(old_cycle::Phase::RemarkRequested);
    // Legacy callbacks, worker failures and retry-cap completion are explicit
    // baseline recovery. They cannot masquerade as a bounded normal remark.
    safepoint::with_stw_in(
        owner,
        crate::gc_telemetry::stops::StopReason::Recovery,
        |coord, stop_work| {
            marking
                .phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .transition(old_cycle::Phase::RemarkSTW);
            owner.gc.mark_phase().store(2, Ordering::Release);
            let mut state = owner
                .gc
                .heap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            flush_satb_all_locked(coord, &mut state);
            tlab::retire_tlabs_with_work_in(owner, &mut state, stop_work);
            drop(state);
            let root_scan = crate::gc_telemetry::measurement::Span::for_runtime(
                owner,
                crate::gc_telemetry::measurement::Phase::Roots,
            );
            let root_job = marking.termination.enter();
            let mut roots = all_registered_stack_roots(coord);
            roots.extend(root::runtime_roots_snapshot_in(&owner.gc));
            stop_work.root_values += roots.len() as u64;
            for &root in &roots {
                checked_payload_to_header(owner, root, "GC remark root");
                marking.enqueue(root);
            }
            drop(root_job);
            drop(root_scan);
            let mut fallback = marking.worker_failed.load(Ordering::Acquire)
                || marking.stopped_completion_required.load(Ordering::Acquire)
                // Deferred STW-only hooks can coexist with indefinitely retrying
                // slices. Never drain concurrent hooks without a bound here.
                || !marking.deferred.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
            marking.queue.flush_all_locals();
            if !fallback {
                // Roots discovered at this stop may introduce legacy hooks or
                // Retry slices even when the concurrent sample contained none.
                marking.drain_checked_until_in(owner, 256, None);
                fallback = marking.worker_failed.load(Ordering::Acquire)
                    || !marking.queue.snapshot().is_drained()
                    || !marking
                        .deferred
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_empty();
            }
            if fallback {
                owner
                    .telemetry
                    .workers
                    .record_failure(crate::gc_telemetry::workers::Failure::Fallback);
            }
            for &address in marking
                .unindexed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
            {
                checked_payload_to_header(owner, address as *mut u8, "GC concurrent graph edge");
            }
            // This remaining remark pass also supplies fallback candidates;
            // never enumerate the entire heap a second time on failure.
            let objects = if fallback {
                epoch_objects(
                    &owner
                        .gc
                        .heap
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    stop_work,
                )
            } else {
                Vec::new()
            };
            let deferred = if fallback {
                // Re-trace every discovered object, including SATB-deleted
                // roots and a job whose concurrent hook unwound. The STW
                // hook is the authoritative fallback for native containers.
                objects
                    .iter()
                    .map(|object| object.payload().as_ptr() as usize)
                    .filter(|&address| marking.is_marked(address))
                    .collect()
            } else {
                marking
                    .deferred
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            };
            let deferred_set: HashSet<_> = deferred.iter().copied().collect();
            {
                for object in objects {
                    let address = object.payload().as_ptr() as usize;
                    if (!marking.objects.contains(address) || marking.is_marked(address))
                        && !deferred_set.contains(&address)
                    {
                        object.begin_trace();
                    }
                }
            }
            // Extension callbacks without a concurrent contract remain sound.
            let legacy = mark_worklist(
                owner,
                deferred.into_iter().map(|value| value as *mut u8).collect(),
                (!fallback).then_some((&marking.objects, &deferred_set)),
            );
            let mut work = *marking
                .work
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Authoritative fallback retraces the entire discovered graph.
            // Keep unique live bytes, while scan/CPU work includes repeated work.
            work.marked_bytes = if fallback {
                legacy.marked_bytes
            } else {
                work.marked_bytes.saturating_add(legacy.marked_bytes)
            };
            work.objects = work.objects.saturating_add(legacy.objects);
            work.frame_scans = work.frame_scans.saturating_add(legacy.frame_scans);
            work.scanned_bytes = work.scanned_bytes.saturating_add(legacy.scanned_bytes);
            work.root_scan_bytes = work
                .root_scan_bytes
                .saturating_add(roots.len() as u64 * std::mem::size_of::<usize>() as u64);
            work.cpu_ns = work.cpu_ns.saturating_add(legacy.cpu_ns);
            work.collector_mark_cpu_ns = work.collector_mark_cpu_ns.saturating_add(legacy.cpu_ns);
            work.cpu_incomplete |= legacy.cpu_incomplete;
            work.mark_ns = crate::gc_telemetry::elapsed_ns(started);
            let mut state = owner
                .gc
                .heap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // No buffer may allocate white between phase 0 and sweep_pending.
            old_lab::retire_all(&mut state);
            owner.gc.mark_phase().store(0, Ordering::Release);
            marking::set_concurrent_cycle_in(&owner.gc, &mut state, None);
            drop(state);
            let remaining = marking.queue.end_epoch();
            assert!(
                fallback || remaining == 0,
                "completed mark epoch retained work"
            );
            marking
                .phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .transition(old_cycle::Phase::Sweep);
            owner
                .telemetry
                .milestones
                .reached(crate::gc_telemetry::GcStage::MarkComplete);
            // Both closure paths have authoritative liveness now. Publish the
            // quarantine before resuming, then use the shared bounded sweep
            // cursor outside this stop, including native destructor execution.
            let plan = sweep::prepare_in(
                owner,
                &mut owner
                    .gc
                    .heap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Some(marking.clone()),
            );
            (work, Some(plan), 0)
        },
    )
}

#[cfg(test)]
mod termination_tests {
    use super::*;
    use crate::gc_mark_queue::{MarkWork, MarkWorkItem, ObjectRef};

    fn cycle() -> ConcurrentCycle {
        ConcurrentCycle::new([], IdSet::default(), IdMap::default(), 0)
    }

    fn seal(cycle: &ConcurrentCycle) {
        cycle.close();
        let coord = GcCoord {
            stop_requested: true,
            ..Default::default()
        };
        cycle.satb_shards.seal_stopped(&coord, |values| {
            cycle.enqueue_satb_batch(values);
        });
    }

    #[test]
    fn termination_requires_satb_seal_and_root_job_completion() {
        let cycle = cycle();
        assert!(!request_remark(&cycle));
        let root_job = cycle.termination.enter();
        seal(&cycle);
        assert!(!request_remark(&cycle));
        drop(root_job);
        assert!(request_remark(&cycle));
    }

    #[test]
    fn termination_hidden_published_and_last_in_hand_work_defeat_election() {
        for local in [false, true] {
            let cycle = cycle();
            seal(&cycle);
            let mut worker = cycle.queue.register_assist();
            let item = MarkWorkItem::Object(ObjectRef::from_addr(8).unwrap());
            if local {
                worker.push(item).unwrap();
            } else {
                cycle
                    .queue
                    .inject(MarkWork::new(cycle.mark_epoch, item))
                    .unwrap();
            }
            assert!(!request_remark(&cycle));
            let generation = cycle.queue.publication_generation();
            if local {
                assert_eq!(cycle.queue.flush_all_locals(), 1);
                assert!(cycle.queue.publication_generation() > generation);
            }
            assert!(!request_remark(&cycle));
            assert!(worker.next_work().is_some());
            assert!(!request_remark(&cycle));
            worker.complete_current();
            // Engine ownership extends beyond queue completion to batch merge.
            let merge = cycle.termination.enter();
            assert!(!request_remark(&cycle));
            drop(merge);
            drop(worker);
            assert!(request_remark(&cycle));
            assert_eq!(cycle.queue.snapshot().counter_underflows, 0);
        }
    }

    #[test]
    fn termination_epoch_rollover_rejects_stale_cycle_and_worker() {
        let cycle = cycle();
        seal(&cycle);
        let mut stale = cycle.queue.register_assist();
        cycle.queue.end_epoch();
        cycle.queue.begin_epoch();
        assert!(!request_remark(&cycle));
        let mut children = Vec::new();
        assert_eq!(cycle.drain_worker(1, &mut children, &mut stale), (0, 0));
        assert_eq!(cycle.active_drains.load(Ordering::Acquire), 0);
        drop(stale);
        assert_eq!(cycle.queue.snapshot().counter_underflows, 0);
    }

    #[test]
    fn termination_repeated_restarts_and_empty_assists_preserve_progress() {
        let cycle = cycle();
        seal(&cycle);
        for _ in 0..256 {
            assert!(request_remark(&cycle));
            // No pacer or worker pool participates in the proof.
            assert_eq!(cycle.drain(1), 0);
            assert!(!cycle.termination.requested());
            assert!(request_remark(&cycle));
            cycle.termination.restart();
        }
        assert!(request_remark(&cycle));
        assert_eq!(cycle.queue.snapshot().counter_underflows, 0);
    }
}
