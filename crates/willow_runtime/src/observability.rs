//! Scheduler/runtime tracing, metrics, and profiling hooks.
//!
//! Recording is allocation-free unless textual tracing is enabled. Hooks are
//! invoked only from call sites that have released scheduler, task-shard,
//! timer, netpoll, and channel locks. A hook must still be fast and must not
//! panic across the C ABI.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Instant;

pub const RUNTIME_EVENT_VERSION: u32 = 1;
pub const RUNTIME_METRICS_VERSION: u32 = 1;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeEventKind {
    TaskSpawn = 1,
    TaskWake = 2,
    TaskPoll = 3,
    TaskPark = 4,
    TaskYield = 5,
    TaskPreempt = 6,
    TaskComplete = 7,
    TaskCancelRequested = 8,
    TaskCancelled = 9,
    TaskPanicked = 10,
    TimerWake = 11,
    NetpollWait = 12,
    NetpollWake = 13,
    ChannelWait = 14,
    BlockingDetach = 15,
    /// A Task had to wait for a blocking-pool queue slot; `value` is the
    /// number of slot waiters after it registered.
    BlockingQueueFull = 16,
}

impl RuntimeEventKind {
    const fn name(self) -> &'static str {
        match self {
            Self::TaskSpawn => "task_spawn",
            Self::TaskWake => "task_wake",
            Self::TaskPoll => "task_poll",
            Self::TaskPark => "task_park",
            Self::TaskYield => "task_yield",
            Self::TaskPreempt => "task_preempt",
            Self::TaskComplete => "task_complete",
            Self::TaskCancelRequested => "task_cancel_requested",
            Self::TaskCancelled => "task_cancelled",
            Self::TaskPanicked => "task_panicked",
            Self::TimerWake => "timer_wake",
            Self::NetpollWait => "netpoll_wait",
            Self::NetpollWake => "netpoll_wake",
            Self::ChannelWait => "channel_wait",
            Self::BlockingDetach => "blocking_detach",
            Self::BlockingQueueFull => "blocking_queue_full",
        }
    }

    const fn is_task_event(self) -> bool {
        matches!(
            self,
            Self::TaskSpawn
                | Self::TaskWake
                | Self::TaskPoll
                | Self::TaskPark
                | Self::TaskYield
                | Self::TaskPreempt
                | Self::TaskComplete
                | Self::TaskCancelRequested
                | Self::TaskCancelled
                | Self::TaskPanicked
                | Self::BlockingDetach
                | Self::BlockingQueueFull
        )
    }
}

/// Stable event record passed to an optional native profiler callback.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct WillowRuntimeEventV1 {
    pub version: u32,
    pub struct_size: u32,
    pub kind: u32,
    /// `u32::MAX` when the event does not belong to a scheduler worker.
    pub worker: u32,
    pub task_id: u64,
    /// Event-specific scalar: count, fd, interest bits, or zero.
    pub value: i64,
    pub timestamp_ns: u64,
}

/// Monotonic cumulative snapshot for diagnostics and benchmarks. Individual
/// counters are atomic; a concurrent snapshot may span adjacent events.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct WillowRuntimeMetricsV1 {
    pub version: u32,
    pub struct_size: u32,
    pub task_spawns: u64,
    pub task_wakes: u64,
    pub task_polls: u64,
    pub task_parks: u64,
    pub task_yields: u64,
    pub task_preempts: u64,
    pub task_completions: u64,
    pub task_cancel_requests: u64,
    pub task_cancellations: u64,
    pub task_panics: u64,
    pub timer_wakes: u64,
    pub netpoll_waits: u64,
    pub netpoll_wakes: u64,
    pub channel_waits: u64,
    pub blocking_detaches: u64,
    /// Tasks that found the bounded blocking-pool queue full and parked as
    /// slot waiters (one per Task, not per re-poll).
    pub blocking_queue_full: u64,
}

