#![allow(
    clippy::unwrap_used,
    reason = "Platform test helpers intentionally assert fixture state"
)]

//! Deterministic claims on two real OS workers, using the production queue,
//! task-context installation, generated entry ABI and sync safepoint.
use super::*;
use crate::gc::*;

static MODE: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
static ROOTS: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
static DEPTH: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
static FINISHED: crate::runtime::PerRuntime<AtomicBool> =
    crate::runtime::PerRuntime::new(|| AtomicBool::new(false));
static VISITED: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
static COUNTER: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
static ORIGINAL_THREAD: crate::runtime::PerRuntime<Mutex<Option<std::thread::ThreadId>>> =
    crate::runtime::PerRuntime::new(|| Mutex::new(None));

// This fixture models generated frames: no TLS reference, thread-bound native
// borrow or lock guard crosses the safepoint. Each pointer is reloaded from its
// registered slot. Language panic propagates by return, never Rust unwinding.
unsafe extern "C" fn helper(_: *mut c_void) -> i32 {
    COUNTER.store(
        crate::preempt::willow_sync_poll_counter() as usize,
        Ordering::Relaxed,
    );
    fn recurse(depth: usize) {
        let baseline = willow_root_depth();
        let count = ROOTS.load(Ordering::Relaxed);
        let mut roots = vec![std::ptr::null_mut(); count];
        let mut before = Vec::with_capacity(count);
        for (index, slot) in roots.iter_mut().enumerate() {
            // SAFETY: The current mutator owns the runtime TLS block until retirement; this
            // fixture uses its word layout and inline mask.
            *slot = unsafe { willow_gc_alloc_slow(willow_gc_current_tlab(), 21, 0, 8, 0) };
            // SAFETY: The stack root protects a live GC payload with room and alignment for its
            // u64 across migration.
            unsafe { *slot.cast::<u64>() = (depth * 1000 + index) as u64 };
            before.push(*slot as usize);
            // SAFETY: The slot storage stays live and stationary through the matching pop,
            // including during collection.
            unsafe { willow_push_root(slot) };
        }
        if depth != 0 {
            recurse(depth - 1);
        } else {
            *ORIGINAL_THREAD.lock().unwrap() = Some(std::thread::current().id());
            assert_eq!(current_worker(), 1);
            let name = b"migrating_helper";
            // SAFETY: The absent name is accepted and the name is a process-lifetime literal.
            unsafe {
                crate::stack_trace::willow_callstack_push(
                    name.as_ptr(),
                    name.len() as i64,
                    std::ptr::null(),
                    0,
                    1,
                    1,
                )
            };
            // SAFETY: The nonempty diagnostic names are byte literals with process lifetime
            // and the supplied lengths fit those literals.
            unsafe {
                crate::stack_overflow::willow_stack_helper_set(name.as_ptr(), name.len() as i64)
            };
            crate::reference_debug::willow_debug_reference_call_scope_push();
            let label = crate::string::willow_string_from_str("migration-reference");
            // SAFETY: The fixture supplies Willow strings allocated in the isolated heap and
            // kept live through this call.
            unsafe {
                crate::reference_debug::willow_debug_reference_call(
                    label, 1, 1, label, label, label, label, label, label,
                )
            };
            if MODE.load(Ordering::Relaxed) == 1 {
                crate::panic_context::raise_language_message("migration unwind");
            }
            assert_eq!(
                crate::generated_context::published_depth(),
                usize::from(MODE.load(Ordering::Relaxed) == 1)
            );
            let cancelled = crate::preempt::willow_sync_safepoint();
            assert_eq!(
                crate::generated_context::published_depth(),
                usize::from(MODE.load(Ordering::Relaxed) == 1)
            );
            assert_eq!(cancelled, i32::from(MODE.load(Ordering::Relaxed) == 2));
            assert_eq!(current_worker(), 1);
            assert_eq!(
                Some(std::thread::current().id()),
                *ORIGINAL_THREAD.lock().unwrap()
            );
            assert!(crate::stack_trace::current_call_stack_text().contains("migrating_helper"));
            assert_eq!(
                crate::reference_debug::current_reference_call()
                    .unwrap()
                    .callee,
                "migration-reference"
            );
            crate::reference_debug::clear_current_reference_call();
            assert_eq!(
                crate::stack_overflow::replace_task_helper(Some(name)),
                Some(&name[..])
            );
            assert_eq!(
                crate::panic_context::willow_panic_depth(),
                i32::from(MODE.load(Ordering::Relaxed) == 1)
            );
            crate::stack_trace::willow_callstack_pop();
            // Allocation after resumption must acquire the current TLAB.
            // SAFETY: The current mutator owns the runtime TLS block until retirement; this
            // fixture uses its word layout and inline mask.
            let fresh = unsafe { willow_gc_alloc_slow(willow_gc_current_tlab(), 21, 0, 8, 0) };
            // SAFETY: The stack root protects a live GC payload with room and alignment for its
            // u64 across migration.
            unsafe { *fresh.cast::<u64>() = 123 };
            // SAFETY: The stack root protects a live GC payload with room and alignment for its
            // u64 across migration.
            assert_eq!(unsafe { *fresh.cast::<u64>() }, 123);
        }
        for (index, slot) in roots.iter().enumerate() {
            assert_ne!(
                *slot as usize, before[index],
                "collector must rewrite the root"
            );
            assert_eq!(
                // SAFETY: The stack root protects a live GC payload with room and alignment for
                // its u64 across migration.
                unsafe { *slot.cast::<u64>() },
                (depth * 1000 + index) as u64
            );
            VISITED.fetch_add(1, Ordering::Relaxed);
        }
        // The saved depth belongs to the task, not either worker's prefix.
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(willow_root_depth() - baseline) };
        assert_eq!(willow_root_depth(), baseline);
    }
    assert_eq!(willow_root_depth(), 0);
    recurse(DEPTH.load(Ordering::Relaxed));
    assert_eq!(willow_root_depth(), 0);
    FINISHED.store(true, Ordering::Relaxed);
    if MODE.load(Ordering::Relaxed) == 1 {
        RUNTIME_POLL_PANICKED
    } else {
        RUNTIME_POLL_READY
    }
}

