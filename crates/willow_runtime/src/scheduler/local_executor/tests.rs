use super::*;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use willow_abi::continuation_frame as abi;

#[derive(Default)]
struct Evidence {
    mode: AtomicUsize,
    count: AtomicUsize,
    started: AtomicUsize,
    dropped: AtomicUsize,
    wrong_owner: AtomicBool,
    finished: AtomicBool,
    foreign_done: AtomicBool,
    notification: Mutex<Option<mpsc::Sender<u64>>>,
}
static EVIDENCE: crate::runtime::PerRuntime<Evidence> =
    crate::runtime::PerRuntime::new(Evidence::default);

struct Capture {
    owner: std::thread::ThreadId,
    first: Cell<bool>,
}
impl Capture {
    fn check_owner(&self) {
        if self.owner != std::thread::current().id() {
            EVIDENCE.wrong_owner.store(true, Ordering::Release);
        }
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.check_owner();
        EVIDENCE.dropped.fetch_add(1, Ordering::Release);
    }
}

const CAPTURE: usize = abi::PARAMETER_SLOT;
fn word(frame: *mut c_void, slot: usize) -> *mut usize {
    // SAFETY: every fixture allocates the prefix plus CAPTURE data slot.
    unsafe {
        frame
            .cast::<usize>()
            .add(willow_abi::async_frame::HEADER_WORDS as usize + slot)
    }
}
unsafe fn release(frame: *mut c_void) {
    // SAFETY: poll/cancel have exclusive access; the zeroed slot makes release idempotent.
    let raw = unsafe { std::ptr::replace(word(frame, CAPTURE), 0) } as *const Capture;
    if !raw.is_null() {
        // SAFETY: the slot transfers its single Rc ownership exactly once.
        unsafe { drop(Rc::from_raw(raw)) };
    }
}
unsafe extern "C" fn child_cancel(frame: *mut c_void) {
    // SAFETY: the fixture stores exactly one Rc-owned native capture in this slot.
    unsafe { release(frame) };
}
unsafe extern "C" fn child_poll(frame: *mut c_void) -> i32 {
    // SAFETY: scope-owned frame and its Rc capture survive each pending poll.
    let capture = unsafe { &*(*word(frame, CAPTURE) as *const Capture) };
    capture.check_owner();
    if !capture.first.replace(true) {
        EVIDENCE.started.fetch_add(1, Ordering::Release);
        if let Some(tx) = willow_abi::sync::recover_lock(EVIDENCE.notification.lock()).as_ref() {
            tx.send(willow_sched_current_task())
                .expect("foreign notifier is listening");
        }
    }
    if EVIDENCE.finished.load(Ordering::Acquire) {
        // SAFETY: completion consumes the one fixture capture on its owner.
        unsafe { release(frame) };
        RUNTIME_POLL_READY
    } else {
        RUNTIME_POLL_PENDING
    }
}
fn frame() -> *mut c_void {
    let capture = Rc::new(Capture {
        owner: std::thread::current().id(),
        first: Cell::new(false),
    });
    let frame = crate::async_frame::willow_async_frame_alloc((CAPTURE + 1) as i64, 0);
    // SAFETY: all these words are in the newly allocated, zero-initialized frame.
    unsafe {
        *word(frame, abi::POLL_SLOT) = child_poll as *const () as usize;
        *word(frame, abi::CANCEL_SLOT) = child_cancel as *const () as usize;
        *word(frame, abi::FLAGS_SLOT) = abi::NATIVE_CLEANUP as usize;
        *word(frame, CAPTURE) = Rc::into_raw(capture) as usize;
    }
    frame
}

unsafe extern "C" fn parent_poll(_: *mut c_void) -> i32 {
    let owner = std::thread::current().id();
    willow_local_executor_enter();
    let scope = global_components()
        .tasks
        .with(willow_sched_current_task(), |task| {
            Arc::clone(task.local_scope().expect("entered scope"))
        })
        .expect("owner task");
    for _ in 0..EVIDENCE.count.load(Ordering::Acquire) {
        let frame = frame();
        // SAFETY: this owner just initialized an unpublished compiler frame.
        let id = unsafe { willow_frame_spawn_local(frame) } as u64;
        let worker = current_worker();
        assert_eq!(
            global_components()
                .tasks
                .with(id, |task| task.required_worker()),
            Some(Some(worker))
        );
        // No thief sees even a never-polled local task. Other runnable work
        // (the foreign-publication waiter) may be stealable; hand it back.
        for thief in 0..4 {
            if thief != worker {
                let queues = &global_components().run_queues;
                if let Some(stolen) = queues.locals[worker].steal() {
                    assert_ne!(stolen, id, "local child was stealable");
                    assert_eq!(
                        global_components()
                            .tasks
                            .with(stolen, |task| task.required_worker()),
                        Some(None),
                        "worker-bound task {stolen} was stealable"
                    );
                    queues.push_global(stolen);
                }
            }
        }
        if EVIDENCE.mode.load(Ordering::Acquire) == 2 {
            willow_sched_cancel(id);
        }
        // SAFETY: the scope roots this nonmoving frame until completion; its
        // compiler counterpart also roots the typed LocalTask handle.
        assert_ne!(unsafe { willow_task_join(frame, id) }, 0);
        assert_eq!(std::thread::current().id(), owner);
        // Completion removes membership and the scope root immediately.
        assert!(willow_abi::sync::recover_lock(scope.children.lock()).is_empty());
    }
    willow_local_executor_exit();
    RUNTIME_POLL_READY
}