// Run-queue telemetry is separate from WillowRuntimeMetricsV1 so its C layout
// stays unchanged. Counters belong to the queue instance and reset with it.
macro_rules! run_queue_metrics {
    ($($field:ident $(=> $getter:ident)?),+ $(,)?) => {
        // Pad worker banks to reduce false sharing on the hot path.
        #[repr(align(64))]
        #[derive(Debug, Default)]
        pub(crate) struct RunQueueMetrics {
            $(pub(crate) $field: AtomicU64,)+
        }

        /// Cumulative queue events. Reads are relaxed and are not a transaction:
        /// concurrent snapshots may span adjacent events. No queue locks or
        /// profiler callbacks are involved in recording or loading the counters.
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct RunQueueMetricsSnapshot {
            $(pub $field: u64,)+
        }

        impl RunQueueMetricsSnapshot {
            pub(crate) fn add(&mut self, other: Self) {
                $(self.$field = self.$field.wrapping_add(other.$field);)+
            }
        }

        impl RunQueueMetrics {
            pub(crate) fn snapshot(&self) -> RunQueueMetricsSnapshot {
                RunQueueMetricsSnapshot {
                    $($field: self.$field.load(Ordering::Relaxed),)+
                }
            }
        }

        $($(
            #[unsafe(no_mangle)]
            #[willow_runtime_macros::ffi_boundary]
            pub extern "C" fn $getter() -> i64 {
                crate::scheduler::read_run_queue_metric(|metrics| {
                    metrics.$field.load(Ordering::Relaxed)
                }) as i64
            }
        )?)+
    };
}

run_queue_metrics! {
    local_pop_hits => willow_sched_local_pop_hits,
    global_pop_hits => willow_sched_global_pop_hits,
    global_pop_attempts => willow_sched_global_pop_attempts,
    steal_attempts => willow_sched_steal_attempts,
    steal_successes => willow_sched_steal_successes,
    steal_failures => willow_sched_steal_failures,
    victim_locks => willow_sched_victim_locks,
    global_pushes, // Shared-only counter: the getter below needs no worker scan.
    local_pushes => willow_sched_local_pushes,
}

/// Global publishes use only the shared bank, so this read stays O(1).
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_sched_global_pushes() -> i64 {
    crate::scheduler::run_queue_global_pushes() as i64
}

/// Read the active scheduler's run-queue counters without scanning its queues.
/// Aggregation is O(worker count); recording an event is O(1).
pub fn run_queue_metrics_snapshot() -> RunQueueMetricsSnapshot {
    crate::scheduler::run_queue_metrics_snapshot()
}

type RuntimeEventHookV1 = unsafe extern "C" fn(*const WillowRuntimeEventV1, *mut c_void);

struct HookRegistration {
    hook: RuntimeEventHookV1,
    context: usize,
    active_callbacks: AtomicUsize,
    wait_lock: Mutex<()>,
    quiescent: Condvar,
}

#[derive(Default)]
struct HookState {
    registration: Option<Arc<HookRegistration>>,
}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

// Fixed thread shards keep always-on poll/park metrics off a shared hot line.
const EVENT_SHARDS: usize = 64;
const SINK_SCHED: u8 = 1;
const SINK_TASK: u8 = 2;
const SINK_HOOK: u8 = 4;
const SINK_UNINITIALIZED: u8 = 8;
const EVENT_KINDS: usize = RuntimeEventKind::BlockingQueueFull as usize;
#[repr(align(128))]
struct EventCounters([AtomicU64; EVENT_KINDS]);

/// One runtime's event metrics and native hook registration. Each runtime
/// reports its own counters and drives only its own registered sink.
pub(crate) struct RuntimeEvents {
    counters: [EventCounters; EVENT_SHARDS],
    sinks: AtomicU8,
    hook_state: Mutex<HookState>,
}

impl RuntimeEvents {
    pub(crate) const fn new() -> Self {
        Self {
            counters: [const { EventCounters([const { AtomicU64::new(0) }; EVENT_KINDS]) };
                EVENT_SHARDS],
            sinks: AtomicU8::new(SINK_UNINITIALIZED),
            hook_state: Mutex::new(HookState { registration: None }),
        }
    }

    fn counter(&self, kind: RuntimeEventKind) -> &AtomicU64 {
        &self.counters[EVENT_SHARD.with(|index| *index)].0[kind as usize - 1]
    }

