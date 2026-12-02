use std::time::{Duration, Instant};

#[inline]
pub(crate) fn scheduler_now() -> Instant {
    #[cfg(test)]
    if let Some(now) = crate::test_sync::scheduler_time() {
        return now;
    }
    #[cfg(feature = "deterministic-test-clock")]
    {
        crate::test_clock::now()
    }
    #[cfg(not(feature = "deterministic-test-clock"))]
    {
        Instant::now()
    }
}

#[inline]
fn timer_elapsed() -> Duration {
    #[cfg(test)]
    if let Some(elapsed) = crate::test_sync::scheduler_elapsed() {
        return elapsed;
    }
    #[cfg(feature = "deterministic-test-clock")]
    {
        crate::test_clock::elapsed()
    }
    #[cfg(not(feature = "deterministic-test-clock"))]
    {
        VALUE_EPOCH.elapsed()
    }
}

use crate::future;
use crate::future::Poll;
use crate::trace::{GcRootSet, GcTrace, GcVisitor};

#[derive(Debug, Clone)]
pub struct RuntimeTimer {
    deadline: Instant,
}

impl RuntimeTimer {
    pub fn after_millis(ms: i64) -> Self {
        let millis = ms.max(0) as u64;
        Self {
            deadline: scheduler_now() + Duration::from_millis(millis),
        }
    }

    pub fn is_ready(&self) -> bool {
        scheduler_now() >= self.deadline
    }

    pub fn remaining(&self) -> Option<Duration> {
        self.deadline.checked_duration_since(scheduler_now())
    }
}

impl GcTrace for RuntimeTimer {
    fn trace(&self, _visitor: &mut GcVisitor) {}
}

#[derive(Debug, Clone)]
pub struct RuntimeSleepFuture {
    timer: RuntimeTimer,
    roots: GcRootSet,
    completed: bool,
}

impl RuntimeSleepFuture {
    pub fn after_millis(ms: i64) -> Self {
        Self {
            timer: RuntimeTimer::after_millis(ms),
            roots: GcRootSet::default(),
            completed: false,
        }
    }

    pub fn roots(&self) -> &GcRootSet {
        &self.roots
    }

    pub fn roots_mut(&mut self) -> &mut GcRootSet {
        &mut self.roots
    }

    pub fn is_completed(&self) -> bool {
        self.completed
    }

    pub fn remaining(&self) -> Option<Duration> {
        self.timer.remaining()
    }

