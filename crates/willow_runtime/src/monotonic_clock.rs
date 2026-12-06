//! One process-wide monotonic origin for runtime deadlines and timestamps.
//!
//! All Runtime instances share this lazy origin: moving a deadline between
//! subsystems or runtimes must not change its meaning. It is established on
//! first projection, not at wall-clock process creation. ABI callers retain
//! their own units, rounding and saturation limits. Raw `Instant` intervals
//! used to measure actual work do not establish another timestamp epoch.
//!
//! Only `now` selects a clock. Test overrides express elapsed time from this
//! same origin, so Instant deadlines and integer projections cannot diverge.
//! Unit tests isolate the override per Runtime; integration fixtures opt into
//! a process-wide override. Neither state nor its lookup exists in production.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);

#[inline]
pub(crate) fn origin() -> Instant {
    *ORIGIN
}

#[inline]
pub(crate) fn now() -> Instant {
    #[cfg(any(test, feature = "deterministic-test-clock"))]
    if let Some(elapsed) = controlled::elapsed() {
        return origin() + elapsed;
    }
    Instant::now()
}

#[inline]
pub(crate) fn since_origin(at: Instant) -> Duration {
    at.saturating_duration_since(origin())
}

#[inline]
pub(crate) fn elapsed() -> Duration {
    // Establish the origin before sampling, including on the very first read.
    let origin = origin();
    now().saturating_duration_since(origin)
}

#[cfg(any(test, feature = "deterministic-test-clock"))]
pub(crate) mod controlled {
    use std::sync::Mutex;
    use std::time::Duration;

    #[cfg(not(test))]
    static ELAPSED: Mutex<Option<Duration>> = Mutex::new(None);