    fn counter_total(&self, kind: RuntimeEventKind) -> u64 {
        self.counters.iter().fold(0u64, |sum, counters| {
            sum.wrapping_add(counters.0[kind as usize - 1].load(Ordering::Relaxed))
        })
    }

    fn hook_state(&self) -> std::sync::MutexGuard<'_, HookState> {
        #[cfg(test)]
        let state = crate::test_sync::lock(&self.hook_state, "event_hook_registration");
        #[cfg(not(test))]
        let state = self.hook_state.lock();
        state.unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// Shard assignment is a per-thread spreading index, not runtime state.
static NEXT_EVENT_SHARD: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static EVENT_SHARD: usize = NEXT_EVENT_SHARD.fetch_add(1, Ordering::Relaxed) % EVENT_SHARDS;
}
#[cfg(test)]
const BUILT_EVENTS: crate::observation::Counter =
    crate::observation::Counter(crate::observation::Event::BuiltEvents);

#[inline(always)]
pub(crate) fn record(kind: RuntimeEventKind, worker: Option<usize>, task_id: u64, value: i64) {
    let increment = if matches!(
        kind,
        RuntimeEventKind::TimerWake | RuntimeEventKind::NetpollWake
    ) {
        value.max(0) as u64
    } else {
        1
    };
    let owner = crate::runtime::current();
    owner
        .events
        .counter(kind)
        .fetch_add(increment, Ordering::Relaxed);

    // Call sites use constant kinds, so this mask folds at compilation. Always-on
    // counters retain their ABI semantics; optional output has one branch.
    let mask = SINK_SCHED
        | SINK_HOOK
        | SINK_UNINITIALIZED
        | if kind.is_task_event() { SINK_TASK } else { 0 };
    if owner.events.sinks.load(Ordering::Acquire) & mask != 0 {
        record_output(owner, kind, worker, task_id, value);
    }
}

#[cold]
#[inline(never)]
fn record_output(
    owner: &crate::runtime::Runtime,
    kind: RuntimeEventKind,
    worker: Option<usize>,
    task_id: u64,
    value: i64,
) {
    let sched_trace = *owner.diagnostics.sched_trace;
    let task_trace_enabled = *owner.diagnostics.task_trace;
    let trace_bits =
        (u8::from(sched_trace) * SINK_SCHED) | (u8::from(task_trace_enabled) * SINK_TASK);
    // Configuration is immutable, and the RMW preserves concurrent hook updates.
    if owner.events.sinks.load(Ordering::Relaxed) & SINK_UNINITIALIZED != 0 {
        owner.events.sinks.fetch_or(trace_bits, Ordering::Release);
        owner
            .events
            .sinks
            .fetch_and(!SINK_UNINITIALIZED, Ordering::Release);
    }
    let task_trace = task_trace_enabled && kind.is_task_event();
    let registration = if owner.events.sinks.load(Ordering::Acquire) & SINK_HOOK != 0 {
        let state = owner.events.hook_state();
        let registration = state.registration.clone();
        #[cfg(test)]
        tests::before_hook_lease();
        if let Some(registration) = &registration {
            // Acquire the lease before releasing the registration lock. Clearing
            // the hook must not return while a recorder can still use its context.
            registration.active_callbacks.fetch_add(1, Ordering::AcqRel);
        }
        registration
    } else {
        None
    };

    // Metrics are always updated, but the hot scheduler path should not read
    // the clock or build an event when no textual trace or native sink exists.
    if !sched_trace && !task_trace && registration.is_none() {
        return;
    }

    crate::observation::record(crate::observation::Event::BuiltEvents, 1);

    let event = WillowRuntimeEventV1 {
        version: RUNTIME_EVENT_VERSION,
        struct_size: std::mem::size_of::<WillowRuntimeEventV1>() as u32,
        kind: kind as u32,
        worker: worker
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(u32::MAX),
        task_id,
        value,
        timestamp_ns: START.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
    };

    if sched_trace {
        eprintln!(
            "[sched] t_ns={} event={} worker={} task={} value={}",
            event.timestamp_ns,
            kind.name(),
            event.worker,
            event.task_id,
            event.value
        );
    }
    if task_trace {
        eprintln!(
            "[task] t_ns={} event={} worker={} task={} value={}",
            event.timestamp_ns,
            kind.name(),
            event.worker,
            event.task_id,
            event.value
        );
    }

    if let Some(registration) = registration {
        // SAFETY: The registration keeps callback and context paired through delivery. The stack
        // event remains live until the callback returns.
        unsafe { (registration.hook)(&event, registration.context as *mut c_void) };
        if registration.active_callbacks.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _wait = registration
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registration.quiescent.notify_all();
        }
    }
}

