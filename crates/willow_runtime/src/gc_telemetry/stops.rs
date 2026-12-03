//! Stop requests are counted at the coordination boundary, including empty
//! heaps and failed collections. V1 cycle totals cannot prove zero STW: an
//! aborted cycle never publishes a V1 sample, and fallback/recovery stops must remain visible.

use super::{GcLatencyV1, WillowGcStatsV1, timestamp_ns};
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

pub const STOP_KINDS: usize = 4;
pub(crate) const EVENT_CAPACITY: usize = 64;
pub(crate) const MAX_EVENT_CAPACITY: usize = 16384;
#[cfg(test)]
fn configured_capacity(value: Option<&str>) -> Option<usize> {
    super::bounded_capacity(value, EVENT_CAPACITY, MAX_EVENT_CAPACITY)
}
pub const STOP_COUNTERS_VALID: u64 = 1;
pub const STOP_EVENTS_LOST: u64 = 2;
pub const STOP_COUNTERS_SATURATED: u64 = 4;
pub const STOP_PROTOCOL_ERROR: u64 = 8;
/// `WILLOW_GC_STOP_TRACE_CAPACITY` was unusable; the default history is kept.
pub const STOP_CONFIG_INVALID: u64 = 16;

#[repr(u32)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum StopReason {
    InitialMark = 1,
    Remark = 2,
    Minor = 3,
    Recovery = 4,
}

