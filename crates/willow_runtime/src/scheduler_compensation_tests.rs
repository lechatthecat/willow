use super::*;
use std::sync::{Condvar, mpsc};

struct Fixture {
    entered: mpsc::Sender<(usize, bool)>,
    release: (Mutex<bool>, Condvar),
    progressed: mpsc::Sender<()>,
    collect_inside: bool,
    sync_call: bool,
}
static FIXTURE: crate::runtime::PerRuntime<Mutex<Option<Arc<Fixture>>>> =
    crate::runtime::PerRuntime::new(|| Mutex::new(None));

unsafe extern "C" fn blocked(_frame: *mut c_void) -> i32 {
    let fixture = FIXTURE.lock().unwrap().as_ref().unwrap().clone();
    let thread = std::thread::current().id();
    let worker = current_worker();
    let compensated =
        CURRENT_RUN_STATE.with(|state| state.borrow().as_ref().unwrap().slots.is_some());
    let wait = || {
        fixture.entered.send((worker, compensated)).unwrap();
        let (lock, cv) = &fixture.release;
        let guard = lock.lock().unwrap();
        drop(cv.wait_while(guard, |released| !*released).unwrap());
        if fixture.collect_inside {
            crate::gc::willow_gc_collect();
        }
    };
    if fixture.sync_call {
        // SAFETY: the closure touches native synchronization only in this mode.
        unsafe { crate::gc::run_blocking(wait) };
    } else {
        let region = crate::rust_bridge_abi::willow_rust_bridge_region_enter();
        wait();
        crate::rust_bridge_abi::willow_rust_bridge_region_exit(region);
    }
    assert_eq!(std::thread::current().id(), thread);
    assert_eq!(current_worker(), worker);
    RUNTIME_POLL_READY
}
unsafe extern "C" fn progress(_frame: *mut c_void) -> i32 {
    FIXTURE
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .progressed
        .send(())
        .unwrap();
    RUNTIME_POLL_READY
}

