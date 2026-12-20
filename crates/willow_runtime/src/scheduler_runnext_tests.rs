//! Channel handoff ownership, fairness and lifecycle regressions.
use super::*;
use crate::channel::{
    willow_channel_new_bounded, willow_channel_recv_i64, willow_channel_recv_ready,
    willow_channel_send_i64,
};

fn as_owner<R>(queues: &RunQueues, worker: usize, f: impl FnOnce() -> R) -> R {
    let depth = SCHED_RUN_DEPTH.with(|value| value.replace(1));
    let previous = CURRENT_WORKER.with(|value| value.replace(worker));
    let result = queues.with_owner(worker, f);
    CURRENT_WORKER.with(|value| value.set(previous));
    SCHED_RUN_DEPTH.with(|value| value.set(depth));
    LOCAL_WAKE_NOTIFICATION_PENDING.with(|value| value.set(false));
    result
}

#[test]
fn runnext_backlog_uses_fifo_without_replacing_slot() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(2);
    as_owner(&queues, 0, || {
        queues.push_channel_wake(1, true);
        queues.push_local(0, 2);
        queues.push_channel_wake(3, true);
        assert_eq!(queues.len(), 3);
        assert_eq!(queues.pop_runnext(0), Some(1));
        assert_eq!(queues.pop_for_worker(0), Some(2));
        assert_eq!(queues.pop_for_worker(0), Some(3));
        assert_eq!(queues.len(), 0);
        assert_eq!(queues.pop_runnext(0), None);
    });
}

#[test]
fn runnext_empty_slot_accepts_a_partner_without_scanning_the_backlog() {
    let _runtime = crate::gc::isolated_runtime();
    for count in [1, 16, 256, 4096] {
        let queues = RunQueues::new(1);
        as_owner(&queues, 0, || {
            for id in 1..=count {
                queues.push_local(0, id);
            }
            for turn in 0..count {
                queues.push_channel_wake(count + turn + 1, true);
                assert_eq!(queues.locals[0].len.load(Ordering::Acquire), count as usize);
                assert_eq!(queues.pop_runnext(0), Some(count + turn + 1));
                assert_eq!(queues.len(), count as usize);
            }
            for id in 1..=count {
                assert_eq!(queues.pop_for_worker(0), Some(id));
            }
            assert_eq!(queues.len(), 0);
            let metrics = queues.metrics_snapshot();
            assert_eq!(metrics.local_pushes, 2 * count);
            assert_eq!(metrics.local_pop_hits, 2 * count);
            assert_eq!(metrics.steal_attempts, 0);
            println!(
                "backlog={count} handoffs={count} local_operations={}",
                4 * count
            );
        });
    }
}

#[test]
fn runnext_thief_takes_ordinary_lanes_before_slot() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(2);
    as_owner(&queues, 0, || {
        queues.push_channel_wake(1, true);
        queues.push_local(0, 2);
        queues.push_spawned(3);
        let mut ordinary = vec![
            queues.pop_for_worker(1).unwrap(),
            queues.pop_for_worker(1).unwrap(),
        ];
        ordinary.sort_unstable();
        assert_eq!(ordinary, [2, 3]);
        assert_eq!(queues.pop_for_worker(1), Some(1));
        assert!(!queues.has_runnext(0));
        assert_eq!(queues.len(), 0);
    });
}

#[test]
fn runnext_foreign_and_off_drive_wakes_use_normal_queues() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(2);
    queues.push_channel_wake(1, true);
    assert!(!queues.has_runnext(0));
    as_owner(&queues, 0, || {
        std::thread::scope(|scope| {
            scope
                .spawn(|| queues.push_channel_wake(2, true))
                .join()
                .unwrap();
        });
        assert!(!queues.has_runnext(0));
        assert_eq!(queues.pop_for_worker(0), Some(1));
        assert_eq!(queues.pop_for_worker(0), Some(2));
    });
}

#[test]
fn runnext_remove_snapshot_and_clear_keep_queue_accounting() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(2);
    as_owner(&queues, 0, || {
        queues.push_channel_wake(1, true);
        assert_eq!(queues.snapshot(), [1]);
        assert!(queues.remove(1));
        assert_eq!(queues.len(), 0);
        assert!(!queues.remove(1));
        queues.push_channel_wake(2, true);
        queues.push_channel_wake(3, true);
        queues.clear();
        assert_eq!(queues.len(), 0);
        assert!(!queues.has_runnext(0));
    });
}