// A raw test thread is not a registered scheduler wake source. Keep explicit
// runnable work until it publishes its wake/cancellation; otherwise run_until
// can correctly return idle before the foreign thread is scheduled.
unsafe extern "C" fn await_foreign_publication(_: *mut c_void) -> i32 {
    if EVIDENCE.foreign_done.load(Ordering::Acquire) {
        RUNTIME_POLL_READY
    } else {
        RUNTIME_POLL_YIELD
    }
}

fn exercise(mode: usize, count: usize) {
    let _runtime = crate::runtime::isolated_runtime();
    let _watchdog = crate::test_sync::Watchdog::new("local executor owner wake and cleanup");
    let _workers = crate::runtime::current().workers.override_for_test(4);
    reset_global_scheduler_for_test();
    EVIDENCE.started.store(0, Ordering::Release);
    EVIDENCE.dropped.store(0, Ordering::Release);
    EVIDENCE.wrong_owner.store(false, Ordering::Release);
    *willow_abi::sync::recover_lock(EVIDENCE.notification.lock()) = None;
    EVIDENCE.mode.store(mode, Ordering::Release);
    EVIDENCE.count.store(count, Ordering::Release);
    EVIDENCE.finished.store(mode >= 2, Ordering::Release);
    EVIDENCE.foreign_done.store(false, Ordering::Release);
    let foreign = if mode < 2 {
        let (tx, rx) = mpsc::channel();
        *willow_abi::sync::recover_lock(EVIDENCE.notification.lock()) = Some(tx);
        Some(std::thread::spawn(crate::runtime::serving(move || {
            let id = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("first owner poll must signal");
            let deadline = Instant::now() + Duration::from_secs(20);
            while willow_sched_task_state(id) != 2 {
                assert!(
                    Instant::now() < deadline,
                    "local child must park before notification"
                );
                std::thread::yield_now();
            }
            if mode == 1 {
                willow_sched_cancel(id);
            } else {
                EVIDENCE.finished.store(true, Ordering::Release);
                willow_sched_wake(id);
            }
            EVIDENCE.foreign_done.store(true, Ordering::Release);
        })))
    } else {
        None
    };
    let publication = (mode < 2).then(|| {
        // SAFETY: The callback uses per-runtime native state and no frame.
        unsafe { willow_sched_spawn(await_foreign_publication, std::ptr::null_mut()) }
    });
    // SAFETY: this fixture callback uses only per-runtime native state and no frame.
    let parent = unsafe { willow_sched_spawn(parent_poll, std::ptr::null_mut()) };
    willow_sched_run_until(parent);
    if let Some(foreign) = foreign {
        foreign.join().expect("foreign notification thread");
    }
    if let Some(publication) = publication {
        willow_sched_run_until(publication);
    }
    assert!(!EVIDENCE.wrong_owner.load(Ordering::Acquire));
    assert_eq!(EVIDENCE.dropped.load(Ordering::Acquire), count);
    if mode == 2 {
        assert_eq!(EVIDENCE.started.load(Ordering::Acquire), 0);
    } else {
        assert!(EVIDENCE.started.load(Ordering::Acquire) >= 1);
    }
    assert_eq!(crate::runtime::current().affinities.required_workers(), 0);
}

#[test]
fn local_executor_non_send_capture_first_poll_foreign_wake_and_drop() {
    exercise(0, 1);
}
#[test]
fn local_executor_foreign_cancel_drops_on_owner() {
    exercise(1, 1);
}
#[test]
fn local_executor_cancel_before_first_poll_drops_on_owner() {
    exercise(2, 1);
}
#[test]
fn local_executor_completed_membership_scales_with_live_children() {
    for count in [1, 8, 64, 256] {
        exercise(3, count);
    }
}

#[test]
fn local_executor_exercise_restores_worker_configuration() {
    let _runtime = crate::runtime::isolated_runtime();
    let previous = runtime_worker_config();
    exercise(3, 1);
    assert_eq!(runtime_worker_config(), previous);
}

#[test]
fn local_executor_all_wake_paths_keep_non_stealable_queue_ownership() {
    let _runtime = crate::runtime::isolated_runtime();
    let _workers = crate::runtime::current().workers.override_for_test(4);
    reset_global_scheduler_for_test();
    for path in 0..5 {
        let id = with_global(|sched| sched.spawn_parked_placeholder());
        let mut lease = global_components().affinities.acquire(0);
        lease.retain_for_local_task();
        global_task_table().with_mut(id, |task| task.worker_affinity = Some(lease));
        match path {
            0 => willow_sched_wake(id),
            1 => willow_sched_cancel(id),
            2 => {
                assert!(wake_channel_owner(id));
            }
            3 => wake_channel_owners(&[id], &mut WakeBatchScratch::default()),
            4 => {
                let deadline = Instant::now();
                global_task_table().with_mut(id, |task| task.wake_deadline = Some(deadline));
                assert_eq!(
                    wake_task_matching_in(
                        global_task_table(),
                        global_run_queues(),
                        id,
                        Some(deadline)
                    ),
                    Some(WakeOutcome::Enqueue)
                );
            }
            _ => unreachable!(),
        }
        for worker in 1..4 {
            assert!(
                global_run_queues().pop_for_worker(worker).is_none(),
                "wake path {path} leaked to thief"
            );
        }
        assert_eq!(global_run_queues().pop_for_worker(0), Some(id));
        with_global(|sched| sched.complete(id));
    }
}