/// Counts actual operations, including repeated metadata walks. Counts are
/// accumulated on the collector stack, not through a per-object shared lock.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StopWorkV2 {
    pub metadata_objects: u64,
    pub metadata_bytes: u64,
    pub root_values: u64,
    pub swept_objects: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StopEventV2 {
    pub sequence: u64,
    pub reset_generation: u64,
    pub reason: u32,
    /// 0 = returned normally, 1 = callback unwound, 2 = incomplete protocol.
    pub outcome: u32,
    pub requested_ns: u64,
    pub stopped_ns: u64,
    /// Stop gate was cleared and the coordination lock released. This is NOT
    /// when every resumed thread was next scheduled by the operating system.
    pub released_ns: u64,
    pub work: StopWorkV2,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StopTotalsV2 {
    pub requests: u64,
    pub completed: u64,
    pub aborted: u64,
    /// Request publication through all registered peers acknowledging.
    pub rendezvous: GcLatencyV1,
    /// All peers acknowledged through stop-gate release and lock release.
    pub stopped: GcLatencyV1,
    pub work: StopWorkV2,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StopStatsV2 {
    pub flags: u64,
    pub reset_generation: u64,
    /// Monotonic owner-lifetime identity; reset does not reuse identities.
    pub last_sequence: u64,
    /// Nonzero until that request has actually released the world.
    pub active_sequence: u64,
    pub events_dropped: u64,
    pub events_pending: u64,
    /// Initial mark, remark, minor, recovery, in that order.
    pub by_reason: [StopTotalsV2; STOP_KINDS],
    pub last_event: StopEventV2,
}

/// V2 adds a separately coherent coordination group. V1's complete ABI and
/// symbol remain unchanged. Neither group claims simultaneous heap sampling.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WillowGcStatsV2 {
    pub version: u32,
    pub struct_size: u32,
    pub timestamp_ns: u64,
    pub baseline: WillowGcStatsV1,
    pub stops: StopStatsV2,
    pub workers: super::workers::MarkWorkerStatsV2,
}

/// Whole-stop totals; cache isolation belongs to the contended runtime state,
/// not to unrelated telemetry storage.
#[derive(Clone, Copy, Default)]
pub(crate) struct PauseTotals {
    pub(crate) count: u64,
    pub(crate) total_ns: u64,
    pub(crate) max_ns: u64,
}

const _: () = assert!(std::mem::size_of::<PauseTotals>() == 3 * std::mem::size_of::<u64>());

impl PauseTotals {
    fn record(&mut self, ns: u64) {
        self.count = self.count.saturating_add(1);
        self.total_ns = self.total_ns.saturating_add(ns);
        self.max_ns = self.max_ns.max(ns);
    }
}

struct StopTelemetry {
    stats: StopStatsV2,
    /// Whole request-to-release intervals of all causes. The per-reason
    /// rendezvous and stopped histograms cannot yield this: the longest stop
    /// need not hold either maximum. Kept out of the V2 layout, which is ABI.
    pauses: PauseTotals,
    pending: VecDeque<StopEventV2>,
    capacity: usize,
    configured: Option<usize>,
}

impl Default for StopTelemetry {
    fn default() -> Self {
        Self::with_capacity(Some(EVENT_CAPACITY))
    }
}
impl StopTelemetry {
    fn with_capacity(configured: Option<usize>) -> Self {
        let capacity = configured.unwrap_or(EVENT_CAPACITY);
        Self {
            stats: StopStatsV2 {
                flags: STOP_COUNTERS_VALID
                    | if configured.is_none() {
                        STOP_CONFIG_INVALID
                    } else {
                        0
                    },
                ..Default::default()
            },
            pauses: PauseTotals::default(),
            pending: VecDeque::with_capacity(capacity),
            capacity,
            configured,
        }
    }
}

fn add(value: &mut u64, increment: u64, flags: &mut u64) {
    match value.checked_add(increment) {
        Some(total) => *value = total,
        None => {
            *value = u64::MAX;
            *flags |= STOP_COUNTERS_SATURATED;
        }
    }
}

impl StopTelemetry {
    fn request(&mut self, reason: StopReason, now: u64) -> StopEventV2 {
        let s = &mut self.stats;
        if s.active_sequence != 0 {
            s.flags |= STOP_PROTOCOL_ERROR;
        }
        add(&mut s.last_sequence, 1, &mut s.flags);
        s.active_sequence = s.last_sequence;
        add(
            &mut s.by_reason[reason as usize - 1].requests,
            1,
            &mut s.flags,
        );
        StopEventV2 {
            sequence: s.last_sequence,
            reset_generation: s.reset_generation,
            reason: reason as u32,
            requested_ns: now,
            ..Default::default()
        }
    }

    fn complete(&mut self, event: StopEventV2) {
        let s = &mut self.stats;
        if s.active_sequence != event.sequence
            || s.reset_generation != event.reset_generation
            || event.stopped_ns < event.requested_ns
            || event.released_ns < event.stopped_ns
            || event.outcome == 2
        {
            s.flags |= STOP_PROTOCOL_ERROR;
        }
        if s.active_sequence == event.sequence {
            s.active_sequence = 0;
        }
        let totals = &mut s.by_reason[event.reason as usize - 1];
        add(&mut totals.completed, 1, &mut s.flags);
        if event.outcome != 0 {
            add(&mut totals.aborted, 1, &mut s.flags);
        }
        let rendezvous = event.stopped_ns.saturating_sub(event.requested_ns);
        let stopped = event.released_ns.saturating_sub(event.stopped_ns);
        for (histogram, ns) in [
            (&mut totals.rendezvous, rendezvous),
            (&mut totals.stopped, stopped),
        ] {
            if histogram.count == u64::MAX || histogram.total_ns.checked_add(ns).is_none() {
                s.flags |= STOP_COUNTERS_SATURATED;
            }
            histogram.record(ns);
        }
        self.pauses.record(rendezvous.saturating_add(stopped));
        add(
            &mut totals.work.metadata_objects,
            event.work.metadata_objects,
            &mut s.flags,
        );
        add(
            &mut totals.work.metadata_bytes,
            event.work.metadata_bytes,
            &mut s.flags,
        );
        add(
            &mut totals.work.root_values,
            event.work.root_values,
            &mut s.flags,
        );
        add(
            &mut totals.work.swept_objects,
            event.work.swept_objects,
            &mut s.flags,
        );
        s.last_event = event;
        if self.pending.len() == self.capacity {
            self.pending.pop_front();
            add(&mut s.events_dropped, 1, &mut s.flags);
            s.flags |= STOP_EVENTS_LOST;
        }
        self.pending.push_back(event);
        s.events_pending = self.pending.len() as u64;
    }
}

pub(crate) struct Stops {
    state: LazyLock<Mutex<StopTelemetry>>,
}
impl Stops {
    pub(crate) const fn new() -> Self {
        Self {
            state: LazyLock::new(|| {
                Mutex::new(StopTelemetry::with_capacity(
                    crate::diagnostic_settings::stop_trace_capacity(),
                ))
            }),
        }
    }
}
fn default_owner() -> &'static Stops {
    &super::telemetry().stops
}

