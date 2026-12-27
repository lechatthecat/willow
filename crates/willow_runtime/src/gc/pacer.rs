//! Integer-only feedback for the heap runway. Sampling and policy are separate;
//! unavailable CPU measurements never masquerade as zero-cost marking.
pub(super) const SCALE: u64 = 1_000_000;
const NORMAL_CPU: u64 = 250_000;
const HARD_CPU: u64 = 500_000;
const MIN_GOAL: u64 = 1024 * 1024;
// Coalesce sub-millisecond allocation bursts instead of feeding refill-scale
// clock/scheduling noise into the immediate-rise runway estimator.
const ALLOCATION_SAMPLE_NS: u64 = 1_000_000;

/// Available CPU capacity, sampled once outside the allocation hot path.
pub(super) fn cpu_capacity() -> usize {
    static CPUS: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| std::thread::available_parallelism().map_or(1, usize::from));
    *CPUS
}

fn publish_decision_in(owner: &crate::runtime::Runtime, decision: Decision) {
    owner
        .telemetry
        .pacing
        .publish(crate::gc_telemetry::pacing::Decision {
            goal_bytes: decision.goal,
            trigger_bytes: decision.trigger,
            runway_bytes: decision.runway,
            expected_work_bytes: decision.expected_work,
            dedicated_workers: decision.workers,
            fractional_duty_ppm: decision.fractional_duty_ppm,
            assist_work_per_byte_ppm: decision.assist_work_per_byte_ppm,
            overshoot_budget_bytes: decision.overshoot_budget,
            reasons: decision.reasons | UNCONTROLLED_PHASES,
            start_now: decision.start_now,
        });
}

/// Sole writer of goals and triggers; reservation budgets remain separate.
fn publish(state: &mut super::GcState, goal: u64, trigger: u64, reason: &str) {
    publish_in(crate::runtime::current(), state, goal, trigger, reason);
}

fn publish_in(
    owner: &crate::runtime::Runtime,
    state: &mut super::GcState,
    goal: u64,
    trigger: u64,
    reason: &str,
) {
    let goal = goal.min(usize::MAX as u64) as usize;
    let trigger = trigger.min(goal as u64);
    // Inputs (including live bytes) may change even if the thresholds do not.
    owner.gc.headroom.invalidate();
    if state.threshold_bytes == goal && state.pacer_trigger == trigger {
        return;
    }
    if owner.diagnostics.gc_log.unicode {
        eprintln!(
            "[gc] threshold goal={} trigger={} previous_goal={} previous_trigger={} reason={}",
            goal, trigger, state.threshold_bytes, state.pacer_trigger, reason
        );
    }
    state.threshold_bytes = goal;
    state.pacer_trigger = trigger;
}

pub(super) fn reset_threshold(state: &mut super::GcState) {
    publish(state, MIN_GOAL, MIN_GOAL, "reset");
}

// A cold burst of nonmoving task frames otherwise triggers repeated whole-root
// scans before the collector has a retention sample. Grant bounded startup
// runway when an existing allocation-policy sample observes another frame
// after at least one chunk of actual old allocation. Minor survival feedback
// remains independent: it cannot predict retention of these nonmoving objects.
// Merely entering the scheduler (including a single async main doing array
// growth) supplies no evidence. This is policy at a locked sampling boundary,
// never an extra operation on the allocation or spawn fast path.
const FRAME_STARTUP_GOAL: u64 = 32 * 1024 * 1024;

pub(super) fn frame_allocation_in(
    owner: &crate::runtime::Runtime,
    state: &mut super::GcState,
    type_id: u32,
    layout_id: u64,
    payload_size: usize,
    mask: u64,
) {
    if state.threshold_bytes as u64 >= FRAME_STARTUP_GOAL
        || state
            .total_allocated_bytes
            .saturating_sub(state.young_allocation_clock)
            < super::GC_TLAB_CHUNK_SIZE as u64
        || state.major_collections != 0
        || state.concurrent_cycle.is_some()
        || state.sweeping.is_some()
        || state.memory_limit_bytes.is_some()
        || state.soft_memory.enabled()
    {
        return;
    }
    let frame = type_id == willow_abi::GC_BITMAP_FRAME_TYPE_ID
        || type_id == willow_abi::runtime_type_ids::COMPILER_FRAME_TYPE_ID
        || (type_id == 0
            && layout_id
                == willow_abi::gc_layout_id(
                    willow_abi::GcObjectKind::AsyncFrame,
                    payload_size as i64,
                    0,
                    mask,
                ));
    // Native-heavy owners (for example, one channel per waiting task) need
    // ordinary cold collection feedback. A frame grant must not postpone
    // their tracing/finalization and shift that work into a later wake burst.
    let old_allocated = state
        .total_allocated_bytes
        .saturating_sub(state.young_allocation_clock);
    if frame
        && owner
            .gc
            .native_accounting
            .bytes
            .load(std::sync::atomic::Ordering::Relaxed) as u64
            <= old_allocated
    {
        publish_in(
            owner,
            state,
            FRAME_STARTUP_GOAL,
            FRAME_STARTUP_GOAL,
            "frame_allocation",
        );
    }
}

#[cfg(test)]
pub(super) fn sample_threshold(state: &mut super::GcState) {
    sample_threshold_in(crate::runtime::current(), state);
}

pub(super) fn sample_threshold_in(owner: &crate::runtime::Runtime, state: &mut super::GcState) {
    let input = Inputs {
        fixed_goal: true,
        ..super::pacer_inputs_in(owner, state)
    };
    let decision = state.pacer.decision(input);
    publish_decision_in(owner, decision);
    publish_in(
        owner,
        state,
        decision.goal,
        decision.trigger,
        "allocation_sample",
    );
}

pub(super) fn allocation_failure_in(owner: &crate::runtime::Runtime, state: &super::GcState) {
    let mut input = super::pacer_inputs_in(owner, state);
    input.feedback.allocator_failed = true;
    let mut decision = state.pacer.decision(input);
    decision.reasons |= ALLOCATOR_FAILED;
    decision.start_now = true;
    publish_decision_in(owner, decision);
}