/// Register or clear the serving runtime's native profiling callback (the
/// process-default runtime for generated programs).
///
/// Passing `None` clears the callback. The caller owns `context` and must keep
/// it alive until the hook is cleared. Clearing/replacing the hook waits for
/// callbacks already using the prior context. A callback must not itself call
/// this registration function.
///
/// # Safety
/// A supplied callback must safely accept the event and context on any delivering thread.
/// Keep its code and context live through unregistration and completion of in-flight calls.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_runtime_set_event_hook_v1(
    hook: Option<RuntimeEventHookV1>,
    context: *mut c_void,
) {
    let events = &crate::runtime::current().events;
    let mut state = events.hook_state();
    events.sinks.fetch_and(!SINK_HOOK, Ordering::Release);
    let previous = state.registration.take();
    if let Some(previous) = previous {
        let mut wait = previous
            .wait_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while previous.active_callbacks.load(Ordering::Acquire) != 0 {
            #[cfg(test)]
            crate::test_sync::reached("event_hook_quiescence");
            wait = previous
                .quiescent
                .wait(wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
    if let Some(hook) = hook {
        state.registration = Some(Arc::new(HookRegistration {
            hook,
            context: context as usize,
            active_callbacks: AtomicUsize::new(0),
            wait_lock: Mutex::new(()),
            quiescent: Condvar::new(),
        }));
        events.sinks.fetch_or(SINK_HOOK, Ordering::Release);
    }
}

/// Write a versioned cumulative runtime snapshot. Returns 0 on success and -1
/// for a null output pointer.
///
/// # Safety
/// A non-null output must exclusively address one aligned, writable WillowRuntimeMetricsV1
/// for the duration of the call. Its storage may be uninitialized.
///
/// ```compile_fail,E0133
/// willow_runtime::observability::willow_runtime_metrics_snapshot_v1(std::ptr::null_mut());
/// ```
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_runtime_metrics_snapshot_v1(
    out: *mut WillowRuntimeMetricsV1,
) -> i32 {
    if out.is_null() {
        return -1;
    }
    let events = &crate::runtime::current().events;
    let record = WillowRuntimeMetricsV1 {
        version: RUNTIME_METRICS_VERSION,
        struct_size: std::mem::size_of::<WillowRuntimeMetricsV1>() as u32,
        task_spawns: events.counter_total(RuntimeEventKind::TaskSpawn),
        task_wakes: events.counter_total(RuntimeEventKind::TaskWake),
        task_polls: events.counter_total(RuntimeEventKind::TaskPoll),
        task_parks: events.counter_total(RuntimeEventKind::TaskPark),
        task_yields: events.counter_total(RuntimeEventKind::TaskYield),
        task_preempts: events.counter_total(RuntimeEventKind::TaskPreempt),
        task_completions: events.counter_total(RuntimeEventKind::TaskComplete),
        task_cancel_requests: events.counter_total(RuntimeEventKind::TaskCancelRequested),
        task_cancellations: events.counter_total(RuntimeEventKind::TaskCancelled),
        task_panics: events.counter_total(RuntimeEventKind::TaskPanicked),
        timer_wakes: events.counter_total(RuntimeEventKind::TimerWake),
        netpoll_waits: events.counter_total(RuntimeEventKind::NetpollWait),
        netpoll_wakes: events.counter_total(RuntimeEventKind::NetpollWake),
        channel_waits: events.counter_total(RuntimeEventKind::ChannelWait),
        blocking_detaches: events.counter_total(RuntimeEventKind::BlockingDetach),
        blocking_queue_full: events.counter_total(RuntimeEventKind::BlockingQueueFull),
    };
    // SAFETY: The caller lends one aligned output record, which this write initializes.
    unsafe { out.write(record) };
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::{AtomicU64, Ordering};

    static HOOK_TASK: crate::runtime::PerRuntime<AtomicU64> =
        crate::runtime::PerRuntime::new(|| AtomicU64::new(0));

    struct BlockingHookContext {
        entered: AtomicBool,
        release: AtomicBool,
    }

    unsafe extern "C" fn capture(event: *const WillowRuntimeEventV1, context: *mut c_void) {
        // SAFETY: The registration keeps callback and context paired through delivery. The stack
        // event remains live until the callback returns.
        let event = unsafe { &*event };
        HOOK_TASK.store(event.task_id, Ordering::Release);
        let calls = context.cast::<AtomicU64>();
        // SAFETY: The registration keeps callback and context paired through delivery. The stack
        // event remains live until the callback returns.
        unsafe { &*calls }.fetch_add(1, Ordering::AcqRel);
    }

    unsafe extern "C" fn blocking_capture(
        _event: *const WillowRuntimeEventV1,
        context: *mut c_void,
    ) {
        // SAFETY: The registration keeps callback and context paired through delivery. The stack
        // event remains live until the callback returns.
        let context = unsafe { &*context.cast::<BlockingHookContext>() };
        context.entered.store(true, Ordering::Release);
        while !context.release.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
    }

    type LeaseGate = (std::sync::mpsc::Sender<()>, Arc<std::sync::Barrier>);
    static LEASE_GATE: crate::runtime::PerRuntime<Mutex<Option<LeaseGate>>> =
        crate::runtime::PerRuntime::new(|| Mutex::new(None));

    pub(super) fn before_hook_lease() {
        let gate = LEASE_GATE.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.send(()).unwrap();
            release.wait();
        }
    }

    #[test]
    fn hook_clear_cannot_pass_a_recorder_between_lookup_and_lease() {
        let _guard = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("event hook registration lease");
        let calls = AtomicU64::new(0);
        // SAFETY: context lives until both threads join and the hook is cleared.
        unsafe {
            willow_runtime_set_event_hook_v1(
                Some(capture),
                (&calls as *const AtomicU64).cast_mut().cast(),
            )
        };
        let (entered, ready) = std::sync::mpsc::channel();
        let release = Arc::new(std::sync::Barrier::new(2));
        *LEASE_GATE.lock().unwrap() = Some((entered, release.clone()));
        let cleared = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(crate::runtime::serving(|| {
                record(RuntimeEventKind::TaskPoll, None, 9, 0)
            }));
            ready.recv().unwrap();
            let before = crate::test_sync::count("event_hook_registration");
            scope.spawn(crate::runtime::serving(|| {
                // SAFETY: removing the hook waits for every use of its live context.
                unsafe { willow_runtime_set_event_hook_v1(None, std::ptr::null_mut()) };
                cleared.store(true, Ordering::Release);
            }));
            crate::test_sync::until("clear did not contend with the registration lease", || {
                crate::test_sync::count("event_hook_registration") > before
            });
            assert!(!cleared.load(Ordering::Acquire));
            release.wait();
        });
        assert!(cleared.load(Ordering::Acquire));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cached_sink_gate_preserves_trace_filtering_and_late_hooks() {
        const CHILD: &str = "WILLOW_SINK_GATE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            for (sched, task) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command.args(["--exact", "observability::tests::cached_sink_gate_preserves_trace_filtering_and_late_hooks", "--nocapture"])
                    .env(CHILD, "1").env_remove("WILLOW_SCHED_TRACE").env_remove("WILLOW_TASK_TRACE");
                if sched {
                    command.env("WILLOW_SCHED_TRACE", "");
                }
                if task {
                    command.env("WILLOW_TASK_TRACE", "");
                }
                let output = command.output().unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{stderr}");
                assert_eq!(
                    stderr
                        .lines()
                        .filter(|line| line.starts_with("[sched]"))
                        .count(),
                    if sched { 4 } else { 0 }
                );
                assert_eq!(
                    stderr
                        .lines()
                        .filter(|line| line.starts_with("[task]"))
                        .count(),
                    if task { 3 } else { 0 }
                );
                if sched {
                    assert!(
                        stderr.contains("event=timer_wake worker=4294967295 task=0 value=5"),
                        "{stderr}"
                    );
                }
            }
            return;
        }
        let _guard = crate::gc::isolated_runtime();
        record(RuntimeEventKind::TaskPoll, Some(3), 77, 0);
        record(RuntimeEventKind::TimerWake, None, 0, 5);
        let calls = AtomicU64::new(0);
        // SAFETY: hook is removed while its stack context is still live.
        unsafe {
            willow_runtime_set_event_hook_v1(
                Some(capture),
                (&calls as *const AtomicU64).cast_mut().cast(),
            )
        };
        record(RuntimeEventKind::TaskSpawn, Some(3), 77, 0);
        // SAFETY: clearing waits for all uses of context before returning.
        unsafe { willow_runtime_set_event_hook_v1(None, std::ptr::null_mut()) };
        record(RuntimeEventKind::TaskComplete, Some(3), 77, 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            crate::runtime::current()
                .events
                .counter_total(RuntimeEventKind::TimerWake),
            5
        );
    }

    #[test]
    fn observability_01_snapshot_is_versioned_and_null_checked() {
        assert_eq!(
            // SAFETY: The snapshot API accepts null and returns before writing.
            unsafe { willow_runtime_metrics_snapshot_v1(std::ptr::null_mut()) },
            -1
        );
        let mut storage = std::mem::MaybeUninit::<WillowRuntimeMetricsV1>::uninit();
        assert_eq!(
            // SAFETY: storage owns one aligned record, initialized on success.
            unsafe { willow_runtime_metrics_snapshot_v1(storage.as_mut_ptr()) },
            0
        );
        // SAFETY: The snapshot writer returned success.
        let snapshot = unsafe { storage.assume_init() };
        assert_eq!(snapshot.version, RUNTIME_METRICS_VERSION);
        assert_eq!(
            snapshot.struct_size as usize,
            std::mem::size_of::<WillowRuntimeMetricsV1>()
        );
    }

    #[test]
    fn observability_02_record_updates_counter_and_hook() {
        let _guard = crate::gc::isolated_runtime();
        let mut before = WillowRuntimeMetricsV1::default();
        // SAFETY: The typed output owns one aligned, writable record for the call.
        unsafe { willow_runtime_metrics_snapshot_v1(&mut before) };
        let calls = AtomicU64::new(0);
        // SAFETY: The registration retains its callback context through delivery and
        // unregisters before the storage expires.
        unsafe {
            willow_runtime_set_event_hook_v1(
                Some(capture),
                (&calls as *const AtomicU64).cast_mut().cast(),
            )
        };
        record(RuntimeEventKind::TaskSpawn, Some(3), 77, 0);
        // SAFETY: The registration retains its callback context through delivery and
        // unregisters before the storage expires.
        unsafe { willow_runtime_set_event_hook_v1(None, std::ptr::null_mut()) };

        let mut after = WillowRuntimeMetricsV1::default();
        // SAFETY: The typed output owns one aligned, writable record for the call.
        unsafe { willow_runtime_metrics_snapshot_v1(&mut after) };
        assert_eq!(after.task_spawns, before.task_spawns + 1);
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(HOOK_TASK.load(Ordering::Acquire), 77);
    }

    #[test]
    fn observability_03_count_events_add_the_reported_batch() {
        let _guard = crate::gc::isolated_runtime();
        let mut before = WillowRuntimeMetricsV1::default();
        // SAFETY: The typed output owns one aligned, writable record for the call.
        unsafe { willow_runtime_metrics_snapshot_v1(&mut before) };
        record(RuntimeEventKind::TimerWake, None, 0, 5);
        record(RuntimeEventKind::NetpollWake, None, 0, 3);
        let mut after = WillowRuntimeMetricsV1::default();
        // SAFETY: The typed output owns one aligned, writable record for the call.
        unsafe { willow_runtime_metrics_snapshot_v1(&mut after) };
        assert_eq!(after.timer_wakes, before.timer_wakes + 5);
        assert_eq!(after.netpoll_wakes, before.netpoll_wakes + 3);
    }

    #[test]
    fn observability_04_clearing_hook_waits_for_active_context_user() {
        let _guard = crate::gc::isolated_runtime();
        let context = BlockingHookContext {
            entered: AtomicBool::new(false),
            release: AtomicBool::new(false),
        };
        let cleared = AtomicBool::new(false);
        // SAFETY: The registration retains its callback context through delivery and
        // unregisters before the storage expires.
        unsafe {
            willow_runtime_set_event_hook_v1(
                Some(blocking_capture),
                (&context as *const BlockingHookContext).cast_mut().cast(),
            )
        };
        std::thread::scope(|scope| {
            scope.spawn(crate::runtime::serving(|| {
                record(RuntimeEventKind::TaskPoll, Some(0), 91, 0)
            }));
            while !context.entered.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let before = crate::test_sync::count("event_hook_quiescence");
            scope.spawn(crate::runtime::serving(|| {
                // SAFETY: The registration retains its callback context through delivery and
                // unregisters before the storage expires.
                unsafe { willow_runtime_set_event_hook_v1(None, std::ptr::null_mut()) };
                cleared.store(true, Ordering::Release);
            }));
            crate::test_sync::until("hook unregister did not await its active callback", || {
                crate::test_sync::count("event_hook_quiescence") > before
            });
            assert!(!cleared.load(Ordering::Acquire));
            context.release.store(true, Ordering::Release);
        });
        assert!(cleared.load(Ordering::Acquire));
    }

    #[test]
    fn observability_05_no_sink_updates_metrics_without_building_an_event() {
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The registration retains its callback context through delivery and
        // unregisters before the storage expires.
        unsafe { willow_runtime_set_event_hook_v1(None, std::ptr::null_mut()) };
        if *crate::runtime::current().diagnostics.sched_trace
            || *crate::runtime::current().diagnostics.task_trace
        {
            return;
        }
        let before = BUILT_EVENTS.load(Ordering::Relaxed);
        record(RuntimeEventKind::TaskPoll, Some(0), 123, 0);
        assert_eq!(BUILT_EVENTS.load(Ordering::Relaxed), before);
    }
    #[test]
    fn observability_shards_preserve_all_event_totals_after_thread_exit_and_collision() {
        let _guard = crate::gc::isolated_runtime();
        let kinds = [
            RuntimeEventKind::TaskSpawn,
            RuntimeEventKind::TaskWake,
            RuntimeEventKind::TaskPoll,
            RuntimeEventKind::TaskPark,
            RuntimeEventKind::TaskYield,
            RuntimeEventKind::TaskPreempt,
            RuntimeEventKind::TaskComplete,
            RuntimeEventKind::TaskCancelRequested,
            RuntimeEventKind::TaskCancelled,
            RuntimeEventKind::TaskPanicked,
            RuntimeEventKind::TimerWake,
            RuntimeEventKind::NetpollWait,
            RuntimeEventKind::NetpollWake,
            RuntimeEventKind::ChannelWait,
            RuntimeEventKind::BlockingDetach,
            RuntimeEventKind::BlockingQueueFull,
        ];
        let before = kinds.map(|kind| crate::runtime::current().events.counter_total(kind));
        std::thread::scope(|scope| {
            for _ in 0..(EVENT_SHARDS + 8) {
                scope.spawn(crate::runtime::serving(|| {
                    for _ in 0..100 {
                        for kind in kinds {
                            record(kind, None, 0, 1);
                        }
                    }
                }));
            }
        });
        for (index, kind) in kinds.into_iter().enumerate() {
            assert_eq!(
                crate::runtime::current().events.counter_total(kind) - before[index],
                (EVENT_SHARDS as u64 + 8) * 100
            );
        }
    }
}