#[test]
fn all_workers_blocked_and_recursive_compensation_still_run_another_task() {
    let _runtime = crate::gc::isolated_runtime();
    let _watchdog = crate::test_sync::Watchdog::new("blocking compensation");
    for (workers, blockers, sync_call) in [
        (1, 1, false),
        (2, 2, false),
        (8, 8, false),
        (1, 4, false),
        (2, 8, false),
        (1, 1, true),
        (2, 8, true),
    ] {
        reset_global_scheduler_for_test();
        let (entered, entries) = mpsc::channel();
        let (progressed, progress_rx) = mpsc::channel();
        let fixture = Arc::new(Fixture {
            entered,
            release: (Mutex::new(false), Condvar::new()),
            progressed,
            collect_inside: false,
            sync_call,
        });
        *FIXTURE.lock().unwrap() = Some(fixture.clone());
        for _ in 0..blockers {
            // SAFETY: the callback uses no frame memory.
            unsafe { willow_sched_spawn_cooperative(blocked, std::ptr::null_mut()) };
        }
        let owner = crate::runtime::current();
        let driver = std::thread::spawn(crate::runtime::serving(move || {
            sched_run_parallel_in(owner, None, workers, None)
        }));
        for _ in 0..blockers {
            entries.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        // SAFETY: the callback uses no frame memory.
        unsafe { willow_sched_spawn_cooperative(progress, std::ptr::null_mut()) };
        // This signal MUST precede releasing any blocker; timeout is a hang guard.
        let progressed = progress_rx.recv_timeout(Duration::from_secs(10));
        *fixture.release.0.lock().unwrap() = true;
        fixture.release.1.notify_all();
        progressed.unwrap();
        assert_eq!(driver.join().unwrap(), blockers as i64 + 1);
        assert_eq!(global_run_queues().len(), 0);
        *FIXTURE.lock().unwrap() = None;
    }
}

#[test]
fn mid_drive_worker_can_steal_every_existing_local_queue() {
    let _runtime = crate::gc::isolated_runtime();
    for workers in [1, 2, 8, 64] {
        for victim in 0..workers {
            let queues = RunQueues::new(workers);
            queues.push_local(victim, 123);
            queues.with_owner(workers, || {
                assert_eq!(queues.pop_for_worker(workers), Some(123))
            });
            assert_eq!(queues.len(), 0);
        }
    }
}

#[test]
fn completion_keeps_dynamic_join_members_until_their_finish() {
    let _runtime = crate::gc::isolated_runtime();
    for count in [1, 8, 64, 1024] {
        let completion = ParallelCompletion::new(1); // driver membership
        for _ in 0..count {
            completion.add();
        }
        for _ in 0..count {
            completion.finish();
        }
        assert_eq!(completion.remaining.load(Ordering::Acquire), 1);
        completion.add();
        completion.finish();
        completion.finish();
        assert_eq!(completion.remaining.load(Ordering::Acquire), 0);
    }
}

unsafe extern "C" fn collect_progress(_frame: *mut c_void) -> i32 {
    crate::gc::willow_gc_collect();
    // SAFETY: progress accepts the same null frame.
    unsafe { progress(std::ptr::null_mut()) }
}

unsafe extern "C" fn rooted_blocked(_frame: *mut c_void) -> i32 {
    // SAFETY: one scalar word, registered below until after the blocking region.
    let mut root = unsafe { crate::gc::willow_alloc_object(0, 8) };
    // SAFETY: the allocated word is aligned and the root slot stays stationary.
    unsafe {
        root.cast::<u64>().write(98765);
        crate::gc::willow_push_root(&raw mut root);
    }
    // SAFETY: blocked uses no frame storage.
    unsafe { blocked(std::ptr::null_mut()) };
    // SAFETY: the registered root remained live across every collection.
    unsafe {
        assert_eq!(root.cast::<u64>().read(), 98765);
        crate::gc::willow_pop_roots(1);
    }
    RUNTIME_POLL_READY
}

#[test]
fn compensation_registers_gc_mutators_and_retains_blocked_roots() {
    let _runtime = crate::gc::isolated_runtime();
    let _watchdog = crate::test_sync::Watchdog::new("compensation GC roots");
    reset_global_scheduler_for_test();
    let (entered, entries) = mpsc::channel();
    let (progressed, progress_rx) = mpsc::channel();
    let fixture = Arc::new(Fixture {
        entered,
        release: (Mutex::new(false), Condvar::new()),
        progressed,
        collect_inside: true,
        sync_call: false,
    });
    *FIXTURE.lock().unwrap() = Some(fixture.clone());
    // SAFETY: both callbacks use no frame storage.
    unsafe { willow_sched_spawn(rooted_blocked, std::ptr::null_mut()) };
    let owner = crate::runtime::current();
    let driver = std::thread::spawn(crate::runtime::serving(move || {
        sched_run_parallel_in(owner, None, 1, None)
    }));
    entries.recv_timeout(Duration::from_secs(10)).unwrap();
    for _ in 0..8 {
        // SAFETY: the callback uses no frame storage.
        unsafe { willow_sched_spawn_cooperative(collect_progress, std::ptr::null_mut()) };
        progress_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    *fixture.release.0.lock().unwrap() = true;
    fixture.release.1.notify_all();
    assert_eq!(driver.join().unwrap(), 9);
    *FIXTURE.lock().unwrap() = None;
}

#[test]
fn static_mut_drive_disables_compensation_even_after_pool_growth() {
    let _runtime = crate::gc::isolated_runtime();
    let _watchdog = crate::test_sync::Watchdog::new("single mutator compensation exclusion");
    reset_global_scheduler_for_test();
    let owner = crate::runtime::current();
    // Grow the persistent pool before enabling static storage.
    assert_eq!(sched_run_parallel_in(owner, None, 8, None), 0);
    owner.single_worker_statics.store(true, Ordering::Release);
    let (entered, entries) = mpsc::channel();
    let (progressed, progress_rx) = mpsc::channel();
    let fixture = Arc::new(Fixture {
        entered,
        release: (Mutex::new(false), Condvar::new()),
        progressed,
        collect_inside: false,
        sync_call: false,
    });
    *FIXTURE.lock().unwrap() = Some(fixture.clone());
    // SAFETY: the callback uses no frame storage; only the entry task is spawned.
    unsafe { willow_sched_spawn_cooperative(blocked, std::ptr::null_mut()) };
    let driver = std::thread::spawn(crate::runtime::serving(move || {
        sched_run_parallel_in(owner, None, 8, None)
    }));
    let (worker, compensated) = entries.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(worker, 0);
    assert!(!compensated);
    assert!(progress_rx.try_recv().is_err());
    *fixture.release.0.lock().unwrap() = true;
    fixture.release.1.notify_all();
    assert_eq!(driver.join().unwrap(), 1);
    owner.single_worker_statics.store(false, Ordering::Release);
    *FIXTURE.lock().unwrap() = None;
}

#[test]
fn mid_drive_affinity_inboxes_cannot_be_stolen_and_survive_maintenance() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(1);
    for workers in [1, 8, 64] {
        for worker in 1..=workers {
            queues.push_pinned(worker, worker as u64);
        }
        assert_eq!(queues.len(), workers);
        assert_eq!(queues.pop_for_worker(0), None);
        for worker in (1..=workers).rev() {
            assert!(queues.contains(worker as u64));
            assert_eq!(queues.pop_for_worker(worker), Some(worker as u64));
        }
        assert_eq!(queues.len(), 0);
    }
    queues.push_pinned(10000, 77);
    assert!(queues.remove(77));
    queues.push_pinned(10000, 78);
    queues.clear();
    assert_eq!(queues.len(), 0);
}

#[test]
fn mid_drive_pinned_and_shared_work_each_receive_bounded_turns() {
    let _runtime = crate::gc::isolated_runtime();
    let queues = RunQueues::new(1);
    for _ in 0..128 {
        queues.push_pinned(1, 10);
        queues.push_global(20);
        let first = queues.pop_for_worker(1).unwrap();
        // Refill the lane selected first; it must not starve the other lane.
        if first == 10 {
            queues.push_pinned(1, 10);
        } else {
            queues.push_global(20);
        }
        let second = queues.pop_for_worker(1).unwrap();
        assert_ne!(first, second);
        queues.clear();
    }
}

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
mod native_continuation {
    use super::*;

    unsafe extern "C" fn suspend_compensator(_: *mut c_void) -> i32 {
        let thread = std::thread::current().id();
        let worker = current_worker();
        assert!(worker >= 1);
        CURRENT_RUN_STATE.with(|state| {
            state
                .borrow()
                .as_ref()
                .unwrap()
                .stop
                .store(true, Ordering::Release)
        });
        let fixture = FIXTURE.lock().unwrap().as_ref().unwrap().clone();
        *fixture.release.0.lock().unwrap() = true;
        fixture.release.1.notify_all();
        assert!(crate::native_stack::suspend());
        assert_eq!(std::thread::current().id(), thread);
        assert_eq!(current_worker(), worker);
        fixture.progressed.send(()).unwrap();
        RUNTIME_POLL_READY
    }

    #[test]
    fn compensator_native_stack_resumes_on_same_thread_in_a_later_drive() {
        let _runtime = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("compensator native continuation");
        reset_global_scheduler_for_test();
        replace_global_scheduler_for_test(1);
        let (entered, entries) = mpsc::channel();
        let (progressed, progress_rx) = mpsc::channel();
        let fixture = Arc::new(Fixture {
            entered,
            release: (Mutex::new(false), Condvar::new()),
            progressed,
            collect_inside: false,
            sync_call: false,
        });
        *FIXTURE.lock().unwrap() = Some(fixture);
        // SAFETY: the callback uses no frame storage.
        unsafe { willow_sched_spawn_cooperative(blocked, std::ptr::null_mut()) };
        let owner = crate::runtime::current();
        let driver = std::thread::spawn(crate::runtime::serving(move || {
            sched_run_parallel_in(owner, None, 1, None)
        }));
        entries.recv_timeout(Duration::from_secs(10)).unwrap();
        // SAFETY: the callback uses no frame storage and suspends only its own stack.
        unsafe { willow_sched_spawn(suspend_compensator, std::ptr::null_mut()) };
        assert_eq!(driver.join().unwrap(), 1);
        assert!(owner.affinities.required_workers() >= 2);
        assert_eq!(sched_run_parallel_in(owner, None, 1, None), 1);
        progress_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(owner.affinities.required_workers(), 0);
        assert_eq!(global_run_queues().len(), 0);
        *FIXTURE.lock().unwrap() = None;
    }
}