pub(super) fn complete_threshold_in(
    owner: &crate::runtime::Runtime,
    state: &mut super::GcState,
    previous_goal: u64,
) {
    let input = Inputs {
        previous_goal,
        ..super::pacer_inputs_in(owner, state)
    };
    let (goal, trigger, reason) = if state.pacer.enabled() {
        let decision = state.pacer.decision(input);
        publish_decision_in(owner, decision);
        (decision.goal, decision.trigger, "cycle_paced")
    } else {
        let decision = state.pacer.decision(input);
        publish_decision_in(owner, decision);
        (decision.goal, decision.trigger, "cycle_fixed")
    };
    publish_in(owner, state, goal, trigger, reason);
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Inputs {
    pub live: u64,
    pub previous_goal: u64,
    pub expected_work: u64,
    pub allocation_per_second: u64,
    pub mark_per_cpu_second: Option<u64>,
    pub cpu_capacity: usize,
    pub max_workers: usize,
    pub active: bool,
    pub fixed_goal: bool,
    pub feedback: Feedback,
}

/// Optional observations retain validity instead of interpreting missing CPU/RSS
/// as zero. Work and allocation are bytes; CPU and wall windows are nanoseconds.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Feedback {
    pub occupied: u64,
    pub root_work: u64,
    pub window_ns: u64,
    pub gc_cpu_ns: Option<u64>,
    pub pressure: bool,
    pub allocator_failed: bool,
    pub committed_bytes: Option<u64>,
    pub resident_bytes: Option<u64>,
    /// Soft managed goal ceiling; the live floor always wins.
    pub soft_limit: Option<u64>,
}

pub(super) const COLD: u64 = 1;
pub(super) const CPU_MISSING: u64 = 2;
pub(super) const CPU_NORMAL: u64 = 4;
pub(super) const CPU_HARD: u64 = 8;
pub(super) const PREDICTED_LATE: u64 = 16;
pub(super) const PRESSURE: u64 = 32;
pub(super) const ALLOCATOR_FAILED: u64 = 64;
pub(super) const FIXED: u64 = 128;
// Root coordination, sweep and mutator assistance currently cannot be throttled
// by the background worker controller. Never label its duty as a global cap.
pub(super) const UNCONTROLLED_PHASES: u64 = 256;
pub(super) const MEMORY_UNAVAILABLE: u64 = 512;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Decision {
    pub goal: u64,
    pub trigger: u64,
    pub runway: u64,
    pub expected_work: u64,
    pub workers: u64,
    pub fractional_duty_ppm: u64,
    pub assist_work_per_byte_ppm: u64,
    pub overshoot_budget: u64,
    pub reasons: u64,
    pub start_now: bool,
}

// A completed full-heap scan must buy allocation progress proportional to
// its live work. A fixed 256 KiB floor could repeatedly scan an arbitrarily
// large unchanged live set when a noisy runway estimate exceeded the bounded
// goal. The hard/soft reservation controllers still enforce their own limits.
fn minimum_trigger(live: u64, work: u64) -> u64 {
    // Major occupancy excludes the nursery, but tracing may still visit its
    // surviving objects to find old edges. Budget at most one byte of repeated
    // trace work per two allocated bytes. This is a throughput/memory tradeoff,
    // not a CPU percentage guarantee; soft/hard memory limits still win.
    live.saturating_add(work.saturating_mul(2).max(live / 4).max(MIN_GOAL / 4))
}

fn mul_div_ceil(a: u64, b: u64, divisor: u128) -> u64 {
    (u128::from(a) * u128::from(b))
        .div_ceil(divisor.max(1))
        .min(u64::MAX as u128) as u64
}

pub(super) fn decide(input: Inputs) -> Decision {
    let floor = input.live.saturating_mul(2).max(MIN_GOAL);
    let feedback = input.feedback;
    let cpus = input.cpu_capacity.clamp(1, 65536) as u64;
    let worker_capacity_ppm =
        (cpus * NORMAL_CPU).min((input.max_workers.min(65536) as u64) * SCALE);
    // Completed barrier calls are mutator history, not pending trace work.
    // Charging them here makes a longer allocation interval buy a still longer
    // next interval, even when almost the entire heap dies at each collection.
    // Actual retained SATB objects are counted by marking in expected_work.
    let expected_work = input.expected_work.saturating_add(feedback.root_work);
    let mut reasons = 0;
    // Unlimited goals never clamp to RSS or commitment: the separate memory
    // controller owns that policy. Preserve missing observations diagnostically.
    if feedback.committed_bytes.is_none() || feedback.resident_bytes.is_none() {
        reasons |= MEMORY_UNAVAILABLE;
    }
    if input.mark_per_cpu_second.is_none_or(|rate| rate == 0) {
        reasons |= COLD;
    }
    match feedback.gc_cpu_ns.filter(|_| feedback.window_ns != 0) {
        Some(cpu) => {
            let ratio = mul_div_ceil(
                cpu,
                SCALE,
                u128::from(feedback.window_ns) * u128::from(cpus),
            );
            if ratio > NORMAL_CPU {
                reasons |= CPU_NORMAL;
            }
            if ratio > HARD_CPU {
                reasons |= CPU_HARD;
            }
        }
        None => reasons |= CPU_MISSING,
    }
    // Conservative cold/invalid-rate runway: half the fixed fallback goal.
    let runway = match input.mark_per_cpu_second.filter(|&rate| rate != 0) {
        Some(rate) => {
            // Preserve the full denominator: saturating it at u64::MAX
            // overestimates required runway on multi-CPU inputs.
            let capacity =
                (u128::from(rate) * u128::from(worker_capacity_ppm) / u128::from(SCALE)).max(1);
            mul_div_ceil(expected_work, input.allocation_per_second, capacity).saturating_mul(2)
        }
        None => floor / 2,
    };
    // Stopped mutators do not allocate, and the previous cycle's peak records
    // how late it started rather than demand. Feeding either back into the
    // goal compounds every scheduling delay of a starved collector.
    let floor = if reasons & CPU_NORMAL != 0 {
        floor.saturating_mul(2)
    } else {
        floor
    };
    let desired = floor.max(input.live.saturating_add(runway.saturating_mul(2)));
    // Limit estimated inter-cycle growth, but retain allocation runway after
    // a promotion burst overtakes the previous goal. Clamping to live alone
    // would immediately repeat a completed scan without allocation progress.
    // Never shrink a goal while that cycle is active.
    let previous = input.previous_goal.max(MIN_GOAL);
    let lower = if input.active { previous } else { previous / 2 };
    let goal = if input.fixed_goal {
        input.previous_goal.max(input.live)
    } else {
        desired
            .clamp(lower, previous.saturating_mul(2))
            .max(minimum_trigger(input.live, expected_work))
    };
    // Apply before deriving trigger, background work and Assist demand so
    // all published decisions describe the same soft-bounded goal.
    let goal = feedback
        .soft_limit
        .map_or(goal, |limit| goal.min(limit).max(input.live));
    let trigger = goal
        .saturating_sub(runway)
        .max(minimum_trigger(input.live, expected_work).min(goal));
    if feedback.pressure {
        reasons |= PRESSURE;
    }
    if feedback.allocator_failed {
        reasons |= ALLOCATOR_FAILED;
    }
    let predicted_late = feedback.occupied >= minimum_trigger(input.live, expected_work)
        && feedback.occupied >= goal.saturating_sub(runway);
    if predicted_late {
        reasons |= PREDICTED_LATE;
    }
    let start_now = feedback.occupied >= goal
        || predicted_late
        || feedback.pressure
        || feedback.allocator_failed;
    let headroom = goal.saturating_sub(input.live).max(1);
    let background_rate = input.mark_per_cpu_second.map_or(0, |rate| {
        ((u128::from(rate) * u128::from(worker_capacity_ppm)) / u128::from(SCALE))
            .min(u128::from(u64::MAX)) as u64
    });
    let background_work = if input.allocation_per_second == 0 {
        0
    } else {
        ((u128::from(background_rate) * u128::from(headroom))
            / u128::from(input.allocation_per_second))
        .min(u128::from(u64::MAX)) as u64
    };
    let assist_work = expected_work.saturating_sub(background_work);
    Decision {
        goal,
        trigger,
        runway,
        expected_work,
        workers: worker_capacity_ppm / SCALE,
        fractional_duty_ppm: worker_capacity_ppm % SCALE,
        assist_work_per_byte_ppm: mul_div_ceil(assist_work, SCALE, u128::from(headroom)),
        overshoot_budget: goal / 8,
        reasons,
        start_now,
    }
}