#[test]
fn runnext_owner_and_thief_race_claims_each_token_once() {
    let _watchdog = crate::test_sync::Watchdog::new("runnext token race");
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(2);
    for count in [1, 16, 256, 4096] {
        let barrier = std::sync::Barrier::new(2);
        as_owner(&queues, 0, || {
            std::thread::scope(|scope| {
                let thief = scope.spawn(|| {
                    barrier.wait();
                    let mut stolen = Vec::new();
                    loop {
                        if let Some(id) = queues.pop_for_worker(1) {
                            if id == count + 1 {
                                break;
                            }
                            stolen.push(id);
                        } else {
                            std::thread::yield_now();
                        }
                    }
                    stolen
                });
                barrier.wait();
                let mut owned = Vec::new();
                for id in 1..=count {
                    queues.push_channel_wake(id, true);
                    if let Some(id) = queues.pop_runnext(0) {
                        owned.push(id);
                    }
                }
                // All publications precede the sentinel, which is ordinary FIFO
                // work on the thief's queue; join is the completion signal.
                queues.push_local(1, count + 1);
                owned.extend(thief.join().unwrap());
                while let Some(id) = queues.pop_for_worker(0) {
                    owned.push(id);
                }
                owned.sort_unstable();
                assert_eq!(owned, (1..=count).collect::<Vec<_>>());
                assert_eq!(queues.len(), 0);
                println!("runnext tokens={count} consumed={}", owned.len());
            });
        });
    }
}

unsafe extern "C" fn ready(_: *mut c_void) -> i32 {
    RUNTIME_POLL_READY
}

#[test]
fn runnext_stolen_task_cancellation_and_preemption_use_normal_claims() {
    let _runtime = crate::gc::isolated_runtime();
    for cancelled in [false, true] {
        reset_global_scheduler_for_test();
        replace_global_scheduler_for_test(2);
        let frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
        // SAFETY: The callback does not access the live runtime-allocated frame.
        let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
        assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
        finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
        set_current_task(None);
        let queues = global_run_queues();
        as_owner(queues, 0, || {
            assert!(wake_channel_owner(id));
            assert!(queues.has_runnext(0));
            // A duplicate wake must not duplicate the token.
            assert!(wake_channel_owner(id));
            assert_eq!(queues.len(), 1);
            if cancelled {
                willow_sched_cancel(id);
            }
            CURRENT_WORKER.with(|value| value.set(1));
            let claimed = claim_global_ready_for_worker(1, None);
            assert!(!queues.has_runnext(0));
            if cancelled {
                assert!(claimed.is_none());
                assert_eq!(queues.len(), 0);
            } else {
                assert_eq!(claimed.unwrap().0, id);
                finish_global_poll_boundary(id, GlobalPollBoundary::Preempted);
                set_current_task(None);
                // The stolen task's quantum lease belongs to the thief.
                assert!(claim_global_ready_for_worker(0, None).is_none());
                assert_eq!(claim_global_ready_for_worker(1, None).unwrap().0, id);
                finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
                set_current_task(None);
                assert_eq!(crate::worker_affinity::required_workers(), 0);
                with_global(|sched| sched.complete(id));
            }
        });
    }
}

static CHANNELS: crate::runtime::PerRuntime<Mutex<Vec<crate::gc::GcRootHandle>>> =
    crate::runtime::PerRuntime::new(|| Mutex::new(Vec::new()));
static EXCHANGES: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
static OBSERVED: crate::runtime::PerRuntime<AtomicBool> =
    crate::runtime::PerRuntime::new(|| AtomicBool::new(false));
static PROBE: crate::runtime::PerRuntime<AtomicU64> =
    crate::runtime::PerRuntime::new(|| AtomicU64::new(0));