    pub fn poll(&mut self) -> Poll<()> {
        if self.completed || self.timer.is_ready() {
            self.completed = true;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl GcTrace for RuntimeSleepFuture {
    fn trace(&self, visitor: &mut GcVisitor) {
        self.roots.trace(visitor);
    }
}

// Generated Future<void> values are monotonic millisecond deadlines, not
// pointers. Zero denotes ready. Copies own no native storage, so aliases,
// returns, discarded values, panic recovery and cancellation need no cleanup.
#[cfg(not(feature = "deterministic-test-clock"))]
static VALUE_EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

/// Process-local monotonic nanoseconds, sharing the timer epoch. Saturates
/// after i64::MAX nanoseconds; this is not a wall-clock timestamp.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_time_now_ns() -> i64 {
    duration_ns(timer_elapsed())
}

fn duration_ns(elapsed: Duration) -> i64 {
    elapsed.as_nanos().min(i64::MAX as u128) as i64
}

/// Make an allocation-free sleep value. Round the deadline up: millisecond
/// quantization must never shorten the requested delay. u64 accommodates every
/// nonnegative i64 duration plus process uptime (saturating at the ABI limit).
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_timer_value_sleep(ms: i64) -> u64 {
    if ms <= 0 {
        return 0;
    }
    let elapsed = timer_elapsed();
    let now = elapsed.as_millis().min(u64::MAX as u128) as u64;
    now.saturating_add(u64::from(!elapsed.subsec_nanos().is_multiple_of(1_000_000)))
        .saturating_add(ms as u64)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_timer_value_yield() -> u64 {
    0
}

/// Await a copied deadline through the same scheduler-aware wait as native
/// futures. Bounded chunks avoid Instant overflow even for i64::MAX durations.
/// The `yield()` value (deadline 0) requeues a task behind other runnable
/// work. Native-stack cancellation ends the wait; the ABI row carries the
/// panic effect, so the generated unwind check after the call takes the
/// cancellation edge.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_timer_value_await(deadline: u64) -> u8 {
    if deadline == 0 {
        if crate::scheduler::can_park() {
            crate::scheduler::willow_task_yield();
        }
        return 0;
    }
    loop {
        let now = timer_elapsed().as_millis().min(u64::MAX as u128) as u64;
        let remaining = deadline.saturating_sub(now);
        if remaining == 0 {
            return 0;
        }
        let wait = future::WillowFutureVoid::sleep_after_millis(remaining.min(86_400_000) as i64);
        if !wait.block_until_ready() {
            return 0;
        }
    }
}

/// Returns a WillowFutureVoid that becomes ready after `ms` milliseconds.
/// Non-blocking: does not sleep the calling thread.
/// Use willow_future_is_ready_void to poll, willow_future_await_void to block.
/// The caller owns the handle and must release it with willow_future_release_void.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_runtime_sleep(ms: i64) -> *mut std::ffi::c_void {
    future::void_future_into_raw_pub(future::WillowFutureVoid::sleep_after_millis(ms))
}

/// Returns a ready void future for non-cooperative `yield()` expressions. The
/// scheduler-aware yield path is `await yield()`, lowered to `willow_sched_yield`.
/// The caller owns the handle and must release it with willow_future_release_void.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_runtime_yield() -> *mut std::ffi::c_void {
    future::void_future_into_raw_pub(future::WillowFutureVoid::ready())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_values_allocate_no_native_storage_at_increasing_sizes() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        // Initialize the epoch and TLS counters outside measurement.
        let _ = willow_timer_value_sleep(1);
        for count in [1, 16, 256, 4096] {
            let before = counter::thread_allocations();
            for _ in 0..count {
                std::hint::black_box(willow_timer_value_sleep(60_000));
                let ready = willow_timer_value_yield();
                assert_eq!(willow_timer_value_await(ready), 0);
                assert_eq!(willow_timer_value_await(ready), 0);
            }
            let allocations = counter::thread_allocations() - before;
            assert_eq!(allocations, 0);
            println!("future-values n={count} native_allocations={allocations}");
        }
    }

    #[test]
    fn timer_values_preserve_deadlines_and_copies() {
        for ms in [i64::MIN, -1, 0] {
            assert_eq!(willow_timer_value_sleep(ms), 0);
        }
        assert_eq!(willow_timer_value_yield(), 0);
        let before = Instant::now();
        let value = willow_timer_value_sleep(3);
        let alias = value;
        assert_eq!(willow_timer_value_await(alias), 0);
        assert!(before.elapsed() >= Duration::from_millis(3));
        assert_eq!(willow_timer_value_await(value), 0);
        let huge = willow_timer_value_sleep(i64::MAX);
        assert!(huge >= i64::MAX as u64);
    }

    #[test]
    fn monotonic_clock_conversion_boundaries() {
        for (duration, expected) in [
            (Duration::ZERO, 0),
            (Duration::from_nanos(1), 1),
            (Duration::from_secs(1), 1_000_000_000),
            (Duration::from_nanos(i64::MAX as u64), i64::MAX),
            (Duration::from_nanos(i64::MAX as u64 + 1), i64::MAX),
            (Duration::MAX, i64::MAX),
        ] {
            assert_eq!(duration_ns(duration), expected);
        }
    }

    #[test]
    fn monotonic_clock_elapsed_and_threads() {
        let before = willow_time_now_ns();
        assert!(before >= 0);
        std::thread::sleep(Duration::from_millis(2));
        let other = std::thread::spawn(crate::runtime::serving(willow_time_now_ns_wrapper))
            .join()
            .unwrap();
        let after = willow_time_now_ns();
        assert!(other - before >= 2_000_000);
        assert!(after >= other);
    }

    fn willow_time_now_ns_wrapper() -> i64 {
        willow_time_now_ns()
    }

    #[test]
    fn monotonic_clock_scaling_no_allocations() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        let mut previous = willow_time_now_ns();
        for count in [1, 16, 256, 4096] {
            let before = counter::thread_allocations();
            for _ in 0..count {
                let now = willow_time_now_ns();
                assert!(now >= previous);
                previous = now;
            }
            let allocations = counter::thread_allocations() - before;
            assert_eq!(allocations, 0);
            println!("clock reads={count} allocations={allocations}");
        }
    }

    fn await_and_release(raw: *mut std::ffi::c_void) -> u8 {
        // SAFETY: Every caller passes a fresh sleep or yield constructor result directly here.
        // No borrower sees the token before this sole ownership transfer.
        let owner = unsafe { future::LegacyFutureOwner::<future::WillowFutureVoid>::from_abi(raw) };
        owner.get().block_until_ready();
        0
    }

    #[test]
    fn zero_timer_is_ready_immediately() {
        assert!(RuntimeTimer::after_millis(0).is_ready());
    }

    #[test]
    fn timer_unit_01_negative_sleep_returns_ready_without_panic() {
        assert_eq!(await_and_release(willow_runtime_sleep(-1)), 0);
    }

    #[test]
    fn timer_unit_02_zero_sleep_returns_ready_without_panic() {
        assert_eq!(await_and_release(willow_runtime_sleep(0)), 0);
    }

    #[test]
    fn timer_unit_03_negative_timer_is_ready_immediately() {
        assert!(RuntimeTimer::after_millis(-1).is_ready());
    }

    #[test]
    fn timer_unit_04_positive_timer_reports_remaining_duration() {
        let _runtime = crate::gc::isolated_runtime();
        let clock = crate::test_sync::SchedulerClock::new();
        let timer = RuntimeTimer::after_millis(50);
        assert_eq!(timer.remaining(), Some(Duration::from_millis(50)));
        assert!(!timer.is_ready());
        clock.advance(Duration::from_millis(49));
        assert_eq!(timer.remaining(), Some(Duration::from_millis(1)));
        assert!(!timer.is_ready());
        clock.advance(Duration::from_millis(1));
        assert!(timer.is_ready());
        clock.advance(Duration::from_millis(1));
        assert_eq!(timer.remaining(), None);
    }

    #[test]
    fn timer_unit_05_sleep_future_zero_polls_ready() {
        let mut future = RuntimeSleepFuture::after_millis(0);
        assert_eq!(future.poll(), Poll::Ready(()));
        assert!(future.is_completed());
    }

    #[test]
    fn timer_unit_06_sleep_future_negative_polls_ready() {
        let mut future = RuntimeSleepFuture::after_millis(-10);
        assert_eq!(future.poll(), Poll::Ready(()));
    }

    #[test]
    fn timer_unit_07_sleep_future_positive_starts_pending() {
        let _runtime = crate::gc::isolated_runtime();
        let clock = crate::test_sync::SchedulerClock::new();
        let mut future = RuntimeSleepFuture::after_millis(50);
        assert_eq!(future.poll(), Poll::Pending);
        assert!(!future.is_completed());
        clock.advance(Duration::from_millis(49));
        assert_eq!(future.poll(), Poll::Pending);
        assert!(!future.is_completed());
        clock.advance(Duration::from_millis(1));
        assert_eq!(future.poll(), Poll::Ready(()));
        assert!(future.is_completed());
        assert_eq!(future.poll(), Poll::Ready(()));
    }

    #[test]
    fn timer_unit_08_sleep_future_ready_is_idempotent() {
        let mut future = RuntimeSleepFuture::after_millis(0);
        assert_eq!(future.poll(), Poll::Ready(()));
        assert_eq!(future.poll(), Poll::Ready(()));
    }

    #[test]
    fn timer_unit_09_sleep_future_traces_roots() {
        let mut future = RuntimeSleepFuture::after_millis(0);
        future.roots_mut().push(11);
        future.roots_mut().push(22);
        let mut visitor = GcVisitor::default();
        future.trace(&mut visitor);
        assert_eq!(visitor.roots(), &[11, 22]);
    }

    #[test]
    fn timer_unit_10_sleep_future_roots_start_empty() {
        let future = RuntimeSleepFuture::after_millis(0);
        assert!(future.roots().is_empty());
    }

    #[test]
    fn timer_unit_11_sleep_future_reports_remaining_duration() {
        let _runtime = crate::gc::isolated_runtime();
        let clock = crate::test_sync::SchedulerClock::new();
        let future = RuntimeSleepFuture::after_millis(50);
        assert_eq!(future.remaining(), Some(Duration::from_millis(50)));
        clock.advance(Duration::from_millis(51));
        assert_eq!(future.remaining(), None);
    }

    #[test]
    fn timer_unit_12_runtime_sleep_uses_executor_path() {
        assert_eq!(await_and_release(willow_runtime_sleep(0)), 0);
        assert_eq!(await_and_release(willow_runtime_sleep(1)), 0);
    }

    #[test]
    fn timer_unit_13_runtime_yield_returns_ready_void_future() {
        assert_eq!(await_and_release(willow_runtime_yield()), 0);
    }
}