unsafe extern "C" fn poll(_: *mut c_void) -> i32 {
    // SAFETY: The supplied callback matches this frame layout; the frame storage remains live
    // across scheduling and callback execution.
    let result = unsafe { willow_task_stack_enter(helper, std::ptr::null_mut()) };
    willow_task_stack_leave();
    result
}

unsafe extern "C" fn cached_helper(_: *mut c_void) -> i32 {
    assert_eq!(current_worker(), 1);
    assert_eq!(willow_root_depth(), 0);
    assert!(crate::reference_debug::current_reference_call().is_none());
    assert_eq!(
        crate::preempt::willow_sync_poll_counter() as usize,
        COUNTER.load(Ordering::Relaxed)
    );
    RUNTIME_POLL_READY
}

unsafe extern "C" fn cached_poll(_: *mut c_void) -> i32 {
    // SAFETY: The supplied callback matches this frame layout; the frame storage remains live
    // across scheduling and callback execution.
    let result = unsafe { willow_task_stack_enter(cached_helper, std::ptr::null_mut()) };
    willow_task_stack_leave();
    result
}

fn run_claim(id: u64, worker: usize, prefix: usize, terminal: bool) {
    {
        CURRENT_WORKER.with(|slot| slot.set(worker));
        let _registration = MutatorRegistration::new();
        let mut outer = vec![std::ptr::null_mut(); prefix];
        for slot in &mut outer {
            // SAFETY: The slot storage stays live and stationary through the matching pop,
            // including during collection.
            unsafe { willow_push_root(slot) };
        }
        let (claimed, work) =
            claim_global_ready_for_worker(worker, None).expect("owner must claim its pinned stack");
        assert_eq!(claimed, id);
        assert!(work.direct_poll);
        let (poll, frame, flag) = work.poll.unwrap();
        // SAFETY: The fixture keeps the flag at its registered address throughout this
        // quantum and unbinds it before release.
        unsafe {
            crate::preempt::begin_quantum(
                crate::preempt::PreemptConfig::from_env_values(Some("1"), Some("100000")),
                flag,
            )
        };
        // SAFETY: The claimed task retains its frame and pairs it with the installed callback for
        // this execution.
        let result = unsafe { poll(frame) };
        crate::preempt::willow_preempt_end();
        assert_eq!(gc_thread_root_depth(), prefix);
        assert_eq!(willow_root_depth(), prefix as i32);
        assert!(!crate::stack_trace::current_call_stack_text().contains("migrating_helper"));
        if terminal {
            assert!(FINISHED.load(Ordering::Relaxed));
            match MODE.load(Ordering::Relaxed) {
                1 => {
                    assert_eq!(result, RUNTIME_POLL_PANICKED);
                    crate::panic_context::willow_panic_enter_defer();
                    let info = crate::panic_context::willow_panic_recover();
                    assert!(!info.is_null());
                    crate::panic_context::willow_panic_release_recovered(info);
                    crate::panic_context::willow_panic_leave_defer();
                    with_global(|sched| sched.finalize_panicked(id));
                }
                2 => {
                    assert_eq!(result, RUNTIME_POLL_PREEMPTED);
                    with_global(|sched| sched.finalize_cancelled(id));
                }
                _ => {
                    assert_eq!(result, RUNTIME_POLL_READY);
                    with_global(|sched| sched.complete(id));
                }
            }
        } else {
            assert_eq!(result, RUNTIME_POLL_PREEMPTED);
            assert!(!FINISHED.load(Ordering::Relaxed));
            finish_global_poll_boundary(id, GlobalPollBoundary::Preempted);
        }
        set_current_task(None);
        if terminal {
            // Reuse the coroutine on its owning worker after completion.
            // SAFETY: The callback accepts a null frame and uses no frame storage.
            let next =
                (unsafe { willow_sched_spawn_cooperative(cached_poll, std::ptr::null_mut()) })
                    as u64;
            let (claimed, work) = claim_global_ready_for_worker(worker, None).unwrap();
            assert_eq!(claimed, next);
            let (poll, frame, flag) = work.poll.unwrap();
            // SAFETY: The fixture keeps the flag at its registered address throughout this
            // quantum and unbinds it before release.
            unsafe {
                crate::preempt::begin_quantum(
                    crate::preempt::PreemptConfig::from_env_values(Some("1"), Some("100000")),
                    flag,
                )
            };
            // SAFETY: The claimed task retains its frame and pairs it with the installed callback
            // for this execution.
            assert_eq!(unsafe { poll(frame) }, RUNTIME_POLL_READY);
            crate::preempt::willow_preempt_end();
            with_global(|sched| sched.complete(next));
            set_current_task(None);
            assert_eq!(gc_thread_root_depth(), prefix);
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(prefix as i32) };
        assert_eq!(willow_root_depth(), 0);
    }
}