unsafe extern "C" fn ping_pong(frame: *mut c_void) -> i32 {
    if OBSERVED.load(Ordering::Acquire) {
        return RUNTIME_POLL_READY;
    }
    // SAFETY: The fixture reserves one payload word after the async frame header.
    let index = unsafe {
        *frame
            .cast::<usize>()
            .add(crate::async_frame::ASYNC_FRAME_HEADER_WORDS as usize)
    };
    let (input, output) = {
        let roots = CHANNELS.lock().unwrap();
        (roots[index].load().cast(), roots[1 - index].load().cast())
    };
    // SAFETY: The fixture's roots keep these scalar channels live.
    unsafe {
        if willow_channel_recv_ready(input) == 0 {
            return RUNTIME_POLL_PENDING;
        }
        willow_channel_recv_i64(input);
        let exchanges = EXCHANGES.fetch_add(1, Ordering::AcqRel) + 1;
        crate::preempt::test_clock::TestClock::advance(Duration::from_micros(100));
        if exchanges == 16 {
            // Publish globally from a foreign thread so the pair still has a
            // sole local handoff. Shared work must interrupt inheritance.
            let observer = PROBE.load(Ordering::Acquire);
            std::thread::spawn(crate::runtime::serving(move || wake_global_task(observer)))
                .join()
                .unwrap();
        }
        willow_channel_send_i64(output, 1);
        // Explicitly register the next receive before returning Pending.
        willow_channel_recv_ready(input);
    }
    RUNTIME_POLL_PENDING
}

unsafe extern "C" fn observe(_: *mut c_void) -> i32 {
    OBSERVED.store(true, Ordering::Release);
    // Release both members of the pair using ordinary lifecycle wakeups.
    let ids = with_global(|sched| {
        let mut ids = Vec::new();
        sched.for_each_task(|task| ids.push(task.id));
        ids
    });
    for id in ids {
        wake_global_task(id);
    }
    RUNTIME_POLL_READY
}

#[test]
fn runnext_ping_pong_cannot_starve_an_already_runnable_observer() {
    let _runtime = crate::gc::isolated_runtime();
    let _watchdog = crate::test_sync::Watchdog::new("runnext ping pong fairness");
    reset_global_scheduler_for_test();
    replace_global_scheduler_for_test(1);
    let _single = single_worker_for_test();
    let _clock = crate::preempt::test_clock::TestClock::new();
    let mut roots = CHANNELS.lock().unwrap();
    for _ in 0..2 {
        roots.push(crate::gc::GcRootHandle::new(
            willow_channel_new_bounded(0, 1).cast(),
        ));
    }
    // SAFETY: Both rooted channels remain live until the drive completes.
    unsafe {
        willow_channel_send_i64(roots[0].load().cast(), 1);
    }
    drop(roots);
    let observer_frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
    // SAFETY: The observer uses only fixture state, not frame payload.
    let observer = unsafe { willow_sched_spawn_cooperative(observe, observer_frame) } as u64;
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, observer);
    finish_global_poll_boundary(observer, GlobalPollBoundary::Pending);
    set_current_task(None);
    PROBE.store(observer, Ordering::Release);
    for index in 0..2 {
        let frame = crate::async_frame::willow_async_frame_alloc(1, 0).cast::<c_void>();
        // SAFETY: The allocated frame includes the payload word and stays rooted
        // by the scheduler until the callback completes.
        unsafe {
            *frame
                .cast::<usize>()
                .add(crate::async_frame::ASYNC_FRAME_HEADER_WORDS as usize) = index;
            willow_sched_spawn_cooperative(ping_pong, frame);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    as_owner(global_run_queues(), 0, || {
        scheduler_run_loop(None, 0, None, false, Some(deadline));
    });
    assert!(OBSERVED.load(Ordering::Acquire), "observer was starved");
    assert!(Instant::now() < deadline, "observer exceeded hang guard");
    let exchanges = EXCHANGES.load(Ordering::Acquire);
    assert!(
        (16..=18).contains(&exchanges),
        "observer ran after {exchanges} exchanges"
    );
    CHANNELS.lock().unwrap().clear();
}

#[test]
fn runnext_affine_blocked_wake_reroutes_to_its_owner() {
    let _runtime = crate::gc::isolated_runtime();
    reset_global_scheduler_for_test();
    replace_global_scheduler_for_test(2);
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0);
    // SAFETY: The callback does not access the rooted frame payload.
    let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
    let queues = global_run_queues();
    as_owner(queues, 0, || {
        CURRENT_WORKER.with(|worker| worker.set(1));
        assert_eq!(claim_global_ready_for_worker(1, None).unwrap().0, id);
        finish_global_poll_boundary(id, GlobalPollBoundary::Preempted);
        set_current_task(None);
        assert_eq!(claim_global_ready_for_worker(1, None).unwrap().0, id);
        finish_global_poll_boundary(id, GlobalPollBoundary::BlockedSyscall);
        set_current_task(None);
        CURRENT_WORKER.with(|worker| worker.set(0));
        assert!(wake_channel_owner(id));
        assert!(queues.has_runnext(0));
        assert!(claim_global_ready_for_worker(0, None).is_none());
        assert!(!queues.has_runnext(0));
        assert_eq!(queues.len(), 1);
        CURRENT_WORKER.with(|worker| worker.set(1));
        assert_eq!(claim_global_ready_for_worker(1, None).unwrap().0, id);
        finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
        set_current_task(None);
        assert_eq!(crate::worker_affinity::required_workers(), 0);
        with_global(|sched| sched.complete(id));
    });
}