/// Full workers plus at most one fractional worker. No idle CPU is borrowed.
pub(super) fn worker_duty(cpus: usize, index: usize) -> u64 {
    let total = (cpus.clamp(1, 65536) as u64) * NORMAL_CPU;
    total
        .saturating_sub((index as u64).saturating_mul(SCALE))
        .min(SCALE)
}

/// Repay CPU after a bounded drain, crediting wall time already elapsed.
/// Missing CPU conservatively charges the whole interval.
pub(super) fn duty_delay(cpu: Option<u64>, elapsed: u64, duty: u64) -> u64 {
    mul_div_ceil(cpu.unwrap_or(elapsed), SCALE, u128::from(duty.max(1))).saturating_sub(elapsed)
}

#[derive(Debug)]
pub(super) struct Sampler {
    enabled: bool,
    last: Option<(u64, u64)>,
    pending_ns: u64,
    pending_bytes: u64,
    allocation_rate: u64,
    mark_rate: Option<u64>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            enabled: willow_abi::settings::gc_pacer(),
            last: None,
            pending_ns: 0,
            pending_bytes: 0,
            allocation_rate: 0,
            mark_rate: None,
        }
    }
}

fn smooth(old: u64, new: u64) -> u64 {
    ((u128::from(old) * 3 + u128::from(new)) / 4) as u64
}

impl Sampler {
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Isolate a minor-GC policy test from concurrent major-GC pacing.
    #[cfg(test)]
    pub(super) fn disable_for_test(&mut self) {
        self.set_enabled_for_test(false);
    }