pub(crate) struct StopMeasurement<'a> {
    runtime: &'a crate::runtime::Runtime,
    owner: &'a Stops,
    pause: &'a super::pause::PauseTelemetry,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
    event: StopEventV2,
    finished: bool,
}

impl StopMeasurement<'static> {
    #[cfg(test)]
    pub(crate) fn begin(reason: StopReason) -> Self {
        Self::begin_in(crate::runtime::current(), reason)
    }
}

impl<'a> StopMeasurement<'a> {
    pub(crate) fn begin_in(runtime: &'a crate::runtime::Runtime, reason: StopReason) -> Self {
        let telemetry = &runtime.telemetry;
        let owner = &telemetry.stops;
        let event = owner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .request(reason, timestamp_ns());
        telemetry
            .pause
            .begin(event.sequence, event.reason, event.requested_ns);
        Self {
            runtime,
            owner,
            pause: &telemetry.pause,
            _thread: std::marker::PhantomData,
            event,
            finished: false,
        }
    }
}
impl StopMeasurement<'_> {
    pub(crate) fn stopped(&mut self) {
        self.event.stopped_ns = timestamp_ns();
        self.pause.switch(super::pause::Component::Metadata);
    }
    pub(crate) fn work(&mut self) -> &mut StopWorkV2 {
        &mut self.event.work
    }
    pub(crate) fn finish(mut self, aborted: bool) {
        super::observations::work_in(
            self.runtime,
            self.event.reason as usize - 1,
            super::observations::Work {
                objects: self
                    .event
                    .work
                    .metadata_objects
                    .saturating_add(self.event.work.swept_objects),
                slots: self.event.work.root_values,
                metadata_bytes: self.event.work.metadata_bytes,
                ..Default::default()
            },
        );
        self.event.outcome = u32::from(aborted);
        self.event.released_ns = timestamp_ns();
        self.pause.finish(self.event.released_ns, aborted);
        self.owner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .complete(self.event);
        self.finished = true;
    }
}

impl Drop for StopMeasurement<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.event.outcome = 2;
            self.event.released_ns = timestamp_ns();
            self.pause.finish(self.event.released_ns, true);
            self.owner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .complete(self.event);
        }
    }
}

impl Stops {
    /// Finite predeclared stop history; overflow still invalidates the measurement.
    pub fn transport_capacity(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .capacity
    }

    pub fn snapshot_stops(&self) -> StopStatsV2 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stats
    }

    /// Every completed stop, whatever its cause, measured from request to release.
    pub(crate) fn snapshot_pauses(&self) -> PauseTotals {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).pauses
    }

    /// Drain under a short telemetry-only lock. Formatting and I/O occur after the
    /// lock is released, and only after collector election is released by caller.
    pub(super) fn take_events(&self) -> Vec<StopEventV2> {
        let mut telemetry = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let events = telemetry.pending.drain(..).collect();
        telemetry.stats.events_pending = 0;
        events
    }

    pub(super) fn discard_events(&self) {
        let mut telemetry = self.state.lock().unwrap_or_else(|p| p.into_inner());
        telemetry.pending.clear();
        telemetry.stats.events_pending = 0;
    }

    pub(super) fn reset_for_test(&self) {
        let mut telemetry = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let sequence = telemetry.stats.last_sequence;
        let generation = telemetry.stats.reset_generation.saturating_add(1);
        *telemetry = StopTelemetry::with_capacity(telemetry.configured);
        telemetry.stats.last_sequence = sequence;
        telemetry.stats.reset_generation = generation;
    }
}
pub fn transport_capacity() -> usize {
    default_owner().transport_capacity()
}
pub fn snapshot_stops() -> StopStatsV2 {
    default_owner().snapshot_stops()
}
pub(crate) fn snapshot_pauses() -> PauseTotals {
    default_owner().snapshot_pauses()
}
pub(super) fn reset_for_test() {
    default_owner().reset_for_test();
}
#[cfg(test)]
#[path = "stops_tests.rs"]
mod tests;

pub(crate) fn diagnostic_stop() -> Option<StopEventV2> {
    let state = match default_owner().state.try_lock() {
        Ok(state) => state,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    Some(state.stats.last_event)
}