    fn state() -> &'static Mutex<Option<Duration>> {
        #[cfg(test)]
        {
            // Direct ownership avoids a scan over the live test runtimes on
            // every clock read, including telemetry reads during GC work.
            &crate::runtime::current().clock_override
        }
        #[cfg(not(test))]
        {
            &ELAPSED
        }
    }

    pub(super) fn elapsed() -> Option<Duration> {
        *state().lock().expect("test clock lock poisoned")
    }

    #[cfg(test)]
    pub(crate) fn start() {
        let mut elapsed = state().lock().expect("test clock lock poisoned");
        assert!(elapsed.is_none(), "test clock already active");
        *elapsed = Some(Duration::ZERO);
    }

    #[cfg(test)]
    pub(crate) fn advance(by: Duration) {
        *state()
            .lock()
            .expect("test clock lock poisoned")
            .as_mut()
            .expect("test clock must be active") += by;
    }

    #[cfg(test)]
    pub(crate) fn stop() {
        *state().lock().expect("test clock lock poisoned") = None;
    }

    #[cfg(feature = "deterministic-test-clock")]
    pub(crate) fn set_millis(millis: i64) {
        assert!(millis >= 0);
        let next = Duration::from_millis(millis as u64);
        let mut elapsed = state().lock().expect("test clock lock poisoned");
        assert!(
            elapsed.is_none_or(|old| next >= old),
            "test clock regressed"
        );
        *elapsed = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::{
        RuntimeEventKind, WillowRuntimeEventV1, record, willow_runtime_set_event_hook_v1,
    };
    use crate::scheduler::{willow_monotonic_millis, willow_sched_sleep_start};
    use crate::test_sync::SchedulerClock;
    use crate::timer::{willow_time_now_ns, willow_timer_value_sleep};
    use crate::timer_queue::TimerQueue;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};

    unsafe extern "C" fn capture(event: *const WillowRuntimeEventV1, context: *mut c_void) {
        // SAFETY: The registration below keeps both typed records alive through delivery.
        unsafe { &*context.cast::<AtomicU64>() }
            .store(unsafe { (*event).timestamp_ns }, Ordering::Release);
    }

    #[test]
    fn all_projections_share_elapsed_time_after_delayed_first_use() {
        let _runtime = crate::gc::isolated_runtime();
        let clock = SchedulerClock::new();
        clock.advance(Duration::from_nanos(7_123_456_789));
        assert_eq!(willow_time_now_ns(), 7_123_456_789);
        assert_eq!(willow_monotonic_millis(), 7_123);
        assert_eq!(willow_timer_value_sleep(5), 7_129);
        assert_eq!(willow_sched_sleep_start(5), 7_129);
        assert_eq!(crate::gc_telemetry::timestamp_ns(), 7_123_456_789);

        let queue = TimerQueue::new();
        let deadline = now() + Duration::from_millis(5);
        queue.push(1, deadline);
        assert_eq!(queue.earliest_hint_nanos(), 7_128_456_789);
        assert!(!queue.maybe_due(now()));

        let timestamp = AtomicU64::new(u64::MAX);
        // SAFETY: The atomic context stays live until unregistration below.
        unsafe {
            willow_runtime_set_event_hook_v1(
                Some(capture),
                (&timestamp as *const AtomicU64).cast_mut().cast(),
            );
        }
        record(RuntimeEventKind::TaskSpawn, None, 1, 0);
        let first = timestamp.load(Ordering::Acquire);
        clock.advance(Duration::from_millis(5));
        record(RuntimeEventKind::TimerWake, None, 1, 1);
        // SAFETY: Unregister before dropping the context, waiting for all deliveries.
        unsafe { willow_runtime_set_event_hook_v1(None, std::ptr::null_mut()) };
        assert_eq!(first, 7_123_456_789);
        assert_eq!(timestamp.load(Ordering::Acquire), 7_128_456_789);
        assert_eq!(crate::gc_telemetry::timestamp_ns(), 7_128_456_789);
        assert!(queue.maybe_due(now()));
        assert_eq!(queue.wake_due(now(), |_| true, |_| {}), 1);
    }

    #[test]
    fn integer_deadlines_round_only_fractional_ticks() {
        let _runtime = crate::gc::isolated_runtime();
        let clock = SchedulerClock::new();
        for (step, expected_now, expected_deadline) in [
            (Duration::ZERO, 0, 5),
            (Duration::from_nanos(1), 0, 6),
            (Duration::from_nanos(999_998), 0, 6),
            (Duration::from_nanos(1), 1, 6),
            (Duration::from_secs(10), 10_001, 10_006),
        ] {
            clock.advance(step);
            assert_eq!(willow_monotonic_millis(), expected_now);
            assert_eq!(willow_timer_value_sleep(5), expected_deadline as u64);
            assert_eq!(willow_sched_sleep_start(5), expected_deadline);
            assert_eq!(willow_sched_sleep_start(0), expected_now);
            assert_eq!(willow_sched_sleep_start(-1), expected_now);
            assert_eq!(willow_timer_value_sleep(0), 0);
            assert_eq!(willow_timer_value_sleep(-1), 0);
            assert_eq!(since_origin(now()), elapsed());
        }
        assert_eq!(willow_sched_sleep_start(i64::MAX), i64::MAX);
        assert_eq!(willow_timer_value_sleep(i64::MAX), i64::MAX as u64 + 10_001);
    }

    #[test]
    fn process_origin_survives_runtime_changes_and_overrides_are_isolated() {
        let _runtime = crate::gc::isolated_runtime();
        let clock = SchedulerClock::new();
        clock.advance(Duration::from_secs(7));
        let parent_origin = origin();
        // Deliberately do not use serving(): this thread owns another Runtime.
        let (child_origin, child_elapsed) = std::thread::spawn(|| {
            let _runtime = crate::gc::isolated_runtime();
            let clock = SchedulerClock::new();
            clock.advance(Duration::from_secs(13));
            (origin(), elapsed())
        })
        .join()
        .unwrap();
        assert_eq!(child_origin, parent_origin);
        assert_eq!(child_elapsed, Duration::from_secs(13));
        assert_eq!(elapsed(), Duration::from_secs(7));
    }

    #[test]
    fn override_drop_restores_real_clock_and_can_be_reinstalled() {
        let _runtime = crate::gc::isolated_runtime();
        {
            let clock = SchedulerClock::new();
            clock.advance(Duration::from_secs(7));
            assert_eq!(elapsed(), Duration::from_secs(7));
        }
        let before = Instant::now();
        let observed = now();
        assert!(observed >= before && observed <= Instant::now());
        let _clock = SchedulerClock::new();
        assert_eq!(elapsed(), Duration::ZERO);
        assert_eq!(now(), origin());
    }

    #[test]
    fn production_projections_share_a_monotonic_interval() {
        let _runtime = crate::gc::isolated_runtime();
        let before = elapsed();
        let ns = willow_time_now_ns();
        let millis = willow_monotonic_millis();
        let telemetry = crate::gc_telemetry::timestamp_ns();
        let after = elapsed();
        assert!((before.as_nanos()..=after.as_nanos()).contains(&(ns as u128)));
        assert!((before.as_millis()..=after.as_millis()).contains(&(millis as u128)));
        assert!((before.as_nanos()..=after.as_nanos()).contains(&(telemetry as u128)));
    }

    #[cfg(feature = "deterministic-test-clock")]
    #[test]
    fn integration_clock_abi_uses_the_same_override_as_unit_tests() {
        let _runtime = crate::gc::isolated_runtime();
        let _clock = SchedulerClock::new();
        crate::test_clock::willow_test_clock_set_millis(42);
        assert_eq!(elapsed(), Duration::from_millis(42));
        assert_eq!(since_origin(now()), Duration::from_millis(42));
        assert_eq!(willow_time_now_ns(), 42_000_000);
        assert_eq!(willow_monotonic_millis(), 42);
        assert_eq!(crate::gc_telemetry::timestamp_ns(), 42_000_000);
        crate::test_clock::willow_test_clock_set_millis(42);
        crate::test_clock::willow_test_clock_set_millis(43);
        assert_eq!(willow_timer_value_sleep(1), 44);
    }
}