static CLEANED: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
unsafe extern "C" fn cleanup(_: *mut c_void) {
    CLEANED.fetch_add(1, Ordering::Release);
}

#[test]
fn runnext_cancelled_slot_dispatches_registered_cleanup_once() {
    let _runtime = crate::gc::isolated_runtime();
    reset_global_scheduler_for_test();
    replace_global_scheduler_for_test(1);
    let _single = single_worker_for_test();
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0);
    // SAFETY: Both callbacks accept the allocated frame and do not access its payload.
    let id = unsafe {
        let id = willow_sched_spawn_cooperative(ready, frame) as u64;
        willow_sched_set_cancel_fn_cooperative(id, cleanup, 0);
        id
    };
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
    set_current_task(None);
    as_owner(global_run_queues(), 0, || {
        assert!(wake_channel_owner(id));
        willow_sched_cancel(id);
        assert!(global_run_queues().has_runnext(0));
    });
    willow_sched_run();
    assert_eq!(CLEANED.load(Ordering::Acquire), 1);
    assert_eq!(global_run_queues().len(), 0);
    assert!(!wake_channel_owner(id));
}

#[test]
fn runnext_backlog_keeps_older_foreign_inbox_order() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(2);
    as_owner(&queues, 0, || {
        queues.push_channel_wake(2, true);
        std::thread::scope(|scope| {
            scope.spawn(|| queues.push_local(0, 1)).join().unwrap();
        });
        queues.push_channel_wake(3, true);
        assert_eq!(queues.pop_runnext(0), Some(2));
        assert_eq!(queues.pop_for_worker(0), Some(1));
        assert_eq!(queues.pop_for_worker(0), Some(3));
        assert_eq!(queues.len(), 0);
    });
}

#[test]
fn runnext_without_inheritance_gets_a_bounded_turn_among_yields() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(1);
    as_owner(&queues, 0, || {
        queues.push_channel_wake(1, true);
        queues.push_local(0, 2);
        let mut seen = false;
        for _ in 0..RUNNEXT_TURN {
            let id = queues.pop_for_worker(0).unwrap();
            if id == 1 {
                seen = true;
                break;
            }
            queues.push_local(0, id);
        }
        assert!(seen);
        queues.clear();
        assert_eq!(queues.len(), 0);
    });
}

#[test]
fn runnext_without_inheritance_is_not_hidden_by_a_pinned_backlog() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(1);
    as_owner(&queues, 0, || {
        queues.push_channel_wake(1, true);
        queues.push_pinned(0, 2);
        queues.push_local(0, 3);
        let mut seen = false;
        for _ in 0..RUNNEXT_TURN {
            let id = queues.pop_for_worker(0).unwrap();
            if id == 1 {
                seen = true;
                break;
            }
            if id == 2 {
                queues.push_pinned(0, id);
            } else {
                queues.push_local(0, id);
            }
        }
        assert!(seen, "pinned and FIFO work starved the expired handoff");
        queues.clear();
        assert_eq!(queues.len(), 0);
    });
}