#[test]
fn generated_stack_preserves_affinity_roots_and_context_after_moving_collection() {
    let _guard = isolated_runtime();
    for mode in 0..3 {
        for count in [0, 1, 8, 64] {
            for depth in [0, 7] {
                std::thread::spawn(crate::runtime::serving(move || {
                    reset_global_scheduler_for_test();
                    replace_global_scheduler_for_test(3);
                    MODE.store(mode, Ordering::Relaxed);
                    ROOTS.store(count, Ordering::Relaxed);
                    DEPTH.store(depth, Ordering::Relaxed);
                    FINISHED.store(false, Ordering::Relaxed);
                    VISITED.store(0, Ordering::Relaxed);
                    let baseline = runtime_root_count();
                    let parked = parked_root_counts_for_test();
                    // SAFETY: The callback accepts a null frame and uses no frame storage.
                    let id = (unsafe { willow_sched_spawn_cooperative(poll, std::ptr::null_mut()) })
                        as u64;
                    run_claim(id, 1, 1, false);
                    // A stack parked without roots publishes no entry.
                    let slots = count * (depth + 1);
                    assert_eq!(
                        parked_root_counts_for_test(),
                        (parked.0 + usize::from(slots > 0), parked.1 + slots)
                    );
                    minor_collect_internal();
                    if mode == 2 {
                        willow_sched_cancel(id);
                    }
                    std::thread::spawn(crate::runtime::serving(|| {
                        CURRENT_WORKER.with(|slot| slot.set(2));
                        assert!(claim_global_ready_for_worker(2, None).is_none());
                    }))
                    .join()
                    .unwrap();
                    run_claim(id, 1, 5, true);
                    assert_eq!(VISITED.load(Ordering::Relaxed), count * (depth + 1));
                    assert_eq!(parked_root_counts_for_test(), parked);
                    assert_eq!(runtime_root_count(), baseline);
                    assert_eq!(crate::native_stack::required_workers(), 0);
                    println!(
                        "mode={mode} depth={depth} roots_per_frame={count} rewritten_slots={}",
                        VISITED.load(Ordering::Relaxed)
                    );
                }))
                .join()
                .unwrap();
            }
        }
    }
    reset_global_scheduler_for_test();
}