    #[cfg(test)]
    pub(super) fn set_enabled_for_test(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub(super) fn sample_due(&self, bytes: u64) -> bool {
        self.enabled
            && self
                .last
                .is_none_or(|(_, previous)| bytes.saturating_sub(previous) >= 65536)
    }

    /// Collection time is not mutator allocation time. Resume the sampling
    /// window without treating a long GC pause as a fall in allocation demand.
    /// Already observed partial intervals survive: frequent short collections
    /// must not prevent the sampler ever reaching its minimum active window.
    /// The unobserved collection gap is discarded; occupancy and hard
    /// reservation accounting remain independent.
    pub(super) fn resume_allocation(&mut self, ns: u64, bytes: u64) {
        self.last = Some((ns, bytes));
    }

    pub(super) fn allocation(&mut self, ns: u64, bytes: u64) {
        let Some((old_ns, old_bytes)) = self.last else {
            self.last = Some((ns, bytes));
            return;
        };
        self.last = Some((ns, bytes));
        let Some(elapsed) = ns.checked_sub(old_ns).filter(|&elapsed| elapsed != 0) else {
            self.pending_ns = 0;
            self.pending_bytes = 0;
            self.allocation_rate = 0;
            self.mark_rate = None;
            return;
        };
        let Some(allocated) = bytes.checked_sub(old_bytes) else {
            self.pending_ns = 0;
            self.pending_bytes = 0;
            self.allocation_rate = 0;
            self.mark_rate = None;
            return;
        };
        if elapsed > 5_000_000_000 {
            self.pending_ns = 0;
            self.pending_bytes = 0;
            self.mark_rate = None;
        }
        self.pending_ns = self.pending_ns.saturating_add(elapsed);
        self.pending_bytes = self.pending_bytes.saturating_add(allocated);
        if self.pending_ns < ALLOCATION_SAMPLE_NS {
            return;
        }
        let rate = mul_div_ceil(
            self.pending_bytes,
            1_000_000_000,
            u128::from(self.pending_ns),
        );
        self.pending_ns = 0;
        self.pending_bytes = 0;
        self.allocation_rate = if self.allocation_rate == 0 || elapsed > 5_000_000_000 {
            rate
        } else {
            // Rising pressure reacts immediately; decay is smoothed.
            rate.max(smooth(self.allocation_rate, rate))
        };
    }

    pub(super) fn mark(&mut self, work: u64, cpu_ns: Option<u64>) {
        self.mark_rate = match cpu_ns.filter(|&ns| ns != 0).filter(|_| work != 0) {
            Some(ns) => {
                let rate = mul_div_ceil(work, 1_000_000_000, u128::from(ns));
                // Slowdowns are immediate; improvement must persist.
                Some(
                    self.mark_rate
                        .map_or(rate, |old| rate.min(smooth(old, rate))),
                )
            }
            None => None,
        };
    }

    pub(super) fn decision(&self, mut input: Inputs) -> Decision {
        input.allocation_per_second = self.allocation_rate;
        input.mark_per_cpu_second = self.mark_rate;
        if !self.enabled {
            let goal = if input.fixed_goal {
                input.previous_goal.max(input.live)
            } else {
                input.live.saturating_mul(2).max(MIN_GOAL)
            };
            return Decision {
                goal,
                trigger: goal,
                reasons: FIXED,
                assist_work_per_byte_ppm: SCALE,
                start_now: input.feedback.occupied >= goal,
                ..Decision::default()
            };
        }
        decide(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_threshold_publication_invalidates_only_its_owner() {
        use std::sync::atomic::Ordering;
        let first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
        let second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
        first.gc.headroom.external.store(19, Ordering::Release);
        first.gc.headroom.policy.store(23, Ordering::Release);
        second.gc.headroom.external.store(29, Ordering::Release);
        second.gc.headroom.policy.store(31, Ordering::Release);
        let mut state = first.gc.heap.lock().unwrap();
        publish_in(&first, &mut state, 1024, 2048, "owner_test");
        assert_eq!(state.threshold_bytes, 1024);
        assert_eq!(state.pacer_trigger, 1024);
        assert_eq!(first.gc.headroom.external.load(Ordering::Acquire), 0);
        assert_eq!(first.gc.headroom.policy.load(Ordering::Acquire), 0);
        assert_eq!(second.gc.headroom.external.load(Ordering::Acquire), 29);
        assert_eq!(second.gc.headroom.policy.load(Ordering::Acquire), 31);
        first.gc.headroom.external.store(7, Ordering::Release);
        publish_in(&first, &mut state, 1024, 1024, "same_goal");
        assert_eq!(first.gc.headroom.external.load(Ordering::Acquire), 0);
        sample_threshold_in(&first, &mut state);
        assert_eq!(first.telemetry.pacing.snapshot().publications, 1);
        assert_eq!(second.telemetry.pacing.snapshot().publications, 0);
        complete_threshold_in(&first, &mut state, MIN_GOAL);
        assert_eq!(first.telemetry.pacing.snapshot().publications, 2);
        allocation_failure_in(&first, &state);
        let failure = first.telemetry.pacing.snapshot();
        assert_eq!(failure.publications, 3);
        assert_ne!(failure.decision.reasons & ALLOCATOR_FAILED, 0);
        assert!(failure.decision.start_now);
        assert_eq!(second.telemetry.pacing.snapshot().publications, 0);
        assert_eq!(second.gc.headroom.external.load(Ordering::Acquire), 29);
    }

    #[test]
    fn collection_pauses_do_not_decay_mutator_allocation_rate() {
        let mut sampler = Sampler::default();
        sampler.allocation(0, 0);
        sampler.allocation(1_000_000, 1_000_000);
        assert_eq!(sampler.allocation_rate, 1_000_000_000);
        for pause in [1_000_000u64, 1_000_000_000, 10_000_000_000] {
            let (time, bytes) = sampler.last.unwrap();
            sampler.resume_allocation(time + pause, bytes);
            assert_eq!(sampler.allocation_rate, 1_000_000_000);
            sampler.allocation(time + pause + 1_000_000, bytes + 1_000_000);
            assert_eq!(sampler.allocation_rate, 1_000_000_000);
        }
    }

    fn input() -> Inputs {
        Inputs {
            live: MIN_GOAL,
            previous_goal: 4 * MIN_GOAL,
            expected_work: 4 * MIN_GOAL,
            allocation_per_second: MIN_GOAL,
            mark_per_cpu_second: Some(4 * MIN_GOAL),
            cpu_capacity: 1,
            max_workers: 64,
            active: false,
            fixed_goal: false,
            feedback: Feedback::default(),
        }
    }

    #[test]
    fn completed_barrier_calls_do_not_inflate_trace_work_or_heap_goal() {
        use super::super::*;
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let mut state = runtime().heap.lock().unwrap();
        state.pacer.set_enabled_for_test(true);
        for live in [0, 1024, 32 * 1024, MIN_GOAL] {
            state.last_major_live_bytes = live;
            state.last_major_policy_live_bytes = live;
            state.last_major_mark_work = live * 2;
            runtime().write_barrier_calls.store(0, Ordering::Relaxed);
            let base = state.pacer.decision(pacer_inputs(&state));
            for calls in [1, 100, 1000, 100_000, 15_000_000, u64::MAX] {
                runtime()
                    .write_barrier_calls
                    .store(calls, Ordering::Relaxed);
                let decision = state.pacer.decision(pacer_inputs(&state));
                assert_eq!(decision.expected_work, base.expected_work);
                assert_eq!(decision.goal, base.goal);
                assert_eq!(decision.trigger, base.trigger);
                assert_eq!(decision.runway, base.runway);
            }
        }
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }

    #[test]
    fn cold_frame_sample_requires_measured_allocation_and_preserves_learned_policy() {
        use super::super::*;
        let _guard = isolated_runtime();
        let owner = crate::runtime::current();
        for paced in [false, true] {
            for mode in 0..8 {
                let mut state = GcState::default();
                state.pacer.set_enabled_for_test(paced);
                state.total_allocated_bytes = GC_TLAB_CHUNK_SIZE as u64;
                match mode {
                    0 => state.total_allocated_bytes -= 1,
                    1 => state.young_allocation_clock = 1,
                    2 => state.major_collections = 1,
                    3 => state.memory_limit_bytes = Some(64 * 1024 * 1024),
                    4 => {
                        state.soft_memory.set_limit(64 * 1024 * 1024);
                    }
                    5 => state.threshold_bytes = FRAME_STARTUP_GOAL as usize,
                    6 => state.threshold_bytes = 2 * FRAME_STARTUP_GOAL as usize,
                    _ => {}
                }
                let before = (
                    state.threshold_bytes,
                    state.pacer_trigger,
                    state.nursery_threshold_bytes,
                );
                let layout = willow_abi::gc_layout_id(GcObjectKind::AsyncFrame, 128, 0, 8);
                frame_allocation_in(owner, &mut state, 0, layout, 128, 8);
                if mode == 7 {
                    assert_eq!(state.threshold_bytes as u64, FRAME_STARTUP_GOAL);
                    assert_eq!(state.pacer_trigger, FRAME_STARTUP_GOAL);
                    assert_eq!(state.nursery_threshold_bytes, before.2);
                    owner.gc.headroom.policy.store(19, Ordering::Release);
                    // Repeated samples must not refresh the grant or invalidate
                    // allocation headroom after the first policy publication.
                    frame_allocation_in(owner, &mut state, 0, layout, 128, 8);
                    assert_eq!(owner.gc.headroom.policy.load(Ordering::Acquire), 19);
                } else {
                    assert_eq!(
                        (
                            state.threshold_bytes,
                            state.pacer_trigger,
                            state.nursery_threshold_bytes
                        ),
                        before,
                        "paced={paced} mode={mode}"
                    );
                }
            }
        }
    }

    #[test]
    fn cold_frame_sample_keeps_native_dominated_pressure_and_owner_isolation() {
        use super::super::*;
        let owner = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
        let other = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
        for observed in [
            GC_TLAB_CHUNK_SIZE - 1,
            GC_TLAB_CHUNK_SIZE,
            GC_TLAB_CHUNK_SIZE + 16 * old_lab::OLD_LAB_BYTES,
        ] {
            for native in [0, GC_TLAB_CHUNK_SIZE, GC_TLAB_CHUNK_SIZE + 1, usize::MAX] {
                let mut state = GcState {
                    total_allocated_bytes: observed as u64,
                    ..GcState::default()
                };
                owner
                    .gc
                    .native_accounting
                    .bytes
                    .store(native, Ordering::Relaxed);
                owner.gc.headroom.policy.store(19, Ordering::Release);
                other.gc.headroom.policy.store(23, Ordering::Release);
                frame_allocation_in(
                    &owner,
                    &mut state,
                    willow_abi::GC_BITMAP_FRAME_TYPE_ID,
                    0,
                    1024,
                    0,
                );
                let granted = observed >= GC_TLAB_CHUNK_SIZE && native <= observed;
                assert_eq!(
                    state.threshold_bytes as u64,
                    if granted {
                        FRAME_STARTUP_GOAL
                    } else {
                        MIN_GOAL
                    }
                );
                assert_eq!(
                    owner.gc.headroom.policy.load(Ordering::Acquire),
                    if granted { 0 } else { 19 }
                );
                assert_eq!(other.gc.headroom.policy.load(Ordering::Acquire), 23);
            }
        }
        owner.gc.native_accounting.bytes.store(0, Ordering::Relaxed);
    }

    #[test]
    fn cold_frame_sample_preserves_minor_survival_feedback() {
        use super::super::*;
        let _guard = isolated_runtime();
        for nursery in [8192, 8 * 1024 * 1024, 64 * 1024 * 1024] {
            let mut state = GcState {
                minor_collections: 3,
                nursery_threshold_bytes: nursery,
                total_allocated_bytes: GC_TLAB_CHUNK_SIZE as u64,
                ..GcState::default()
            };
            frame_allocation_in(
                crate::runtime::current(),
                &mut state,
                willow_abi::GC_BITMAP_FRAME_TYPE_ID,
                0,
                1024,
                0,
            );
            assert_eq!(state.threshold_bytes as u64, FRAME_STARTUP_GOAL);
            assert_eq!(state.nursery_threshold_bytes, nursery);
            assert_eq!(state.minor_collections, 3);
        }
    }

    #[test]
    fn cold_frame_sample_classifies_layouts_without_reading_bitmap_storage() {
        use super::super::*;
        let _guard = isolated_runtime();
        for (kind, ty, is_frame) in [
            (GcObjectKind::AsyncFrame, 0, true),
            (
                GcObjectKind::AsyncFrame,
                willow_abi::GC_BITMAP_FRAME_TYPE_ID,
                true,
            ),
            (
                GcObjectKind::AsyncFrame,
                willow_abi::runtime_type_ids::COMPILER_FRAME_TYPE_ID,
                true,
            ),
            (GcObjectKind::ArrayBuffer, 0, false),
            (GcObjectKind::ArrayHandle, 0, false),
            (GcObjectKind::Class, 0, false),
            (GcObjectKind::Class, willow_abi::GC_BITMAP_TYPE_ID, false),
            (GcObjectKind::Closure, 0, false),
        ] {
            for payload in [32usize, 128, 1024] {
                let mut state = GcState {
                    total_allocated_bytes: GC_TLAB_CHUNK_SIZE as u64,
                    ..GcState::default()
                };
                // For bitmap types the mask represents a descriptor address.
                // Policy must not dereference it or traverse its bitmap words.
                let mask = 8;
                let layout = willow_abi::gc_layout_id(kind, payload as i64, i64::from(ty), mask);
                frame_allocation_in(
                    crate::runtime::current(),
                    &mut state,
                    ty,
                    layout,
                    payload,
                    mask,
                );
                assert_eq!(
                    state.threshold_bytes as u64,
                    if is_frame {
                        FRAME_STARTUP_GOAL
                    } else {
                        MIN_GOAL
                    }
                );
            }
        }
    }

    #[test]
    fn threshold_policy_completion_reset_and_samples() {
        use super::super::*;
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let mut state = runtime().heap.lock().unwrap();
        state.pacer.disable_for_test();
        state.last_major_policy_live_bytes = 3 * MIN_GOAL;
        complete_threshold_in(crate::runtime::current(), &mut state, MIN_GOAL);
        assert_eq!(state.threshold_bytes as u64, 6 * MIN_GOAL);
        assert_eq!(state.pacer_trigger, 6 * MIN_GOAL);
        sample_threshold(&mut state);
        assert_eq!(state.threshold_bytes as u64, 6 * MIN_GOAL);
        reset_threshold(&mut state);
        assert_eq!(state.threshold_bytes, MIN_GOAL as usize);
        assert_eq!(state.pacer_trigger, MIN_GOAL);
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }

    #[test]
    fn young_trace_work_buys_progress_even_with_small_old_live_set() {
        for work in [MIN_GOAL, 16 * MIN_GOAL, 256 * MIN_GOAL] {
            for live in [0, MIN_GOAL / 8, work] {
                let base = Inputs {
                    live,
                    expected_work: work,
                    previous_goal: MIN_GOAL,
                    allocation_per_second: u64::MAX,
                    mark_per_cpu_second: Some(1),
                    feedback: Feedback {
                        occupied: live,
                        ..Feedback::default()
                    },
                    ..input()
                };
                let decision = decide(base);
                let progress = decision.trigger - live;
                assert!(progress >= 2 * work);
                assert!(!decision.start_now);
                eprintln!("old_live={live} trace_work={work} minimum_progress={progress}");
                // Explicit pressure still starts a collection, and a soft cap
                // overrides the throughput floor without undercutting live.
                let capped = decide(Inputs {
                    feedback: Feedback {
                        soft_limit: Some(live + MIN_GOAL / 8),
                        pressure: true,
                        ..base.feedback
                    },
                    ..base
                });
                assert_eq!(capped.goal, live + MIN_GOAL / 8);
                assert!(capped.start_now);
            }
        }
    }

    #[test]
    fn promotion_bursts_preserve_progress_beyond_previous_goal() {
        for live in [MIN_GOAL, 16 * MIN_GOAL, 256 * MIN_GOAL, 4096 * MIN_GOAL] {
            for previous_goal in [MIN_GOAL, live / 2, live] {
                for rate in [None, Some(1), Some(u64::MAX)] {
                    let decision = decide(Inputs {
                        live,
                        previous_goal,
                        expected_work: live,
                        allocation_per_second: u64::MAX,
                        mark_per_cpu_second: rate,
                        feedback: Feedback {
                            occupied: live,
                            ..Feedback::default()
                        },
                        ..input()
                    });
                    assert!(decision.goal >= minimum_trigger(live, live));
                    assert!(decision.trigger >= minimum_trigger(live, live));
                    assert!(!decision.start_now);
                    assert!(live.div_ceil(decision.trigger - live) <= 4);
                }
            }
        }
    }

    #[test]
    fn saturated_runway_requires_proportional_allocation_progress() {
        for live in [MIN_GOAL, 16 * MIN_GOAL, 256 * MIN_GOAL, 4096 * MIN_GOAL] {
            for rate in [1, MIN_GOAL, u64::MAX] {
                let decision = decide(Inputs {
                    live,
                    previous_goal: live * 2,
                    expected_work: live,
                    allocation_per_second: u64::MAX,
                    mark_per_cpu_second: Some(rate),
                    cpu_capacity: 1,
                    max_workers: 64,
                    active: false,
                    fixed_goal: false,
                    feedback: Feedback::default(),
                });
                assert!(decision.trigger >= live + live / 4);
                assert!(decision.trigger <= decision.goal);
                // At most four full scans per live-size worth of allocation,
                // independent of the absolute live-set size.
                assert!(live.div_ceil(decision.trigger - live) <= 4);
            }
        }
        assert_eq!(minimum_trigger(u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(minimum_trigger(0, 0), MIN_GOAL / 4);
    }

    #[test]
    fn formula_capacity_and_active_goal() {
        for cpus in [1, 2, 5, 64] {
            let decision = decide(Inputs {
                cpu_capacity: cpus,
                ..input()
            });
            assert_eq!(
                decision.runway,
                mul_div_ceil(4 * MIN_GOAL, MIN_GOAL, u128::from(MIN_GOAL) * cpus as u128) * 2
            );
            assert!(decision.trigger >= MIN_GOAL);
            assert!(decision.trigger <= decision.goal);
        }
        assert!(
            decide(Inputs {
                active: true,
                allocation_per_second: 0,
                ..input()
            })
            .goal
                >= 4 * MIN_GOAL
        );
    }

    #[test]
    fn rate_windows_spikes_slowdowns_and_invalid_clocks() {
        let mut sampler = Sampler::default();
        sampler.allocation(0, 0);
        sampler.allocation(1_000_000_000, 100);
        assert_eq!(sampler.allocation_rate, 100);
        sampler.allocation(2_000_000_000, 1100);
        assert_eq!(sampler.allocation_rate, 1000);
        sampler.allocation(3_000_000_000, 1100);
        assert_eq!(sampler.allocation_rate, 750);
        sampler.mark(1000, Some(1_000_000_000));
        sampler.mark(1000, Some(2_000_000_000));
        assert_eq!(sampler.mark_rate, Some(500));
        sampler.mark(0, Some(0));
        assert_eq!(sampler.mark_rate, None);
        sampler.allocation(2, 3);
        assert_eq!(sampler.allocation_rate, 0);
        sampler.allocation(2, 4);
        assert_eq!(sampler.allocation_rate, 0);
        sampler.mark(100, Some(100));
        sampler.allocation(6_000_000_002, 1000);
        assert_eq!(sampler.mark_rate, None);
    }

    #[test]
    fn partial_allocation_samples_survive_collection_resumes() {
        for pause in [0, 1_000_000, 10_000_000_000u64] {
            let mut sampler = Sampler::default();
            sampler.set_enabled_for_test(true);
            sampler.allocation(0, 0);
            let (mut time, mut bytes) = (0, 0);
            for sample in 1..=32 {
                time += ALLOCATION_SAMPLE_NS / 16;
                bytes += 65536;
                assert!(sampler.sample_due(bytes));
                sampler.allocation(time, bytes);
                assert!(!sampler.sample_due(bytes + 65535));
                assert_eq!(
                    sampler.allocation_rate,
                    if sample < 16 { 0 } else { 1_048_576_000 }
                );
                // Neither collection time nor unobserved allocation contributes.
                time += pause;
                bytes += 1000;
                sampler.resume_allocation(time, bytes);
                sampler.resume_allocation(time, bytes);
            }
            assert_eq!(sampler.pending_ns, 0);
            assert_eq!(sampler.pending_bytes, 0);
        }
    }

    #[test]
    fn partial_allocation_samples_clear_on_invalid_and_idle_windows() {
        for (next_time, next_bytes) in [(1, 100), (100_000, 100), (200_000, 1)] {
            let mut sampler = Sampler::default();
            sampler.allocation(0, 0);
            sampler.allocation(100_000, 65536);
            assert_ne!(sampler.pending_bytes, 0);
            sampler.mark(100, Some(100));
            sampler.allocation(next_time, next_bytes);
            assert_eq!((sampler.pending_ns, sampler.pending_bytes), (0, 0));
            assert_eq!(sampler.allocation_rate, 0);
            assert_eq!(sampler.mark_rate, None);
        }
        let mut sampler = Sampler::default();
        sampler.allocation(0, 0);
        sampler.allocation(100_000, 65536);
        sampler.mark(100, Some(100));
        sampler.allocation(6_000_100_000, 65542);
        assert_eq!(
            sampler.allocation_rate, 1,
            "idle sample discards prior burst"
        );
        assert_eq!(sampler.mark_rate, None);
        assert_eq!((sampler.pending_ns, sampler.pending_bytes), (0, 0));
    }

    #[test]
    fn allocation_bursts_share_a_stable_sampling_window() {
        for pieces in [1u64, 10, 1000] {
            let mut sampler = Sampler::default();
            sampler.allocation(0, 0);
            for i in 1..pieces {
                sampler.allocation(i * ALLOCATION_SAMPLE_NS / pieces, i * 1_000_000 / pieces);
                assert_eq!(sampler.allocation_rate, 0);
            }
            sampler.allocation(ALLOCATION_SAMPLE_NS, 1_000_000);
            assert_eq!(sampler.allocation_rate, 1_000_000_000);
            sampler.allocation(2 * ALLOCATION_SAMPLE_NS, 3_000_000);
            assert_eq!(sampler.allocation_rate, 2_000_000_000);
        }
    }

    #[test]
    fn extreme_rates_and_sizes_preserve_bounds() {
        for live in [0, 1, MIN_GOAL, u64::MAX / 2, u64::MAX] {
            for rate in [0, 1, u64::MAX] {
                for cpus in [0, 1, 5, 64] {
                    let result = decide(Inputs {
                        live,
                        previous_goal: live,
                        expected_work: live,
                        allocation_per_second: rate,
                        mark_per_cpu_second: Some(rate),
                        cpu_capacity: cpus,
                        ..input()
                    });
                    assert!(result.goal >= live);
                    assert!(result.trigger >= live && result.trigger <= result.goal);
                }
            }
        }
    }

    #[test]
    fn full_width_capacity_preserves_runway() {
        for cpus in [2, 5, 64] {
            let decision = decide(Inputs {
                expected_work: u64::MAX,
                allocation_per_second: 1,
                mark_per_cpu_second: Some(u64::MAX),
                cpu_capacity: cpus,
                ..input()
            });
            assert_eq!(decision.runway, if cpus == 2 { 6 } else { 2 });
            let decision = decide(Inputs {
                expected_work: u64::MAX,
                allocation_per_second: cpus as u64,
                mark_per_cpu_second: Some(u64::MAX),
                cpu_capacity: cpus,
                ..input()
            });
            assert_eq!(decision.runway, if cpus < 64 { 10 } else { 8 });
        }
    }

    #[test]
    fn invalid_allocation_samples_discard_stale_mark_rate() {
        for (ns, bytes) in [(1, 101), (0, 101), (2, 99)] {
            let mut sampler = Sampler::default();
            sampler.allocation(1, 100);
            sampler.mark(1000, Some(1));
            sampler.allocation(ns, bytes);
            assert_eq!(sampler.mark_rate, None);
            assert_eq!(sampler.allocation_rate, 0);
            assert_eq!(sampler.decision(input()).runway, MIN_GOAL);
            sampler.allocation(ns + 1_000_000_000, bytes + 100);
            assert_eq!(sampler.allocation_rate, 100);
            assert_eq!(sampler.mark_rate, None);
            sampler.mark(100, Some(1_000_000_000));
            assert_eq!(sampler.mark_rate, Some(100));
        }
    }

    #[test]
    fn soft_goal_bounds_derived_assist_and_preserves_live_floor() {
        for limit in [0, 1, 1024, u64::MAX] {
            for live in [0, 512, 2048, u64::MAX] {
                let mut input = input();
                input.live = live;
                input.feedback.soft_limit = Some(limit);
                input.allocation_per_second = 1_000_000;
                input.mark_per_cpu_second = Some(1);
                let bounded = decide(input);
                assert!(bounded.goal >= live);
                assert!(bounded.goal <= limit.max(live));
                assert!(bounded.trigger <= bounded.goal);
                assert_eq!(bounded.overshoot_budget, bounded.goal / 8);
                input.fixed_goal = true;
                input.previous_goal = bounded.goal;
                input.feedback.soft_limit = None;
                let equivalent = decide(input);
                assert_eq!(
                    bounded.assist_work_per_byte_ppm,
                    equivalent.assist_work_per_byte_ppm
                );
            }
        }
    }

    #[test]
    fn disabled_pacer_preserves_soft_memory_trigger() {
        use super::super::*;
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        {
            let mut state = runtime().heap.lock().unwrap();
            state.pacer.enabled = false;
            state.threshold_bytes = usize::MAX;
            state.pacer_trigger = 1;
        }
        let mut root = willow_alloc(1024);
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut root) };
        assert!(!allocation_should_collect_with_sync_in(
            crate::runtime::current(),
            true
        ));
        willow_gc_set_memory_limit(1);
        assert!(allocation_should_collect_with_sync_in(
            crate::runtime::current(),
            true
        ));
        collect_internal();
        assert!(!allocation_should_collect_with_sync_in(
            crate::runtime::current(),
            true
        ));
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_root() };
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
    #[test]
    fn runtime_completed_cpu_excess_adjusts_next_goal() {
        use super::super::*;
        use crate::gc_telemetry::{pacing, with_completed_cpu_for_test};
        let _guard = isolated_runtime();
        for (cpu, expected_flags, expected_goal) in [
            (Some(0), 0, MIN_GOAL),
            (Some(u64::MAX / 64), CPU_NORMAL | CPU_HARD, 2 * MIN_GOAL),
            (None, CPU_MISSING, MIN_GOAL),
        ] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
            runtime()
                .heap
                .lock()
                .unwrap()
                .pacer
                .set_enabled_for_test(true);
            with_completed_cpu_for_test(cpu, || {
                // More than a full history window: verify sustained feedback,
                // not just a synthetic call to the deterministic controller.
                for cycle in 1..=10 {
                    collect_internal();
                    let snapshot = pacing::snapshot();
                    assert_eq!(crate::gc_telemetry::snapshot().major_cycles, cycle);
                    assert_eq!(
                        snapshot.decision.reasons & (CPU_NORMAL | CPU_HARD | CPU_MISSING),
                        expected_flags
                    );
                    assert_eq!(snapshot.decision.goal_bytes, expected_goal);
                    let state = runtime().heap.lock().unwrap();
                    assert_eq!(state.threshold_bytes as u64, expected_goal);
                }
            });
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }

    #[test]
    fn cpu_budget_thresholds_and_missing_windows() {
        for (cpu, flags) in [
            (0, 0),
            (250, 0),
            (251, CPU_NORMAL),
            (500, CPU_NORMAL),
            (501, CPU_NORMAL | CPU_HARD),
        ] {
            let d = decide(Inputs {
                feedback: Feedback {
                    window_ns: 1000,
                    gc_cpu_ns: Some(cpu),
                    ..Feedback::default()
                },
                ..input()
            });
            assert_eq!(d.reasons & (CPU_NORMAL | CPU_HARD | CPU_MISSING), flags);
        }
        for cpu in [None, Some(0), Some(u64::MAX)] {
            let d = decide(Inputs {
                feedback: Feedback {
                    gc_cpu_ns: cpu,
                    ..Feedback::default()
                },
                ..input()
            });
            assert_ne!(d.reasons & CPU_MISSING, 0);
        }
    }

    #[test]
    fn fractional_workers_and_duty_repayment() {
        for cpus in [1, 2, 5, 64] {
            let sum: u64 = (0..65).map(|i| worker_duty(cpus, i)).sum();
            assert_eq!(sum, cpus as u64 * NORMAL_CPU);
            let d = decide(Inputs {
                cpu_capacity: cpus,
                ..input()
            });
            assert_eq!(d.workers * SCALE + d.fractional_duty_ppm, sum);
        }
        assert_eq!(duty_delay(Some(100), 100, 250_000), 300);
        assert_eq!(duty_delay(Some(100), 500, 250_000), 0);
        assert_eq!(duty_delay(None, 100, 500_000), 100);
        assert_eq!(duty_delay(Some(u64::MAX), 1, 1), u64::MAX - 1);
        assert_eq!(
            decide(Inputs {
                cpu_capacity: 64,
                max_workers: 2,
                ..input()
            })
            .workers,
            2
        );
        assert_eq!(
            decide(Inputs {
                max_workers: 0,
                ..input()
            })
            .workers,
            0
        );
    }

    #[test]
    fn work_pressure_and_exhaustion_inputs() {
        let base = decide(input());
        assert!(
            decide(Inputs {
                feedback: Feedback {
                    root_work: MIN_GOAL,
                    ..Feedback::default()
                },
                ..input()
            })
            .runway
                > base.runway
        );
        for feedback in [
            Feedback {
                occupied: u64::MAX,
                ..Feedback::default()
            },
            Feedback {
                pressure: true,
                ..Feedback::default()
            },
            Feedback {
                allocator_failed: true,
                ..Feedback::default()
            },
        ] {
            assert!(
                decide(Inputs {
                    feedback,
                    ..input()
                })
                .start_now
            );
        }
    }

    #[test]
    fn smoothed_improvements_converge_and_spikes_are_immediate() {
        let mut s = Sampler::default();
        s.mark(1000, Some(1_000_000_000));
        for _ in 0..20 {
            s.mark(2000, Some(1_000_000_000));
        }
        assert!(s.mark_rate.unwrap() >= 1990);
        s.mark(100, Some(1_000_000_000));
        assert_eq!(s.mark_rate, Some(100));
        s.allocation(0, 0);
        s.allocation(1_000_000_000, 1000);
        for i in 2..=21 {
            s.allocation(i * 1_000_000_000, 1000);
        }
        assert!(s.allocation_rate <= 4);
        s.allocation(22_000_000_000, 1_001_000);
        assert_eq!(s.allocation_rate, 1_000_000);
    }

    #[test]
    fn decision_publication_is_a_coherent_group() {
        use super::super::*;
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        std::thread::scope(|scope| {
            scope.spawn(crate::runtime::serving(|| {
                for n in 1..=10_000 {
                    publish_decision_in(
                        crate::runtime::current(),
                        Decision {
                            goal: n * 2,
                            trigger: n,
                            ..Decision::default()
                        },
                    );
                }
            }));
            scope.spawn(crate::runtime::serving(|| {
                for _ in 0..10_000 {
                    let s = crate::gc_telemetry::pacing::snapshot();
                    assert_eq!(s.decision.goal_bytes, s.decision.trigger_bytes * 2);
                }
            }));
        });
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }

    #[test]
    fn nested_cpu_window_preserves_hard_budget_and_missing_reasons() {
        use super::super::*;
        use crate::gc_telemetry::pacing;
        let _guard = isolated_runtime();
        for missing in [None, Some(0), Some(8)] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
            crate::runtime::current().telemetry.pacing.begin_major(100);
            for i in 0..9 {
                crate::runtime::current().telemetry.pacing.cycle(
                    100 + i * 10,
                    106 + i * 10,
                    (missing != Some(i)).then_some(6),
                    true,
                );
            }
            crate::runtime::current()
                .telemetry
                .pacing
                .cycle(100, 200, Some(1), false);
            let snapshot = pacing::snapshot();
            let d = decide(Inputs {
                feedback: Feedback {
                    window_ns: snapshot.window_end_ns - snapshot.window_start_ns,
                    gc_cpu_ns: (snapshot.window_cpu_missing == 0).then_some(snapshot.window_cpu_ns),
                    ..Feedback::default()
                },
                ..input()
            });
            if missing.is_none() {
                assert_eq!(snapshot.window_cpu_ns, 55);
                assert_eq!(
                    d.reasons & (CPU_NORMAL | CPU_HARD | CPU_MISSING),
                    CPU_NORMAL | CPU_HARD
                );
            } else {
                assert_eq!(
                    d.reasons & (CPU_NORMAL | CPU_HARD | CPU_MISSING),
                    CPU_MISSING
                );
            }
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }

    #[test]
    fn fixed_goal_keeps_derived_outputs_consistent() {
        let i = Inputs {
            fixed_goal: true,
            ..input()
        };
        let d = decide(i);
        assert_eq!(d.goal, i.previous_goal);
        assert_eq!(d.overshoot_budget, d.goal / 8);
        assert!(d.trigger <= d.goal);
        let cold = decide(Inputs {
            mark_per_cpu_second: None,
            ..i
        });
        assert_eq!(
            cold.assist_work_per_byte_ppm,
            mul_div_ceil(i.expected_work, SCALE, u128::from(i.previous_goal - i.live))
        );
        assert!(d.assist_work_per_byte_ppm < cold.assist_work_per_byte_ppm);
        let d = decide(Inputs {
            live: i.previous_goal * 2,
            ..i
        });
        assert_eq!(d.goal, i.previous_goal * 2);
    }

    #[test]
    fn output_ranges_cover_independent_extremes() {
        for live in [0, 1, MIN_GOAL, u64::MAX] {
            for work in [0, 1, MIN_GOAL, u64::MAX] {
                for allocation in [0, 1, MIN_GOAL, u64::MAX] {
                    for cpus in [0, 1, 2, 5, usize::MAX] {
                        let d = decide(Inputs {
                            live,
                            expected_work: work,
                            allocation_per_second: allocation,
                            cpu_capacity: cpus,
                            ..input()
                        });
                        assert!(d.goal >= live);
                        assert!(d.trigger >= live && d.trigger <= d.goal);
                        assert!(d.fractional_duty_ppm < SCALE);
                        assert!(d.workers <= 64);
                        assert!(d.overshoot_budget <= d.goal);
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "reference-host measurement; run explicitly with --ignored --nocapture"]
    fn pacer_reference_measurement() {
        use super::super::*;
        let _guard = isolated_runtime();
        for n in [10_000, 100_000, 1_000_000] {
            let start = std::time::Instant::now();
            for _ in 0..n {
                std::hint::black_box(decide(std::hint::black_box(input())));
            }
            println!(
                "PACER_MODEL iterations={n} elapsed_ns={}",
                start.elapsed().as_nanos()
            );
        }
        for paced in [false, true] {
            for payload in [64, 512, 4096] {
                // SAFETY: The test controls its isolated runtime at this reset boundary; no
                // other mutator or subsequent access relies on the discarded heap.
                unsafe { reset_internal() };
                runtime()
                    .heap
                    .lock()
                    .unwrap()
                    .pacer
                    .set_enabled_for_test(paced);
                let mut roots = [std::ptr::null_mut(); 128];
                for root in &mut roots {
                    // SAFETY: The slot storage stays live and stationary through the matching
                    // pop, including during collection.
                    unsafe { willow_push_root(root) };
                    *root = willow_alloc(payload);
                }
                let start = std::time::Instant::now();
                let mut overshoot = 0u64;
                let mut peak = 0u64;
                for _ in 0..128 {
                    for _ in 0..64 {
                        std::hint::black_box(willow_alloc(payload));
                    }
                    let state = runtime().heap.lock().unwrap();
                    let occupied = memory_inputs(&state).occupied;
                    peak = peak.max(occupied);
                    overshoot =
                        overshoot.max(occupied.saturating_sub(state.threshold_bytes as u64));
                }
                willow_gc_collect();
                let elapsed = crate::gc_telemetry::elapsed_ns(start);
                let stats = crate::gc_telemetry::snapshot();
                let p = crate::gc_telemetry::pacing::snapshot();
                let m = crate::gc_telemetry::measurement::snapshot();
                println!(
                    "PACER_RUNTIME enabled={paced} payload={payload} allocations=8192 wall_ns={elapsed} peak_bytes={peak} overshoot_bytes={overshoot} gc_cpu_ns={} missing_cpu_cycles={} pause_max_ns={} assist_samples={} assist_cpu_ns={} assist_demand_ppm={} reasons={}",
                    p.gc_cpu_ns,
                    p.cpu_missing_cycles,
                    stats.major_pauses.max_ns,
                    m.assist_samples,
                    m.assist_cpu_ns,
                    p.decision.assist_work_per_byte_ppm,
                    p.decision.reasons
                );
                for _ in &roots {
                    // SAFETY: The removed shadow-stack entries belong to this operation and
                    // their slot storage is still live.
                    unsafe { willow_pop_root() };
                }
                // SAFETY: The test controls its isolated runtime at this reset boundary; no
                // other mutator or subsequent access relies on the discarded heap.
                unsafe { reset_internal() };
            }
        }
    }
}