#[test]
fn runnext_multi_channel_wait_preserves_normal_batching() {
    let _runtime = crate::gc::isolated_runtime();
    reset_global_scheduler_for_test();
    replace_global_scheduler_for_test(1);
    let _single = single_worker_for_test();
    let roots: Vec<_> = (0..2)
        .map(|_| crate::gc::GcRootHandle::new(willow_channel_new_bounded(0, 1).cast()))
        .collect();
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0);
    // SAFETY: The callback does not access its rooted frame payload.
    let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    for root in &roots {
        // SAFETY: Both channels remain rooted until exact cancellation cleanup.
        assert_eq!(unsafe { willow_channel_recv_ready(root.load().cast()) }, 0);
    }
    finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
    set_current_task(None);
    as_owner(global_run_queues(), 0, || {
        // SAFETY: The channel is rooted and accepts scalar values.
        unsafe { willow_channel_send_i64(roots[0].load().cast(), 1) };
        assert!(!global_run_queues().has_runnext(0));
        assert_eq!(global_run_queues().len(), 1);
    });
    willow_sched_cancel(id);
    willow_sched_run();
    assert_eq!(global_run_queues().len(), 0);
}

#[test]
fn shared_control_complete_waited_exchange_has_one_task_shard_section() {
    let _runtime = crate::gc::isolated_runtime();
    let _single = single_worker_for_test();
    for exchanges in [1, 16, 256, 4096] {
        reset_global_scheduler_for_test();
        let raw = willow_channel_new_bounded(0, 1);
        let root = crate::gc::GcRootHandle::new(raw.cast());
        let frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
        // SAFETY: The callback does not access the live runtime-allocated frame.
        let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
        assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
        let control = current_channel_control(id).unwrap();
        let tasks = global_task_table();
        let before = tasks.lock_observation.current();
        let links_before =
            crate::observation::Counter(crate::observation::Event::ChannelOwnershipLocks).get();
        let channel_before =
            crate::observation::Counter(crate::observation::Event::ChannelStateLocks).get();
        for value in 0..exchanges {
            // SAFETY: The root retains this integer channel throughout the exchange.
            assert_eq!(unsafe { willow_channel_recv_ready(root.load().cast()) }, 0);
            finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
            set_current_task(None);
            // SAFETY: The rooted channel stores integer values.
            unsafe { willow_channel_send_i64(root.load().cast(), value) };
            assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
            // SAFETY: The reservation is published and the channel remains rooted.
            assert_eq!(
                // SAFETY: The reservation and rooted integer channel remain live.
                unsafe { willow_channel_recv_i64(root.load().cast()) },
                value
            );
        }
        let shards = tasks.lock_observation.current() - before;
        let links = crate::observation::Counter(crate::observation::Event::ChannelOwnershipLocks)
            .get()
            - links_before;
        assert_eq!(shards, exchanges as usize);
        assert_eq!(links, 2 * exchanges as usize);
        assert_eq!(
            crate::observation::Counter(crate::observation::Event::ChannelStateLocks).get()
                - channel_before,
            3 * exchanges as usize,
        );
        assert_eq!(control.channel_ownership().wait_channels().len(), 0);
        println!(
            "exchanges={exchanges} shard_sections={shards} ownership_sections={links} channel_sections={}",
            3 * exchanges
        );
        with_global(|sched| sched.complete(id));
        set_current_task(None);
    }
}

#[test]
fn shared_control_cancel_and_terminal_wake_never_duplicate_queue_tokens() {
    let _runtime = crate::gc::isolated_runtime();
    let _single = single_worker_for_test();
    reset_global_scheduler_for_test();
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
    // SAFETY: The callback accepts this live frame without dereferencing it.
    let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    let control = current_channel_control(id).unwrap();
    finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
    set_current_task(None);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let control = &control;
        let barrier = &barrier;
        let wake = scope.spawn(crate::runtime::serving(move || {
            barrier.wait();
            wake_channel_control(control)
        }));
        barrier.wait();
        willow_sched_cancel(id);
        wake.join().unwrap();
    });
    assert_eq!(global_run_queues().len(), 1);
    assert!(claim_global_ready_for_worker(0, None).is_none());
    assert!(!wake_channel_control(&control));
    assert_eq!(global_run_queues().len(), 0);
    assert_eq!(control.channel_ownership().wait_channels().len(), 0);
}

#[test]
#[cfg(any(
    all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_env = "msvc", target_arch = "x86_64")
))]
fn shared_control_boundary_publishes_a_stack_acquired_after_claim() {
    let _runtime = crate::gc::isolated_runtime();
    let _single = single_worker_for_test();
    reset_global_scheduler_for_test();
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
    // SAFETY: The callback accepts the retained frame without accessing its storage.
    let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    let stack = crate::native_stack::NativeStack::acquire(ready, frame);
    CURRENT_EXECUTION.with(|slot| {
        let mut current = slot.borrow_mut();
        assert!(current.fast_boundary);
        current.stack = Some(stack);
    });
    finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
    assert!(
        global_task_table()
            .with(id, |task| task.native_stack.is_some())
            .unwrap()
    );
    CURRENT_EXECUTION.with(|slot| assert!(slot.borrow().stack.is_none()));
    set_current_task(None);
    with_global(|sched| sched.complete(id));
}

unsafe extern "C" fn shared_control_cleanup(_: *mut c_void) {}

#[test]
fn shared_control_cancellation_claim_discards_the_previous_timer_identity() {
    let _runtime = crate::gc::isolated_runtime();
    let _single = single_worker_for_test();
    reset_global_scheduler_for_test();
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
    // SAFETY: Both callbacks accept the retained frame without reading its storage.
    let id = unsafe {
        spawn_global_task_initialized_inner(
            ready,
            frame,
            Some(shared_control_cleanup),
            |_| {},
            true,
            false,
        )
    };
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    let control = current_channel_control(id).unwrap();
    let old = Instant::now();
    global_task_table().with_mut(id, |task| task.wake_deadline = Some(old));
    finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
    set_current_task(None);
    assert!(wake_channel_control(&control));
    willow_sched_cancel(id);
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    assert_eq!(control.task_state.lifecycle(), TaskLifecycle::Cancelling);
    assert!(
        global_task_table()
            .with(id, |task| task.wake_deadline.is_none())
            .unwrap()
    );
    finish_global_poll_boundary(id, GlobalPollBoundary::Pending);
    set_current_task(None);
    assert!(!timer_entry_is_current(
        global_task_table(),
        TimerWake {
            task_id: id,
            deadline: old
        }
    ));
    with_global(|sched| sched.complete(id));
}

#[test]
fn shared_control_current_handle_rejects_an_aliased_numeric_id() {
    let _runtime = crate::gc::isolated_runtime();
    let _single = single_worker_for_test();
    reset_global_scheduler_for_test();
    let frame = crate::async_frame::willow_async_frame_alloc(0, 0).cast();
    // SAFETY: The callback accepts the retained frame without reading its storage.
    let id = unsafe { willow_sched_spawn_cooperative(ready, frame) } as u64;
    assert_eq!(claim_global_ready_for_worker(0, None).unwrap().0, id);
    let actual = current_channel_control(id).unwrap();
    let alias = Arc::new(crate::panic_context::PanicContext::new(id));
    let old = crate::panic_context::replace_current_context(Some(alias));
    assert!(current_channel_control(id).is_none());
    crate::panic_context::replace_current_context(old);
    assert!(Arc::ptr_eq(&current_channel_control(id).unwrap(), &actual));
    with_global(|sched| sched.complete(id));
    set_current_task(None);
}

#[test]
fn runnext_voluntary_yield_cannot_lend_an_unrelated_quantum() {
    let _runtime = crate::gc::isolated_runtime();
    let _clock = crate::preempt::test_clock::TestClock::new();
    let id = with_global(|sched| sched.spawn_placeholder());
    let scope = crate::preempt::HandoffScope::enter();
    set_current_task(Some(id));
    // SAFETY: A null flag is supported and retains no external storage.
    unsafe {
        crate::preempt::begin_quantum(
            crate::preempt::PreemptConfig::from_env_values(None, Some("10")),
            std::ptr::null(),
        );
    }
    assert!(crate::preempt::HandoffScope::capture(&scope));
    willow_sched_yield();
    assert!(!crate::preempt::HandoffScope::capture(&scope));
    set_current_task(None);
}
