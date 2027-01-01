use super::*;
use crate::diagnostic_settings::StressKind;

#[test]
fn empty_root_arena_first_snapshot_is_allocation_free() {
    use crate::scheduler::scaling_measurements::counting_allocator as counter;

    let arena = GcRootArena::default();
    // Move the initialized arena to a collector thread before its first
    // snapshot; do not warm up the snapshot path inside the measurement.
    std::thread::spawn(crate::runtime::serving(move || {
        let mut children = Vec::new();
        let allocations = counter::thread_allocations();
        let progress = arena.snapshot_slice(0, 512, usize::MAX, &mut children);
        let allocated = counter::thread_allocations() - allocations;
        assert_eq!(progress, Some((0, 0)));
        assert!(children.is_empty());
        assert_eq!(allocated, 0);
    }))
    .join()
    .unwrap();
}

// stress-mode checks sit on the allocation slow path, so
// they must not read the environment (a Windows `getenv` allocates) per
// call. The environment is parsed once; tests switch modes through the
// override without touching the process environment.
#[test]
fn gc_stress_mode_checks_are_allocation_free_after_first_use() {
    use crate::scheduler::scaling_measurements::counting_allocator as counter;
    let _guard = isolated_runtime();
    set_gc_stress_for_test(None);
    let _ = gc_stress_enabled(StressKind::Alloc);
    let allocations = counter::thread_allocations();
    let bytes = counter::thread_bytes();
    for kind in [
        StressKind::Alloc,
        StressKind::Minor,
        StressKind::Await,
        StressKind::Scheduler,
    ] {
        for _ in 0..1_000 {
            std::hint::black_box(gc_stress_enabled(kind));
        }
    }
    assert_eq!(
        (
            counter::thread_allocations() - allocations,
            counter::thread_bytes() - bytes
        ),
        (0, 0)
    );
}

#[test]
fn gc_stress_modes_parse_lists_and_override_replaces_the_environment() {
    let _guard = isolated_runtime();
    assert_eq!(parse_gc_stress_modes(""), StressModes::default());
    assert_eq!(
        parse_gc_stress_modes(" alloc , minor,,await"),
        parse_gc_stress_modes("alloc,minor,await")
    );
    set_gc_stress_for_test(Some("minor, scheduler"));
    assert!(gc_stress_enabled(StressKind::Minor));
    assert!(gc_stress_enabled(StressKind::Scheduler));
    assert!(!gc_stress_enabled(StressKind::Alloc));
    assert!(!gc_stress_enabled(StressKind::Await));
    set_gc_stress_for_test(Some("all"));
    assert!(
        [
            StressKind::Alloc,
            StressKind::Minor,
            StressKind::Await,
            StressKind::Scheduler
        ]
        .into_iter()
        .all(gc_stress_enabled)
    );
    set_gc_stress_for_test(Some(""));
    assert!(!gc_stress_enabled(StressKind::Alloc));
    set_gc_stress_for_test(None);
    let from_environment = std::env::var("WILLOW_GC_STRESS")
        .map(|value| parse_gc_stress_modes(&value))
        .unwrap_or_default();
    assert_eq!(
        gc_stress_enabled(StressKind::Alloc),
        from_environment.enabled(StressKind::Alloc)
    );
}

#[test]
fn gc_stress_scoped_overrides_restore_membership_after_unwind() {
    let _guard = isolated_runtime();
    set_gc_stress_for_test(Some("scheduler,unknown,scheduler"));
    let result = std::panic::catch_unwind(|| {
        let _all = GcStressTestScope::with_modes("all");
        assert!(gc_stress_enabled(StressKind::Alloc));
        {
            let _normal = GcStressTestScope::normal();
            assert!(!gc_stress_enabled(StressKind::Scheduler));
            assert!(!gc_stress_enabled(StressKind::Alloc));
        }
        assert!(gc_stress_enabled(StressKind::Alloc));
        panic!("exercise override restoration");
    });
    assert!(result.is_err());
    assert!(gc_stress_enabled(StressKind::Scheduler));
    assert!(!gc_stress_enabled(StressKind::Alloc));
    set_gc_stress_for_test(None);
}

#[test]
fn runtime_state_starts_owned_and_empty() {
    let runtime = GcRuntime::default();
    let heap = runtime.heap.lock().unwrap();
    assert!(heap.old_regions.is_empty());
    assert_eq!(heap.allocated_bytes, 0);
    assert_eq!(runtime.runtime_roots.len(), 0);
    assert!(runtime.trace_registry.lock().unwrap().is_empty());
    assert!(runtime.drop_registry.lock().unwrap().is_empty());
}

#[test]
fn legacy_root_owner_released_after_late_registration() {
    let _guard = isolated_runtime();
    for count in [1, 16, 256] {
        reset_gc();
        let before = willow_gc_skipped_collections();
        std::thread::spawn(crate::runtime::serving(move || {
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            let mut slot = unsafe { willow_alloc_object(2, 32) };
            for _ in 0..count {
                // SAFETY: The initialized slot stays at this address until its registration
                // is popped; collection may rewrite it there.
                unsafe { willow_push_root(&raw mut slot) };
            }
            willow_gc_register_mutator();
            for _ in 0..count {
                // SAFETY: The removed shadow-stack entries belong to this operation and their
                // slot storage is still live.
                unsafe { willow_pop_root() };
            }
            willow_gc_unregister_mutator();
        }))
        .join()
        .unwrap();
        // The owner has exited; collection runs on a different thread.
        willow_gc_collect();
        assert_eq!(willow_gc_skipped_collections(), before, "roots={count}");
        assert_eq!(willow_gc_allocated_bytes(), 0, "roots={count}");
    }
    reset_gc();
}

#[test]
fn legacy_root_owner_retained_after_nonempty_unregister() {
    let _guard = isolated_runtime();
    reset_gc();
    let before = willow_gc_skipped_collections();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let owner = std::thread::spawn(crate::runtime::serving(move || {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let mut slot = unsafe { willow_alloc_object(2, 32) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut slot) };
        willow_gc_register_mutator();
        willow_gc_unregister_mutator();
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_root() };
    }));
    ready_rx.recv().unwrap();
    willow_gc_collect();
    crate::gc::minor_collect_internal();
    let skipped = willow_gc_skipped_collections();
    let retained = willow_gc_allocated_bytes();
    release_tx.send(()).unwrap();
    owner.join().unwrap();
    assert_eq!(skipped - before, 2);
    assert_eq!(retained, obj_size(32));
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[test]
fn gc_counts_collections_skipped_for_foreign_root_owner() {
    let _guard = isolated_runtime();
    reset_gc();
    let before = willow_gc_skipped_collections();
    // This thread claims root-stack ownership by pushing a root.
    let mut slot: *mut u8 = std::ptr::null_mut();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // A foreign thread cannot scan our root stack, so its collection must be
    // skipped — and counted.
    std::thread::spawn(crate::runtime::serving(|| willow_gc_collect()))
        .join()
        .unwrap();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    let after = willow_gc_skipped_collections();
    assert!(
        after > before,
        "a foreign-owner collection should be counted as skipped (before={before}, after={after})"
    );
}

// ── Multi-mutator coordination + STW ───────────────────

#[test]
fn coord_register_makes_multi_mutator_active_from_other_thread() {
    let _guard = isolated_runtime();
    reset_gc();
    assert!(!multi_mutator_active(), "no mutators registered yet");
    // A second registered thread makes this thread see a foreign mutator.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(crate::runtime::serving(move || {
        willow_gc_register_mutator();
        ready_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        willow_gc_unregister_mutator();
    }));
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    let saw = multi_mutator_active();
    release_tx.send(()).unwrap();
    handle.join().unwrap();
    assert!(
        saw,
        "a registered worker thread should be a foreign mutator"
    );
    assert!(!multi_mutator_active(), "unregister clears it");
}

#[test]
fn coord_safepoint_is_noop_when_no_stop_requested() {
    let _guard = isolated_runtime();
    reset_gc();
    // No collection in progress: a safepoint poll must return immediately.
    willow_gc_safepoint();
    willow_gc_register_mutator();
    willow_gc_safepoint();
    willow_gc_unregister_mutator();
}

#[test]
fn published_root_slots_are_writable_and_preserve_nulls() {
    use std::sync::{Arc, atomic::AtomicBool};
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let mut replacement = unsafe { willow_alloc_object(0, 8) };
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut replacement) };
    let replacement_address = replacement as usize;
    let ready = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let worker_ready = ready.clone();
    let worker_done = done.clone();
    let worker = std::thread::spawn(crate::runtime::serving(move || {
        let mutator = crate::gc::MutatorRegistration::new();
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let mut first = unsafe { willow_alloc_object(0, 8) };
        let mut alias = first;
        let mut empty = std::ptr::null_mut();
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe {
            willow_push_root(&raw mut first);
            willow_push_root(&raw mut alias);
            willow_push_root(&raw mut empty);
        }
        worker_ready.store(true, Ordering::Release);
        while !worker_done.load(Ordering::Acquire) {
            willow_gc_safepoint();
            std::thread::yield_now();
        }
        assert_eq!(first as usize, replacement_address);
        assert_eq!(alias, first);
        assert!(empty.is_null());
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(3) };
        drop(mutator);
    }));
    while !ready.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    with_stw(crate::gc_telemetry::stops::StopReason::Minor, |coord, _| {
        let slots = all_registered_stack_root_slots(coord);
        assert_eq!(slots.len(), 3);
        let mut rewritten = 0;
        for slot in slots {
            // SAFETY: the coordinator keeps all owning stacks parked.
            unsafe {
                if !(*slot).is_null() && *slot != replacement {
                    *slot = replacement;
                    rewritten += 1;
                }
            }
        }
        assert_eq!(rewritten, 2);
        assert_eq!(all_registered_stack_roots(coord), vec![replacement; 3]);
        done.store(true, Ordering::Release);
    });
    worker.join().unwrap();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
    willow_gc_unregister_mutator();
}

#[test]
fn published_root_slot_count_is_linear_in_registered_slots() {
    let _guard = isolated_runtime();
    reset_gc();
    for count in [1, 16, 256, 4096] {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let mut slots = vec![unsafe { willow_alloc_object(0, 8) }; count];
        for slot in &mut slots {
            // SAFETY: The slot storage stays live and stationary through the matching pop,
            // including during collection.
            unsafe { willow_push_root(slot) };
        }
        with_stw(crate::gc_telemetry::stops::StopReason::Minor, |coord, _| {
            let published = all_registered_stack_root_slots(coord);
            assert_eq!(published.len(), count);
            assert!(
                published
                    .into_iter()
                    .zip(&mut slots)
                    .all(|(published, slot)| { std::ptr::eq(published, slot) })
            );
        });
        slots.fill(std::ptr::null_mut());
        with_stw(crate::gc_telemetry::stops::StopReason::Minor, |coord, _| {
            assert!(all_registered_stack_root_slots(coord).is_empty());
        });
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(count as i32) };
        println!("registered slots={count} published slots={count}");
    }
}

#[test]
fn multi_mutator_stw_keeps_other_thread_roots_alive_through_generated_gate() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator(); // main is a mutator too

    // Main holds root A.
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let a = unsafe { willow_alloc_object(0, 8) };
    let mut a_slot = a;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut a_slot) };

    let ready = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (r2, d2) = (ready.clone(), done.clone());
    let worker = std::thread::spawn(crate::runtime::serving(move || {
        let mutator = crate::gc::MutatorRegistration::new();
        // Worker holds root B and keeps polling safepoints (so it parks
        // during the collector's stop-the-world).
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let b = unsafe { willow_alloc_object(0, 8) };
        let mut b_slot = b;
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut b_slot) };
        assert!(crate::preempt::willow_sync_poll_counter().is_null());
        // SAFETY: The installed generated context is owned by this active mutator.
        unsafe { &*crate::generated_context::active() }.refresh();
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert!(counter.is_null());
        assert_eq!(stop, willow_gc_stop_flag());
        r2.store(true, Ordering::SeqCst);
        while !d2.load(Ordering::SeqCst) {
            // Model generated non-task code: cache the address, but reload
            // the atomic gate so a later collector can stop this worker.
            // SAFETY: the accessor returns this process-lifetime AtomicBool.
            if unsafe { &*stop.cast::<AtomicBool>() }.load(Ordering::Acquire) {
                crate::preempt::willow_sync_safepoint();
            }
            std::thread::yield_now();
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_root() };
        drop(mutator);
    }));

    crate::test_sync::until("mutator registration reached", || {
        ready.load(Ordering::SeqCst)
    });

    let before = willow_gc_allocated_bytes();
    // Stop-the-world collection: scans main's A AND the worker's published B.
    willow_gc_collect();
    let after = willow_gc_allocated_bytes();
    assert_eq!(
        after, before,
        "STW collection must keep both mutators' rooted objects alive"
    );

    done.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_unregister_mutator();
}

#[test]
fn multi_mutator_concurrent_collection_does_not_deadlock() {
    let _guard = isolated_runtime();
    reset_gc();
    // Two registered mutators each allocate garbage and trigger collections
    // concurrently. The collector-election (try_lock + safepoint) must keep
    // this deadlock-free: when one thread is collecting, the other parks at a
    // safepoint instead of blocking on the collect lock.
    let handles: Vec<_> = (0..2)
        .map(|_| {
            std::thread::spawn(crate::runtime::serving(|| {
                let mutator = crate::gc::MutatorRegistration::new();
                for _ in 0..30 {
                    // SAFETY: The requested layout describes the initialized words of this
                    // object and its type’s tracing or finalization contract.
                    let _garbage = unsafe { willow_alloc_object(0, 8) }; // unrooted
                    willow_gc_safepoint();
                    willow_gc_collect();
                }
                drop(mutator);
            }))
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    // With no live roots, a final collection reclaims everything.
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "concurrent collection should reclaim all garbage without deadlock"
    );
}

#[test]
fn multi_mutator_stw_frees_unrooted_object() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator();

    let ready = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (r2, d2) = (ready.clone(), done.clone());
    let worker = std::thread::spawn(crate::runtime::serving(move || {
        let mutator = crate::gc::MutatorRegistration::new();
        // Worker registers but holds NO root; it just parks at safepoints.
        r2.store(true, Ordering::SeqCst);
        while !d2.load(Ordering::SeqCst) {
            willow_gc_safepoint();
            std::thread::yield_now();
        }
        drop(mutator);
    }));
    crate::test_sync::until("mutator registration reached", || {
        ready.load(Ordering::SeqCst)
    });
    // An unrooted object must be collected even under multi-mutator STW.
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _garbage = unsafe { willow_alloc_object(0, 8) };
    assert!(willow_gc_allocated_bytes() > 0);
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "unrooted object must be freed by the STW collection"
    );

    done.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    willow_gc_unregister_mutator();
}

// ── A registration that races a collection ────────────────
//
// The collector used to ask `multi_mutator_active()` and, when it was the
// only registered mutator, scan just its own root stack and sweep without
// stopping the world. That question is a snapshot: a thread registering
// right after it runs unseen for the rest of the cycle, so the sweep frees
// the objects it has just allocated and rooted. The program keeps running
// on the dangling pointers until a later cycle traces one and aborts, or
// the reused memory produces a wrong answer.

/// Root the cells before allocating so each earlier object survives the next allocation.
fn root_stamped_objects(slots: &[std::cell::Cell<*mut u8>], sentinel: i64) -> impl Drop + '_ {
    // SAFETY: The cells start null and receive only the fresh managed objects below.
    // The guard borrows their storage and the caller drops it before unregistering.
    let guard = unsafe { crate::string::SlotRoots::push(slots) };
    for (index, slot) in slots.iter().enumerate() {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let object = unsafe { willow_alloc_object(0, 8) };
        slot.set(object);
        // SAFETY: The fresh allocation provides one aligned payload word.
        unsafe { *object.cast::<i64>() = sentinel + index as i64 };
    }
    guard
}

/// Every slot still names a live object holding its sentinel.
fn assert_stamped_objects_live(slots: &[std::cell::Cell<*mut u8>], sentinel: i64, context: &str) {
    for (index, cell) in slots.iter().enumerate() {
        let slot = cell.get();
        #[cfg(debug_assertions)]
        if let Err(message) = validate_payload_pointer(slot, "test") {
            panic!("{context}: rooted object {index} was collected: {message}");
        }
        // SAFETY: the object above is rooted, so it is still live.
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        let stamp = unsafe { *(slot.cast::<i64>()) };
        assert_eq!(
            stamp,
            sentinel + index as i64,
            "{context}: rooted object {index} lost its payload"
        );
    }
}

/// A worker that registers, roots objects, verifies them across another
/// thread's collections, and leaves. Returns once it has done `rounds`.
fn racing_root_worker(rounds: usize, sentinel: i64, minor: bool) {
    const PER_ROUND: usize = 4;
    for round in 0..rounds {
        willow_gc_register_mutator();
        let slots = [const { std::cell::Cell::new(std::ptr::null_mut()) }; PER_ROUND];
        let guard = root_stamped_objects(&slots, sentinel);
        // Give the collector a window in which this thread is registered
        // and holding roots it must scan.
        for _ in 0..4 {
            willow_gc_safepoint();
            std::thread::yield_now();
        }
        if minor {
            crate::gc::minor_collect_internal();
        }
        assert_stamped_objects_live(&slots, sentinel, &format!("round {round}"));
        drop(guard);
        willow_gc_unregister_mutator();
    }
}

/// Hammer collections on one thread while `workers` threads register,
/// allocate rooted objects and unregister underneath it.
fn run_registration_race(workers: usize, rounds: usize, minor: bool) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = Arc::new(AtomicBool::new(false));
    let collector_stop = stop.clone();
    let collector = std::thread::spawn(crate::runtime::serving(move || {
        while !collector_stop.load(Ordering::Acquire) {
            // This thread never registers, so it is the one that used to
            // take the "I am alone" fast path.
            if minor {
                crate::gc::minor_collect_internal();
            } else {
                willow_gc_collect();
            }
            std::thread::yield_now();
        }
    }));
    let handles: Vec<_> = (0..workers)
        .map(|worker| {
            std::thread::spawn(crate::runtime::serving(move || {
                racing_root_worker(rounds, 1_000 + worker as i64 * 1_000, minor)
            }))
        })
        .collect();
    for handle in handles {
        handle.join().expect("worker thread panicked");
    }
    stop.store(true, Ordering::Release);
    collector.join().expect("collector thread panicked");
}

#[test]
fn coord_registration_racing_a_major_collection_keeps_the_newcomers_roots() {
    let _guard = isolated_runtime();
    reset_gc();
    run_registration_race(1, 200, false);
    reset_gc();
}

#[test]
fn coord_registration_racing_a_minor_collection_keeps_the_newcomers_roots() {
    let _guard = isolated_runtime();
    reset_gc();
    run_registration_race(1, 200, true);
    reset_gc();
}

#[test]
fn coord_several_mutators_registering_at_once_keep_their_roots() {
    let _guard = isolated_runtime();
    reset_gc();
    run_registration_race(4, 100, false);
    reset_gc();
}

#[test]
fn coord_a_registered_mutators_runtime_root_survives_a_racing_collection() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let _guard = isolated_runtime();
    reset_gc();
    // The same race reaches runtime roots — the scheduler's hold on a task
    // frame — because the sweep, not the scan, is what frees the object.
    let stop = Arc::new(AtomicBool::new(false));
    let collector_stop = stop.clone();
    let collector = std::thread::spawn(crate::runtime::serving(move || {
        while !collector_stop.load(Ordering::Acquire) {
            willow_gc_collect();
            std::thread::yield_now();
        }
    }));
    for round in 0..200 {
        willow_gc_register_mutator();
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let object = unsafe { willow_alloc_object(0, 8) };
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_add_runtime_root(object) };
        // SAFETY: the runtime root keeps this payload alive.
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe { *(object.cast::<i64>()) = 77 };
        for _ in 0..4 {
            willow_gc_safepoint();
            std::thread::yield_now();
        }
        #[cfg(debug_assertions)]
        if let Err(message) = validate_payload_pointer(object, "test") {
            panic!("round {round}: runtime root was collected: {message}");
        }
        // SAFETY: still rooted.
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        assert_eq!(unsafe { *(object.cast::<i64>()) }, 77, "round {round}");
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(object) };
        willow_gc_unregister_mutator();
    }
    stop.store(true, Ordering::Release);
    collector.join().expect("collector thread panicked");
    reset_gc();
}

#[test]
fn coord_a_collection_racing_registration_still_frees_garbage() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let _guard = isolated_runtime();
    reset_gc();
    // Stopping the world for every cycle must not make the collector
    // conservative: unrooted objects allocated by a registering worker are
    // still reclaimed.
    let stop = Arc::new(AtomicBool::new(false));
    let collector_stop = stop.clone();
    let collector = std::thread::spawn(crate::runtime::serving(move || {
        while !collector_stop.load(Ordering::Acquire) {
            willow_gc_collect();
            std::thread::yield_now();
        }
    }));
    for _ in 0..200 {
        willow_gc_register_mutator();
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let _garbage = unsafe { willow_alloc_object(0, 8) };
        willow_gc_safepoint();
        willow_gc_unregister_mutator();
    }
    stop.store(true, Ordering::Release);
    collector.join().expect("collector thread panicked");
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "unrooted objects from a registering worker must still be freed"
    );
    reset_gc();
}

#[cfg(debug_assertions)]
#[test]
fn coord_a_panicking_collection_resumes_the_world() {
    let _guard = isolated_runtime();
    reset_gc();
    // Now that every cycle stops the world, a cycle that panics has to put
    // the world back: an unwind that leaves `stop_requested` set parks every
    // other mutator forever. Recovering a poisoned guard alone cannot repair
    // the stop protocol; unwind cleanup must explicitly resume the world.
    crate::gc::inject_invalid_runtime_root_for_test();
    let result = std::panic::catch_unwind(collect_internal);
    assert!(
        result.is_err(),
        "an invalid runtime root must fail the cycle"
    );
    assert!(
        !runtime()
            .stop_requested
            .load(std::sync::atomic::Ordering::Acquire),
        "the world must be resumed after a panicking cycle"
    );
    reset_gc();
    let slots = [const { std::cell::Cell::new(std::ptr::null_mut()) }; 2];
    let guard = root_stamped_objects(&slots, 9);
    willow_gc_collect();
    assert_stamped_objects_live(&slots, 9, "after a panicking cycle");
    drop(guard);
    reset_gc();
}

#[test]
fn coord_a_lone_thread_still_collects_without_registering() {
    let _guard = isolated_runtime();
    reset_gc();
    // The fast path is gone, so check the ordinary single-threaded program
    // still collects: an unregistered thread with no other mutators must
    // reclaim its garbage and keep its roots.
    let slots = [const { std::cell::Cell::new(std::ptr::null_mut()) }; 2];
    let guard = root_stamped_objects(&slots, 5);
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _garbage = unsafe { willow_alloc_object(0, 8) };
    willow_gc_collect();
    assert_stamped_objects_live(&slots, 5, "lone thread");
    drop(guard);
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "a lone thread's collection reclaims everything once the roots go"
    );
    reset_gc();
}

fn reset_gc() {
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

fn set_threshold(bytes: usize) {
    runtime().heap.lock().unwrap().threshold_bytes = bytes;
    // A direct policy write must re-arm runtime allocation policy checks.
    invalidate_runtime_policy_budgets();
}

fn total_allocs() -> u64 {
    runtime().heap.lock().unwrap().total_allocs
}

fn total_frees() -> u64 {
    runtime().heap.lock().unwrap().total_frees
}

fn header_size() -> usize {
    std::mem::size_of::<GcHeader>()
}

fn obj_size(payload: usize) -> i64 {
    (header_size() + payload) as i64
}

fn new_tlab_state() -> TestTlab {
    tlab_state_for_test()
}

#[test]
fn telemetry_merges_fast_tlab_deltas_once_and_on_unregister() {
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let first = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    assert!(!first.is_null());
    let bytes = GC_HEADER_SIZE + 8;
    let cursor = tls.cursor.load(Ordering::Acquire);
    // Reproduce the generated bump fast path: header, release-published cursor.
    // SAFETY: The allocation cursor reserves this aligned header and its complete payload.
    // The supplied type and mask describe the initialized words.
    unsafe { initialize_generated_object_at_for_test(cursor as *mut u8, bytes, 0, 1, 0) }.unwrap();
    tls.cursor.store(cursor + bytes, Ordering::Release);
    let first = crate::gc_telemetry::snapshot();
    let second = crate::gc_telemetry::snapshot();
    assert_eq!(first.counters.allocation_count, 2);
    assert_eq!(first.counters.allocation_bytes, (bytes * 2) as u64);
    assert_eq!(first.counters.tlab_fast_allocations, 1);
    assert_eq!(
        second.counters.allocation_bytes,
        first.counters.allocation_bytes
    );
    willow_gc_unregister_mutator();
    // `GcTlabState` has no `Drop` hook, so letting the state die can merge
    // nothing: the deltas above are in the totals only because
    // `willow_gc_unregister_mutator` merged them, and the snapshot below
    // stays put no matter how long the state lives.
    assert_eq!(
        crate::gc_telemetry::snapshot().counters.allocation_bytes,
        first.counters.allocation_bytes
    );
    willow_gc_collect();
    assert_eq!(crate::gc_telemetry::snapshot().heap.occupied_bytes, 0);
    reset_gc();
}

/// Reproduce one generated bump allocation: header, release-published cursor.
fn fast_alloc_for_test(tls: &GcTlabState, bytes: usize) -> usize {
    let cursor = tls.cursor.load(Ordering::Acquire);
    // SAFETY: The allocation cursor reserves this aligned header and its complete payload.
    // The supplied type and mask describe the initialized words.
    unsafe { initialize_generated_object_at_for_test(cursor as *mut u8, bytes, 0, 1, 0) }.unwrap();
    tls.cursor.store(cursor + bytes, Ordering::Release);
    cursor
}

/// Generated code keeps no counters: fast counts come from
/// start bits and bytes from the cursor. Both must stay continuous across
/// refills, retirement and unregister, without double counting.
#[test]
fn derived_fast_tlab_counts_survive_refills_retirement_and_unregister() {
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator();
    let tls = new_tlab_state();
    let bytes = GC_HEADER_SIZE + 8;
    let mut fast = 0u64;
    let mut slow = 0u64;
    for round in 0..3 {
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null());
        slow += 1;
        for _ in 0..(round + 1) * 5 {
            fast_alloc_for_test(&tls, bytes);
            fast += 1;
        }
        assert_eq!(willow_gc_tlab_fast_allocations() as u64, fast);
        assert_eq!(
            willow_gc_allocated_bytes() as u64,
            (fast + slow) * bytes as u64
        );
    }
    retire_all_tlabs_locked(&mut runtime().heap.lock().unwrap());
    assert_eq!(willow_gc_tlab_fast_allocations() as u64, fast);
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null());
    slow += 1;
    fast_alloc_for_test(&tls, bytes);
    fast_alloc_for_test(&tls, bytes);
    fast += 2;
    willow_gc_unregister_mutator();
    let counters = crate::gc_telemetry::snapshot().counters;
    assert_eq!(counters.tlab_fast_allocations, fast);
    assert_eq!(counters.allocation_count, fast + slow);
    assert_eq!(counters.allocation_bytes, (fast + slow) * bytes as u64);
    assert_eq!(
        runtime().heap.lock().unwrap().young_allocation_clock,
        counters.allocation_bytes
    );
    reset_gc();
}

/// Retirement indexes headers from start bits; a missing bit (gap) and an
/// extra bit inside an object (overlap) must both be rejected.
#[test]
fn retirement_rejects_unpublished_and_overlapping_start_bits() {
    let _guard = isolated_runtime();
    for extra_bit in [false, true] {
        reset_gc();
        let tls = new_tlab_state();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null());
        let bytes = GC_HEADER_SIZE + 8;
        let cursor = tls.cursor.load(Ordering::Acquire);
        // SAFETY: The allocation cursor reserves this aligned header and its complete
        // payload. The supplied type and mask describe the initialized words.
        unsafe { initialize_generated_object_at_for_test(cursor as *mut u8, bytes, 0, 1, 0) }
            .unwrap();
        tls.cursor.store(cursor + bytes, Ordering::Release);
        let result = std::panic::catch_unwind(|| {
            let mut state = runtime().heap.lock().unwrap_or_else(|p| p.into_inner());
            retire_all_tlabs_unindexed(&mut state);
            let chunk = &state.tlab_chunks[0];
            if extra_bit {
                chunk.mark_bitmap.mark(bytes + GC_REGION_MARK_GRANULE);
            } else {
                chunk.mark_bitmap.unmark(bytes);
            }
            index_retired_chunk(&mut state.tlab_chunks[0]);
        });
        runtime().heap.clear_poison();
        let payload = result.expect_err("inconsistent start bits must be rejected");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or_default();
        assert!(message.contains("was not published"), "{message}");
    }
    reset_gc();
}

#[test]
fn telemetry_promotion_is_not_a_second_logical_allocation() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    let mut parent = willow_alloc_typed(8, 1);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut parent) };
    // SAFETY: The destination describes this reference update. Any asserted header belongs to
    // its live GC payload.
    unsafe {
        willow_gc_write_barrier(
            parent,
            std::ptr::null_mut(),
            young,
            GcStoreDestination::ObjectField as i64,
        )
    };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *parent.cast::<*mut u8>() = young;
    }
    let before = crate::gc_telemetry::snapshot();
    crate::gc::minor_collect_internal();
    let after = crate::gc_telemetry::snapshot();
    assert_eq!(
        after.counters.allocation_count,
        before.counters.allocation_count
    );
    assert_eq!(
        after.counters.allocation_bytes,
        before.counters.allocation_bytes
    );
    assert_eq!(after.counters.promoted_objects, 0);
    assert_eq!(after.counters.promoted_bytes, 0);
    assert_eq!(willow_gc_survivor_copies(), 1);
    assert_eq!(willow_gc_survivor_bytes(), (GC_HEADER_SIZE + 8) as i64);
    assert_eq!(after.last_cycle.reclaimed_bytes, 0);
    assert_eq!(after.counters.released_bytes, GC_TLAB_CHUNK_SIZE as u64);
    assert_eq!(
        after.last_cycle.marked_bytes,
        (2 * (GC_HEADER_SIZE + 8)) as u64
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

#[test]
fn compact_header_descriptors_follow_sweep_copy_and_reset() {
    let _guard = isolated_runtime();
    reset_gc();
    let key = willow_abi::GcLayoutDescriptor {
        type_id: 0,
        layout_id: 0x9713_2026,
        gc_ref_mask: 0,
        size: (GC_HEADER_SIZE + 8) as u64,
    };
    let tls = new_tlab_state();
    for _ in 0..2 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_gc_alloc_layout(key.layout_id, 0, 8, 0) };
    }
    assert_eq!(layouts::references(key), 2);
    willow_gc_collect();
    assert_eq!(layouts::references(key), 0);
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), key.layout_id, 0, 8, 0) };
    let mut parent = willow_alloc_typed(8, 1);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut parent) };
    // SAFETY: The destination describes this reference update. Any asserted header belongs to
    // its live GC payload.
    unsafe {
        willow_gc_write_barrier(
            parent,
            std::ptr::null_mut(),
            young,
            GcStoreDestination::ObjectField as i64,
        )
    };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *parent.cast::<*mut u8>() = young;
    }
    for _ in 0..2 {
        crate::gc::minor_collect_internal();
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        let moved = unsafe { *parent.cast::<*mut u8>() };
        assert_ne!(young, moved);
        young = moved;
        assert_eq!(layouts::references(key), 1);
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
    assert_eq!(layouts::references(key), 0);
    // Reset must retire the active TLAB prefix before releasing descriptors.
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    unsafe { willow_gc_alloc_slow(tls.as_ptr(), key.layout_id, 0, 8, 0) };
    assert_eq!(layouts::references(key), 1);
    reset_gc();
    assert_eq!(layouts::references(key), 0);
}

#[test]
fn compact_static_header_reclamation_keeps_hole_size() {
    static DESCRIPTOR: willow_abi::GcLayoutDescriptor = willow_abi::GcLayoutDescriptor {
        type_id: 23,
        layout_id: 42,
        gc_ref_mask: 0,
        size: 24,
    };
    let mut header = GcHeader {
        marked: false,
        allocated: true,
        generation: GC_GENERATION_YOUNG,
        age: 0,
        descriptor_owned: false,
        remembered: 0,
        shared: 0,
        descriptor: &DESCRIPTOR as *const _ as usize,
    };
    let object = HeapObject::from_raw(&mut header).unwrap();
    assert_eq!(object.type_id(), 23);
    object.reclaim_in_place();
    assert!(!object.allocated());
    assert_eq!(object.size(), 24);
    object.reclaim_in_place();
    assert_eq!(object.size(), 24);
}

#[test]
fn test_gc_generated_header_and_tlab_abi_layout() {
    assert_eq!(GC_HEADER_SIZE, 16);
    assert_eq!(std::mem::size_of::<willow_abi::GcLayoutDescriptor>(), 32);
    assert_eq!(
        std::mem::offset_of!(willow_abi::GcLayoutDescriptor, type_id),
        0
    );
    assert_eq!(
        std::mem::offset_of!(willow_abi::GcLayoutDescriptor, layout_id),
        8
    );
    assert_eq!(
        std::mem::offset_of!(willow_abi::GcLayoutDescriptor, gc_ref_mask),
        16
    );
    assert_eq!(
        std::mem::offset_of!(willow_abi::GcLayoutDescriptor, size),
        24
    );
    assert_eq!(std::mem::offset_of!(GcHeader, marked), 0);
    assert_eq!(std::mem::offset_of!(GcHeader, allocated), 1);
    assert_eq!(std::mem::offset_of!(GcHeader, generation), 2);
    assert_eq!(std::mem::offset_of!(GcHeader, age), 3);
    assert_eq!(std::mem::offset_of!(GcHeader, descriptor_owned), 4);
    assert_eq!(
        std::mem::offset_of!(GcHeader, remembered),
        willow_abi::gc_header::REMEMBERED_OFFSET as usize
    );
    assert_eq!(
        std::mem::offset_of!(GcHeader, generation),
        willow_abi::gc_header::GENERATION_OFFSET as usize
    );
    assert_eq!(std::mem::offset_of!(GcHeader, descriptor), 8);
    assert_eq!(GC_TLAB_STATE_SIZE, 24);
    assert_eq!(GC_TLAB_STATE_SIZE as u32, willow_abi::tlab::STATE_SIZE);
    assert_eq!(std::mem::offset_of!(GcTlabState, cursor), 0);
    assert_eq!(std::mem::offset_of!(GcTlabState, limit), 8);
    assert_eq!(
        std::mem::offset_of!(GcTlabState, start_bits) as u32,
        willow_abi::tlab::start_bits_offset(8)
    );
}

#[test]
fn unified_schema_pins_native_gc_layouts() {
    use willow_abi::GcLayoutDescriptor;
    use willow_abi::schema::SharedLayout;
    let width = std::mem::size_of::<usize>() as u32;
    let cases: &[(SharedLayout, usize, &[usize])] = &[
        (
            SharedLayout::GcHeader,
            std::mem::size_of::<GcHeader>(),
            &[
                std::mem::offset_of!(GcHeader, marked),
                std::mem::offset_of!(GcHeader, allocated),
                std::mem::offset_of!(GcHeader, generation),
                std::mem::offset_of!(GcHeader, age),
                std::mem::offset_of!(GcHeader, descriptor_owned),
                std::mem::offset_of!(GcHeader, remembered),
                std::mem::offset_of!(GcHeader, descriptor),
            ],
        ),
        (
            SharedLayout::GcDescriptor,
            std::mem::size_of::<GcLayoutDescriptor>(),
            &[
                std::mem::offset_of!(GcLayoutDescriptor, type_id),
                std::mem::offset_of!(GcLayoutDescriptor, layout_id),
                std::mem::offset_of!(GcLayoutDescriptor, gc_ref_mask),
                std::mem::offset_of!(GcLayoutDescriptor, size),
            ],
        ),
        (
            SharedLayout::Tlab,
            std::mem::size_of::<GcTlabState>(),
            &[
                std::mem::offset_of!(GcTlabState, cursor),
                std::mem::offset_of!(GcTlabState, limit),
                std::mem::offset_of!(GcTlabState, start_bits),
            ],
        ),
    ];
    for &(layout, size, offsets) in cases {
        assert!(willow_abi::RUNTIME_ABI.layouts.contains(&layout));
        assert_eq!(layout.size(width) as usize, size);
        assert_eq!(layout.fields().len(), offsets.len());
        for (field, &offset) in offsets.iter().enumerate() {
            assert_eq!(layout.field_offset(field, width), Some(offset as u32));
        }
    }
}

#[test]
fn native_gc_schema_rejects_unknown_ids_and_incorrect_hooks() {
    use willow_abi::runtime_type_ids::*;
    unsafe fn trace(_: *mut u8, _: &mut Vec<*mut *mut u8>) {}
    unsafe fn finalize(_: *mut u8) {}
    for id in [
        NO_TYPE_ID,
        GENERATED_TYPE_ID_MIN,
        GENERATED_TYPE_ID_MAX,
        u32::MAX,
        GC_BITMAP_TYPE_ID,
    ] {
        // SAFETY: These inert hooks are used only to check descriptor construction; this test
        // never installs them.
        assert!(std::panic::catch_unwind(|| unsafe { NativeGcType::new(id, None, None) }).is_err());
    }
    for row in willow_abi::RUNTIME_ABI.types {
        for trace in [None, Some(trace as TraceFn)] {
            for drop_fn in [None, Some(finalize as DropFn)] {
                let result =
                    // SAFETY: These inert hooks are used only to check descriptor
                    // construction; this test never installs them.
                    std::panic::catch_unwind(|| unsafe { NativeGcType::new(row.type_id, trace, drop_fn) });
                assert_eq!(
                    result.is_ok(),
                    row.accepts_native_hooks(trace.is_some(), drop_fn.is_some())
                );
            }
        }
    }
}

#[test]
fn test_gc_tlab_large_object_uses_old_region_slow_path() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    let payload_size = GC_TLAB_MAX_OBJECT_SIZE as i64;
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let ptr = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 7, 9, payload_size, 0) };
    assert!(!ptr.is_null());
    assert_eq!(willow_gc_tlab_fast_allocations(), 0);
    assert_eq!(willow_gc_tlab_slow_allocations(), 1);
    assert_eq!(willow_gc_tlab_large_allocations(), 1);
    assert_eq!(willow_gc_tlab_refills(), 0);
    assert_eq!(willow_gc_tlab_reserved_bytes(), 0);
    assert_eq!(
        willow_gc_allocated_bytes(),
        GC_HEADER_SIZE as i64 + payload_size
    );
    reset_gc();
}

#[test]
fn test_gc_tlab_refill_slow_path_coordinates_threshold_collection() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let first = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    assert!(!first.is_null());
    assert_eq!(willow_gc_tlab_refills(), 1);
    // Young bytes within the nursery budget belong to minor collections; a zero budget lets
    // the first chunk's bytes reach the
    // major threshold.
    runtime().heap.lock().unwrap().nursery_threshold_bytes = 0;
    set_threshold(1);
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let second = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    assert!(!second.is_null());
    assert_eq!(
        willow_gc_allocated_bytes(),
        (GC_HEADER_SIZE + 8) as i64,
        "the unrooted object in the retired first chunk was collected"
    );
    assert_eq!(willow_gc_tlab_refills(), 2);
    assert_eq!(total_frees(), 1);
    reset_gc();
}

#[test]
fn test_gc_minor_collection_moves_heap_reachable_young_and_updates_slot() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 11, 0, 8, 0) };
    assert!(!young.is_null());
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(young as *mut i64) = 0x1234 };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let mut parent = unsafe { willow_gc_alloc_layout(12, 0, 8, 0b1) };
    // SAFETY: The store uses its heap fixture’s objects for proven payloads and the addressed
    // element for a slot-specific barrier.
    unsafe {
        willow_gc_write_barrier(
            parent,
            std::ptr::null_mut(),
            young,
            GcStoreDestination::ObjectField as i64,
        )
    };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *(parent as *mut *mut u8) = young };
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut parent) };

    crate::gc::minor_collect_internal();

    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let moved = unsafe { *(parent as *mut *mut u8) };
    assert_ne!(moved, young, "heap-only young child should be copied");
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(moved as *mut i64) }, 0x1234);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(moved)).generation },
        GC_GENERATION_YOUNG
    );
    assert_eq!(willow_gc_moved_objects(), 1);
    assert_eq!(willow_gc_remembered_set_size(), 1);
    assert_eq!(willow_gc_tlab_reserved_bytes(), GC_TLAB_CHUNK_SIZE as i64);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_minor_collection_defers_direct_young_root_outside_relocation_scope() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let original = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 21, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(original as *mut i64) = 77 };
    let mut young = original;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut young) };

    // Runtime code may hold a raw copy, so the collection waits instead of
    // pinning the referent's chunk.
    crate::gc::minor_collect_internal();

    assert_eq!(young, original);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(young as *mut i64) }, 77);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(young)).generation },
        GC_GENERATION_YOUNG
    );
    assert_eq!(crate::gc::deferred_minor_collections_for_test(), 1);
    assert_eq!(willow_gc_minor_collections(), 0);
    assert_eq!(willow_gc_promoted_objects(), 0);
    assert_eq!(willow_gc_pinned_region_count(), 0);

    // The next relocation-safe collection moves it.
    willow_gc_minor_collect();
    assert_ne!(young, original);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(young as *mut i64) }, 77);
    assert_eq!(willow_gc_pinned_region_count(), 0);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    assert_eq!(willow_gc_tlab_reserved_bytes(), 0);
    reset_gc();
}

#[test]
fn test_gc_minor_collection_pins_runtime_held_root_under_hard_memory_limit() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 21, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(young as *mut i64) = 76 };
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut young) };
    // A hard budget cannot grow the nursery, so the collection must reclaim
    // now and promotes the runtime-held referent in place.
    runtime().heap.lock().unwrap().memory_limit_bytes = Some(64 * GC_OLD_REGION_SIZE);

    crate::gc::minor_collect_internal();

    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(young as *mut i64) }, 76);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(young)).generation },
        GC_GENERATION_OLD
    );
    assert_eq!(crate::gc::deferred_minor_collections_for_test(), 0);
    assert_eq!(willow_gc_promoted_objects(), 1);
    assert_eq!(willow_gc_pinned_region_count(), 1);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[test]
fn test_gc_minor_collection_relocates_generated_code_root_slots() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let original = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 21, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(original as *mut i64) = 77 };
    let mut slot = original;
    let mut alias = original;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut slot);
        willow_push_root(&raw mut alias);
    }

    // The generated-code entry point runs inside a relocation-safe scope.
    willow_gc_minor_collect();

    assert_ne!(slot, original);
    assert_eq!(alias, slot, "every slot naming the object is rewritten");
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(slot as *mut i64) }, 77);
    assert_eq!(willow_gc_moved_objects(), 1);
    assert_eq!(willow_gc_pinned_promotions(), 0);
    assert_eq!(willow_gc_pinned_region_count(), 0);
    assert!(!super::safepoint::relocation_safe(), "scope restored");

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[test]
fn test_gc_minor_collection_rewrites_parked_relocatable_stack_roots() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let original = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 21, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(original as *mut i64) = 79 };
    let mut slot = original;
    let scope = super::safepoint::RelocationSafeScope::enter();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // SAFETY: The owning thread parks its live shadow stack at a valid depth and keeps the slots
    // alive until discharge.
    let token = unsafe { park_current_roots(0) };
    // The scheduler side of the park is runtime code.
    assert!(!super::safepoint::relocation_safe());

    crate::gc::minor_collect_internal();

    assert_ne!(slot, original);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(slot as *mut i64) }, 79);
    assert_eq!(willow_gc_pinned_region_count(), 0);
    // SAFETY: The matching park token still owns these live slots and is resumed by their owner.
    unsafe { resume_parked_roots(token) };
    assert!(
        super::safepoint::relocation_safe(),
        "resume restores the scope"
    );
    drop(scope);
    assert!(!super::safepoint::relocation_safe());

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_minor_collection_defers_roots_parked_from_runtime_code() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let original = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 21, 0, 8, 0) };
    let mut slot = original;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // SAFETY: The owning thread parks its live shadow stack at a valid depth and keeps the slots
    // alive until discharge.
    let token = unsafe { park_current_roots(0) };

    // Even a generated-code collection cannot rewrite slots whose frames
    // parked outside a relocation-safe scope; it defers until they resume.
    willow_gc_minor_collect();

    assert_eq!(slot, original);
    assert_eq!(willow_gc_moved_objects(), 0);
    assert_eq!(crate::gc::deferred_minor_collections_for_test(), 1);
    assert_eq!(willow_gc_pinned_region_count(), 0);
    // SAFETY: The matching park token still owns these live slots and is resumed by their owner.
    unsafe { resume_parked_roots(token) };
    assert!(!super::safepoint::relocation_safe());

    willow_gc_minor_collect();
    assert_ne!(slot, original);
    assert_eq!(willow_gc_pinned_region_count(), 0);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_minor_deferral_backs_off_and_is_bounded_by_an_indefinite_park() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let original = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 21, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(original as *mut i64) = 81 };
    let mut slot = original;
    let depth = gc_thread_root_depth();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // A task blocked in runtime code that never resumes during the loop.
    // SAFETY: The owning thread parks its live shadow stack at a valid depth and keeps the slots
    // alive until discharge.
    let token = unsafe { park_current_roots(depth) };
    let threshold = runtime().heap.lock().unwrap().nursery_threshold_bytes;

    let mut max_young = 0;
    let mut slow_paths = 0usize;
    while willow_gc_minor_collections() == 0 {
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 22, 0, 64, 0) }.is_null());
        slow_paths += 1;
        max_young = max_young.max(runtime().heap.lock().unwrap().young_allocated_bytes);
        if slow_paths >= 1 << 16 {
            let state = runtime().heap.lock().unwrap();
            panic!(
                "deferral never escalated: young={} threshold={} retry={} start={:?} deferred={} majors={}",
                state.young_allocated_bytes,
                state.nursery_threshold_bytes,
                state.minor_retry_bytes,
                state.minor_deferral_start_bytes,
                state.survivor_stats.deferred_minor_collections,
                state.major_collections,
            );
        }
    }

    // Each deferral waits one TLAB chunk before the next stop-the-world
    // attempt, so retries scale with the nursery threshold, not with the
    // number of slow paths.
    let deferred = crate::gc::deferred_minor_collections_for_test() as usize;
    eprintln!(
        "indefinite park: threshold={threshold} slow_paths={slow_paths} deferred={deferred} max_young={max_young}"
    );
    assert!(deferred >= 1);
    assert!(
        deferred <= threshold / GC_TLAB_CHUNK_SIZE + 2,
        "deferred={deferred} threshold={threshold} slow_paths={slow_paths}"
    );
    assert!(slow_paths > 4 * deferred, "slow_paths={slow_paths}");
    // Young growth during the park is bounded by about one extra threshold.
    assert!(
        max_young <= 2 * threshold + 2 * GC_TLAB_CHUNK_SIZE,
        "max_young={max_young} threshold={threshold}"
    );
    // The escalated collection keeps only the runtime-held referent in place.
    assert_eq!(slot, original);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(slot as *mut i64) }, 81);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(slot)).generation },
        GC_GENERATION_OLD
    );
    assert_eq!(willow_gc_pinned_promotions(), 1);
    let state = runtime().heap.lock().unwrap();
    assert_eq!(state.minor_deferral_start_bytes, None);
    assert_eq!(state.minor_retry_bytes, 0);
    drop(state);

    // SAFETY: The matching park token still owns these live slots and is resumed by their owner.
    unsafe { resume_parked_roots(token) };
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[test]
fn test_gc_runtime_root_slot_relocates_young_referent() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let original = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 22, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(original as *mut i64) = 78 };
    let slot = Box::new(std::cell::Cell::new(original));
    // SAFETY: The registration and removal use the same initialized slot, whose storage spans
    // both operations.
    unsafe { willow_gc_add_runtime_root_slot(slot.as_ptr()) };
    assert_eq!(crate::gc::runtime_root_count(), 1);

    // Runtime-root slots are rewritable even outside a relocation scope.
    crate::gc::minor_collect_internal();

    assert_ne!(slot.get(), original);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(slot.get() as *mut i64) }, 78);
    assert_eq!(willow_gc_moved_objects(), 1);
    assert_eq!(willow_gc_pinned_region_count(), 0);
    willow_gc_collect();
    assert_eq!(
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe { *(slot.get() as *mut i64) },
        78,
        "major keeps slot roots"
    );

    // SAFETY: The registration and removal use the same initialized slot, whose storage spans
    // both operations.
    unsafe { willow_gc_remove_runtime_root_slot(slot.as_ptr()) };
    assert_eq!(crate::gc::runtime_root_count(), 0);
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[test]
fn test_gc_address_runtime_root_rejects_young_object() {
    use super::failure_policy_tests::{GC_FATAL_CASE, assert_fatal_child};
    if std::env::var_os(GC_FATAL_CASE).is_some() {
        let _guard = isolated_runtime();
        reset_gc();
        let tls = new_tlab_state();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 22, 0, 8, 0) };
        // SAFETY: The allocator returned a live payload. Registration rejects its known
        // young generation before retaining its address.
        unsafe { willow_gc_add_runtime_root(young) };
        unreachable!("a young address root must abort");
    }
    assert_fatal_child(
        "gc::tests::test_gc_address_runtime_root_rejects_young_object",
        "young-address-root",
        "young object registered as an address runtime root",
    );
}

#[test]
fn test_gc_minor_collection_reclaims_unreachable_nursery() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 31, 0, 8, 0) };
    assert!(!young.is_null());

    crate::gc::minor_collect_internal();

    assert_eq!(willow_gc_allocated_bytes(), 0);
    assert_eq!(willow_gc_tlab_reserved_bytes(), 0);
    assert_eq!(willow_gc_minor_collections(), 1);
    reset_gc();
}

#[test]
fn test_gc_minor_collection_updates_array_reference_slots() {
    let _guard = isolated_runtime();
    // This fixture specifically verifies nursery evacuation and its barrier.
    let _stress = GcStressTestScope::normal();
    reset_gc();
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut array = unsafe { crate::array::willow_array_new(1, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut array) };
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 41, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(young as *mut i64) = 901 };
    // SAFETY: The destination is the live fixture array; the element word matches its
    // declared storage and tracing layout.
    unsafe { crate::array::willow_array_set(array, 0, young as i64) };
    assert!(willow_gc_remembered_set_size() > 0);
    assert!(willow_gc_dirty_card_count() > 0);

    crate::gc::minor_collect_internal();

    // SAFETY: The fixture retains the array allocated for these accesses.
    let moved = unsafe { crate::array::willow_array_get(array, 0) } as *mut u8;
    assert_ne!(moved, young);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(moved as *mut i64) }, 901);
    assert!(willow_gc_dirty_card_count() > 0);
    crate::gc::minor_collect_internal();
    assert_eq!(willow_gc_dirty_card_count(), 0);
    // SAFETY: The fixture retains the array allocated for these accesses.
    let tenured = unsafe { crate::array::willow_array_get(array, 0) } as *mut u8;
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *tenured.cast::<i64>() }, 901);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_minor_collection_updates_map_reference_slots() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut map = crate::map::willow_map_new(0, 3, 1);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut map) };
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 42, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(young as *mut i64) = 902 };
    // SAFETY: The constructor and reference flags agree. Each pointer word comes from a live
    // fixture object at the call.
    unsafe { crate::map::willow_map_insert(map, 7, 0, young as i64, 1) };
    assert!(willow_gc_remembered_set_size() > 0);

    crate::gc::minor_collect_internal();

    // SAFETY: The live map has scalar keys and this lookup borrows no pointer-valued key.
    let option = unsafe { crate::map::willow_map_get(map, 7, 0, 0) };
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    let moved = unsafe { *((option as *mut *mut u8).add(1)) };
    assert_ne!(moved, young);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(moved as *mut i64) }, 902);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_channel_send_publishes_its_value_and_a_minor_moves_it() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut channel = crate::channel::willow_channel_new(1) as *mut u8;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut channel) };
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 43, 0, 8, 0) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe { *(young as *mut i64) = 903 };
    // SAFETY: The constructor selected this channel element representation and the channel
    // remains live during the send.
    unsafe { crate::channel::willow_channel_send_ptr(channel.cast(), young.cast()) };
    // The receiver may be another task: the send marks the value shared but
    // leaves it young; the old channel is remembered, so the next minor
    // evacuates the value and rewrites the queued slot.
    let object = HeapObject::from_payload(GcPayload::from_raw(young).unwrap());
    assert!(object.shared());
    assert_eq!(object.generation(), GC_GENERATION_YOUNG);

    crate::gc::minor_collect_internal();

    // SAFETY: The handle is null or the live channel retained for this operation.
    let received = unsafe { crate::channel::willow_channel_recv_ptr(channel.cast()) }.cast::<u8>();
    assert_ne!(received, young);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(received as *mut i64) }, 903);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_minor_moves_values_waiting_in_a_channel_inbox() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut channel = crate::channel::willow_channel_new(1) as *mut u8;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut channel) };
    let tls = new_tlab_state();
    // One send and one take open the producer inbox of the idle channel.
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let opener = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 43, 0, 8, 0) };
    // SAFETY: The constructor selected this channel element representation and the channel
    // remains live during the send.
    unsafe { crate::channel::willow_channel_send_ptr(channel.cast(), opener.cast()) };
    let mut payload = 0;
    assert_eq!(
        // SAFETY: The channel handle is current and the payload output owns a disjoint
        // writable i64 across the receive.
        unsafe { crate::channel::willow_channel_recv_take(channel.cast(), &mut payload) },
        1
    );
    let young: Vec<*mut u8> = (0..3)
        .map(|index| {
            // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
            // size and tracing metadata describe the object initialized here.
            let value = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 43, 0, 8, 0) };
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            unsafe { *(value as *mut i64) = 910 + index };
            // SAFETY: The constructor selected this channel element representation and the
            // channel remains live during the send.
            unsafe { crate::channel::willow_channel_send_ptr(channel.cast(), value.cast()) };
            value
        })
        .collect();

    crate::gc::minor_collect_internal();

    for (index, &before) in young.iter().enumerate() {
        let mut received = 0;
        assert_eq!(
            // SAFETY: The channel handle is current and the payload output owns a disjoint
            // writable i64 across the receive.
            unsafe { crate::channel::willow_channel_recv_take(channel.cast(), &mut received) },
            1
        );
        let received = received as *mut u8;
        assert_ne!(received, before, "the minor evacuated the inbox value");
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        assert_eq!(unsafe { *(received as *mut i64) }, 910 + index as i64);
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

// -------------------------------------------------------------------------
// 基本: alloc
// -------------------------------------------------------------------------

#[test]
fn test_gc_alloc_returns_non_null() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 16) };
    assert!(!ptr.is_null());
    reset_gc();
}

#[test]
fn test_gc_alloc_zero_size_object() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(0, 0) };
    assert!(!ptr.is_null(), "zero-payload allocation should succeed");
    reset_gc();
}

#[test]
fn test_gc_allocated_bytes_increases() {
    let _guard = isolated_runtime();
    reset_gc();
    let before = willow_gc_allocated_bytes();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 64) };
    let after = willow_gc_allocated_bytes();
    assert!(after > before);
    reset_gc();
}

/// allocated_bytes はヘッダ込みのサイズを追跡していること
#[test]
fn test_gc_allocated_bytes_includes_header_overhead() {
    let _guard = isolated_runtime();
    reset_gc();
    let payload: i64 = 40;
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, payload) };
    let expected = (header_size() as i64) + payload;
    assert_eq!(
        willow_gc_allocated_bytes(),
        expected,
        "allocated_bytes must include GcHeader overhead"
    );
    reset_gc();
}

/// total_allocs カウンタが増える
#[test]
fn test_gc_total_allocs_counter() {
    let _guard = isolated_runtime();
    reset_gc();
    let before = total_allocs();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 8) };
    assert_eq!(total_allocs(), before + 3);
    reset_gc();
}

#[test]
fn test_gc_alloc_wrapper_uses_opaque_type_and_zero_mask() {
    let _guard = isolated_runtime();
    reset_gc();
    let ptr = willow_alloc(16);
    let header = payload_to_header(ptr);
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .type_id,
        0
    );
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .layout_id,
        0
    );
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .gc_ref_mask,
        0
    );
    reset_gc();
}

#[test]
fn test_gc_alloc_typed_records_ref_mask() {
    let _guard = isolated_runtime();
    reset_gc();
    let ptr = willow_alloc_typed(16, 0b10);
    let header = payload_to_header(ptr);
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .gc_ref_mask,
        0b10
    );
    reset_gc();
}

#[test]
fn test_gc_bitmap_and_inline_slots_follow_mixed_storage_layout() {
    let _guard = isolated_runtime();
    reset_gc();
    // Inline bit 1 and extended bit 65 have a scalar word immediately
    // before them. Both paths must locate the same storage-word stride.
    static BITMAP: [u64; 3] = [2, 0b10, 0b10];
    let bytes = 66 * GC_STORAGE_WORD_BYTES;
    let fingerprint = willow_abi::gc_bitmap_layout_id(
        bytes as i64,
        17,
        willow_abi::gc_bitmap_fingerprint(&BITMAP[1..]),
    );
    // SAFETY: The immutable count-prefixed tracing bitmap covers the requested payload and
    // outlives its GC users.
    let parent =
        unsafe { willow_gc_alloc_bitmap(fingerprint as i64, bytes as i64, BITMAP.as_ptr()) };
    let child = willow_alloc(8);
    let object = HeapObject::from_raw(payload_to_header(parent)).unwrap();
    assert_eq!(object.trace_metadata().layout_id, fingerprint);
    assert_eq!(object.trace_metadata().gc_ref_mask, BITMAP.as_ptr() as u64);
    assert_eq!(
        std::mem::size_of::<GcHeader>(),
        willow_abi::gc_header::size(std::mem::size_of::<usize>() as u32) as usize
    );
    let offsets = [
        willow_abi::WordLayout::new(&[willow_abi::SlotKind::Word])
            .byte_size(std::mem::size_of::<usize>() as u32) as usize,
        65 * GC_STORAGE_WORD_BYTES,
    ];
    for &offset in &offsets {
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        unsafe {
            parent
                .add(offset - GC_STORAGE_WORD_BYTES)
                .cast::<i64>()
                .write(i64::MAX);
            parent.add(offset).cast::<*mut u8>().write(child);
        }
    }
    let slots = object_reference_slots(object, &HashMap::new());
    assert_eq!(slots.len(), 2);
    for (slot, offset) in slots.iter().zip(offsets) {
        assert_eq!(*slot as usize - parent as usize, offset);
        // SAFETY: The owner of this registered or traced slot keeps its pointer storage live for
        // this read or write.
        assert_eq!(unsafe { **slot }, child);
    }
    assert_eq!(object.payload_word(1).unwrap().as_ptr(), child);
    assert_eq!(object.payload_word(65).unwrap().as_ptr(), child);
    let mut root = parent;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), obj_size(bytes) + obj_size(8));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

#[test]
fn reserved_bitmap_allocators_trace_the_same_wide_layout() {
    let _guard = isolated_runtime();
    reset_gc();
    static BITMAP: [u64; 3] = [2, 0, 2];
    let bytes = (66 * GC_STORAGE_WORD_BYTES) as i64;
    let id = willow_abi::GC_BITMAP_TYPE_ID;
    let mask = BITMAP.as_ptr() as u64;
    let layout =
        willow_abi::gc_bitmap_layout_id(bytes, 17, willow_abi::gc_bitmap_fingerprint(&BITMAP[1..]));
    let tlab = tlab_state_for_test();
    for allocator in 0..4 {
        // SAFETY: The immutable descriptor spans 66 zero-initialized words with one
        // reference at index 65. The mutator owns the TLAB until its guard unregisters.
        let payload = unsafe {
            match allocator {
                0 => willow_gc_alloc_layout(layout, i64::from(id), bytes, mask),
                1 => willow_alloc_with_layout(GcObjectKind::Class, id, bytes, mask),
                2 => willow_gc_alloc_slow(tlab.as_ptr(), layout, i64::from(id), bytes, mask),
                _ => willow_gc_alloc_bitmap(layout as i64, bytes, BITMAP.as_ptr()),
            }
        };
        assert!(!payload.is_null());
        let object = HeapObject::from_raw(payload_to_header(payload)).unwrap();
        assert_eq!(object.trace_metadata().gc_ref_mask, mask);
        assert_eq!(
            object_reference_slots(object, &HashMap::new()),
            [payload.wrapping_add(65 * GC_STORAGE_WORD_BYTES).cast()]
        );
    }
}

#[test]
fn moving_tlab_guard_keeps_registration_stable_until_drop() {
    let _guard = isolated_runtime();
    reset_gc();
    let tlab = tlab_state_for_test();
    let address = tlab.as_ptr() as usize;
    // SAFETY: The guard owns the initialized TLAB through retirement. This object
    // contains one zeroed scalar word and has no native callbacks.
    assert!(!unsafe { willow_gc_alloc_slow(tlab.as_ptr(), 0, 0, 8, 0) }.is_null());
    let moved = Box::new(tlab);
    assert_eq!(moved.as_ptr() as usize, address);
    assert!(
        runtime()
            .heap
            .lock()
            .unwrap()
            .tlab_states
            .contains_key(&address)
    );
    drop(moved);
    assert!(
        !runtime()
            .heap
            .lock()
            .unwrap()
            .tlab_states
            .contains_key(&address)
    );
    willow_gc_collect();
}

#[test]
fn bitmap_fingerprints_are_independent_of_descriptor_addresses() {
    let _guard = isolated_runtime();
    reset_gc();
    for words in [0usize, 1, 2, 8, 32, 128] {
        let mut descriptor = vec![0u64; words + 1];
        descriptor[0] = words as u64;
        if words > 0 {
            descriptor[words] = 1;
        }
        let copy = descriptor.clone();
        let bytes = words * 64 * GC_STORAGE_WORD_BYTES;
        let fingerprint = willow_abi::gc_bitmap_layout_id(
            bytes as i64,
            17,
            willow_abi::gc_bitmap_fingerprint(&descriptor[1..]),
        );
        assert_eq!(
            fingerprint,
            willow_abi::gc_bitmap_layout_id(
                bytes as i64,
                17,
                willow_abi::gc_bitmap_fingerprint(&copy[1..])
            )
        );
        assert_ne!(
            fingerprint,
            willow_abi::gc_bitmap_layout_id(
                bytes as i64,
                18,
                willow_abi::gc_bitmap_fingerprint(&copy[1..])
            )
        );
        for data in [&descriptor, &copy] {
            // SAFETY: The immutable count-prefixed tracing bitmap covers the requested
            // payload and outlives its GC users.
            let ptr =
                unsafe { willow_gc_alloc_bitmap(fingerprint as i64, bytes as i64, data.as_ptr()) };
            let object = HeapObject::from_raw(payload_to_header(ptr)).unwrap();
            assert_eq!(object.trace_metadata().layout_id, fingerprint);
            assert_eq!(object.trace_metadata().gc_ref_mask, data.as_ptr() as u64);
            let slots = object_reference_slots(object, &HashMap::new());
            assert_eq!(slots.len(), usize::from(words > 0));
            if words > 0 {
                assert_eq!(
                    slots[0] as usize - ptr as usize,
                    (words - 1) * 64 * GC_STORAGE_WORD_BYTES
                );
            }
        }
        // Reclaim objects before their borrowed descriptors leave scope.
        reset_gc();
    }
}

#[test]
fn test_gc_layout_allocation_records_central_metadata() {
    let _guard = isolated_runtime();
    reset_gc();
    assert_eq!(
        gc_layout_id(GcObjectKind::Enum, 16, 0, 0b10),
        0x17b2_8090_98b9_7b2d,
        "compiler/runtime layout fingerprint contract changed"
    );
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_gc_alloc_layout(0xCAFE, 42, 24, 0b101) };
    assert!(!ptr.is_null());
    let header = payload_to_header(ptr);
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .layout_id,
        0xCAFE
    );
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .type_id,
        42
    );
    assert_eq!(
        HeapObject::from_raw(header)
            .unwrap()
            .trace_metadata()
            .gc_ref_mask,
        0b101
    );
    assert_eq!(
        HeapObject::from_raw(header).unwrap().size(),
        header_size() + 24
    );
    reset_gc();
}

#[test]
fn test_gc_write_barrier_ignores_old_to_old_store() {
    let _guard = isolated_runtime();
    reset_gc();
    let child = willow_alloc(8);
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let parent = unsafe { willow_gc_alloc_layout(7, 0, 8, 0b1) };
    // SAFETY: The store uses its heap fixture’s objects for proven payloads and the addressed
    // element for a slot-specific barrier.
    unsafe { willow_gc_write_barrier(parent, std::ptr::null_mut(), child, 1) };
    assert_eq!(willow_gc_remembered_set_size(), 0);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *(parent as *mut *mut u8) = child };
    let mut slot = parent;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8) * 2,
        "old-to-old store must preserve mask-based tracing semantics"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

#[test]
fn test_gc_barrier_verifier_rejects_unremembered_old_to_young_edge() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 51, 0, 8, 0) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let parent = unsafe { willow_gc_alloc_layout(52, 0, 8, 0b1) };
    // Intentionally bypass the central barrier to prove verification catches it.
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *(parent as *mut *mut u8) = young };
    let trace_registry = type_registry().lock().unwrap().clone();
    let result = {
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_locked(&mut state);
        verify_remembered_set(&state, &trace_registry)
    };
    assert!(
        result
            .expect_err("missing barrier entry must be rejected")
            .contains("without a remembered-set entry")
    );
    reset_gc();
}

// Exercise the production sweep directly to isolate sweep work from mark
// discovery and allocation costs. All fixture pointers remain GC-owned.
#[test]
fn test_gc_sweep_scaling_and_fragmentation() {
    let _guard = isolated_runtime();
    for large in [false, true] {
        for n in [32, 64, 128, 256] {
            reset_gc();
            set_threshold(usize::MAX);
            let payload_size = if large { GC_LARGE_OBJECT_THRESHOLD } else { 8 };
            let objects: Vec<_> = (0..2 * n)
                // SAFETY: The requested layout describes the initialized words of this object
                // and its type’s tracing or finalization contract.
                .map(|_| unsafe { willow_alloc_object(61, payload_size as i64) })
                .collect();
            for (index, &payload) in objects.iter().enumerate() {
                // SAFETY: The current GC payload follows its aligned header; its owner keeps it
                // live here.
                unsafe {
                    *payload = (index % 251) as u8;
                    (*payload_to_header(payload)).marked = index % 2 == 1;
                }
            }
            runtime()
                .sweep_observation
                .region_visits
                .store(0, Ordering::Relaxed);
            runtime()
                .sweep_observation
                .object_visits
                .store(0, Ordering::Relaxed);
            let start = std::time::Instant::now();
            assert_eq!(sweep(), n * (GC_HEADER_SIZE + payload_size));
            let elapsed = start.elapsed();
            assert_eq!(
                runtime()
                    .sweep_observation
                    .region_visits
                    .load(Ordering::Relaxed),
                if large { 2 * n } else { 1 }
            );
            assert_eq!(
                runtime()
                    .sweep_observation
                    .object_visits
                    .load(Ordering::Relaxed),
                2 * n
            );
            let state = runtime().heap.lock().unwrap();
            verify_old_region_metadata(&state).unwrap();
            assert_eq!(state.allocated_bytes, n * (GC_HEADER_SIZE + payload_size));
            assert_eq!(state.old_regions.len(), if large { n } else { 1 });
            if !large {
                assert_eq!(state.old_regions[0].free_spans.len(), n);
            }
            for (index, &payload) in objects.iter().enumerate().filter(|(i, _)| i % 2 == 1) {
                // SAFETY: The test retains this nonempty allocation and accesses a byte within its
                // requested size.
                assert_eq!(unsafe { *payload }, (index % 251) as u8);
            }
            drop(state);
            // The visit counts above are the proof; this line is the
            // separate pause measurement, and it carries the build
            // configuration it was taken in because the two are not
            // comparable across profiles.
            eprintln!(
                "sweep profile={} large={large} dead={n} regions={} objects={} elapsed_ns={}",
                if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                },
                runtime()
                    .sweep_observation
                    .region_visits
                    .load(Ordering::Relaxed),
                runtime()
                    .sweep_observation
                    .object_visits
                    .load(Ordering::Relaxed),
                elapsed.as_nanos()
            );
            // Cleared marks make the next sweep reclaim every survivor.
            assert_eq!(sweep(), n * (GC_HEADER_SIZE + payload_size));
            assert_eq!(willow_gc_old_region_count(), 0);
            assert_eq!(willow_gc_allocated_bytes(), 0);
        }
    }
    reset_gc();
}

#[test]
fn test_gc_sweep_adjacent_gaps_tail_finalizers_and_cards() {
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn count_drop(_: *mut u8) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
    let _guard = isolated_runtime();
    reset_gc();
    set_threshold(usize::MAX);
    DROPS.store(0, Ordering::Relaxed);
    // SAFETY: This fixture reserves the type ID for the payload consumed by this finalizer
    // and initializes each instance before collection.
    unsafe { willow_register_drop(9876, count_drop) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let objects: Vec<_> = (0..8)
        .map(|_| unsafe { willow_alloc_object(9876, 8) })
        .collect();
    {
        let mut state = runtime().heap.lock().unwrap();
        for &payload in &objects {
            state.remembered_set.insert(payload as usize);
            state.dirty_cards.insert(payload as usize / GC_CARD_SIZE);
        }
    }
    for index in [0, 3, 5] {
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe {
            (*payload_to_header(objects[index])).marked = true;
        }
    }
    sweep();
    assert_eq!(DROPS.load(Ordering::Relaxed), 5);
    {
        let state = runtime().heap.lock().unwrap();
        verify_old_region_metadata(&state).unwrap();
        let region = &state.old_regions[0];
        let span = GC_HEADER_SIZE + 8;
        assert_eq!(region.used, 6 * span);
        assert_eq!(region.free_spans.len(), 2);
        assert_eq!(region.free_spans[0].offset, span);
        assert_eq!(region.free_spans[0].size, 2 * span);
        assert_eq!(region.free_spans[1].offset, 4 * span);
        assert_eq!(region.free_spans[1].size, span);
        let expected: HashSet<_> = [0, 3, 5].map(|i| objects[i] as usize).into();
        assert_eq!(state.remembered_set, expected);
        assert_eq!(
            state.dirty_cards,
            expected.iter().map(|p| p / GC_CARD_SIZE).collect()
        );
    }
    assert_eq!(
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(61, (GC_HEADER_SIZE + 16) as i64) },
        objects[1]
    );
    sweep();
    assert_eq!(DROPS.load(Ordering::Relaxed), 8);
    sweep();
    assert_eq!(DROPS.load(Ordering::Relaxed), 8);
    let state = runtime().heap.lock().unwrap();
    assert!(state.old_regions.is_empty());
    assert!(state.remembered_set.is_empty());
    assert!(state.dirty_cards.is_empty());
    assert_eq!(state.allocated_bytes, 0);
    drop(state);
    reset_gc();
}

#[test]
fn test_gc_old_region_metadata_tracks_regular_allocation() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let object = unsafe { willow_alloc_object(61, 24) };
    assert!(!object.is_null());

    let state = runtime().heap.lock().unwrap();
    assert_eq!(state.old_regions.len(), 1);
    let region = &state.old_regions[0];
    assert_eq!(region.kind, RegionKind::Old);
    assert!(region.contains(object as usize));
    assert_eq!(region.capacity, GC_OLD_REGION_SIZE);
    assert_eq!(region.allocations.len(), 1);
    assert_eq!(region.live_bytes, GC_HEADER_SIZE + 24);
    let offset = payload_to_header(object) as usize - region.start();
    assert!(region.mark_bitmap.is_marked(offset));
    drop(state);

    assert_eq!(willow_gc_old_region_count(), 1);
    assert_eq!(
        willow_gc_old_region_reserved_bytes(),
        GC_OLD_REGION_SIZE as i64
    );
    assert_eq!(
        willow_gc_old_region_live_bytes(),
        (GC_HEADER_SIZE + 24) as i64
    );
    reset_gc();
}

#[test]
fn test_gc_old_region_sweep_creates_and_reuses_middle_hole() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let a = unsafe { willow_alloc_object(62, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let dead = unsafe { willow_alloc_object(63, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let c = unsafe { willow_alloc_object(64, 8) };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe {
        *(a as *mut i64) = 10;
        *(c as *mut i64) = 30;
    }
    let mut a_root = a;
    let mut c_root = c;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut a_root);
        willow_push_root(&raw mut c_root);
    }

    willow_gc_collect();
    // A newly reclaimed hole stays quarantined until the next mark epoch.
    willow_gc_collect();

    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(a as *mut i64) }, 10);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(c as *mut i64) }, 30);
    assert_eq!(willow_gc_old_region_count(), 1);
    assert_eq!(
        willow_gc_old_region_fragmentation_bytes(),
        (GC_HEADER_SIZE + 8) as i64
    );
    let reuses = willow_gc_old_region_reuses();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let replacement = unsafe { willow_alloc_object(65, 8) };
    assert_eq!(
        replacement, dead,
        "same-sized allocation should reuse the swept region-local span"
    );
    assert_eq!(willow_gc_old_region_reuses(), reuses + 1);
    assert_eq!(willow_gc_old_region_fragmentation_bytes(), 0);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_empty_old_region_is_released_after_major_sweep() {
    let _guard = isolated_runtime();
    reset_gc();
    let released = willow_gc_old_regions_released();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _garbage = unsafe { willow_alloc_object(66, 8) };
    assert_eq!(willow_gc_old_region_count(), 1);

    willow_gc_collect();

    assert_eq!(willow_gc_old_region_count(), 0);
    assert_eq!(willow_gc_old_region_reserved_bytes(), 0);
    assert_eq!(willow_gc_old_region_live_bytes(), 0);
    assert_eq!(willow_gc_old_regions_released(), released + 1);
    assert_eq!(willow_gc_major_collections(), 1);
    reset_gc();
}

#[test]
fn test_gc_large_object_uses_dedicated_region_and_stays_non_moving() {
    let _guard = isolated_runtime();
    reset_gc();
    let payload_size = GC_LARGE_OBJECT_THRESHOLD;
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let mut large = unsafe { willow_alloc_object(67, payload_size as i64) };
    assert!(!large.is_null());
    // SAFETY: The test retains this nonempty allocation and accesses a byte within its requested
    // size.
    unsafe {
        *large = 0xA5;
        *large.add(payload_size - 1) = 0x5A;
    }
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut large) };

    assert_eq!(willow_gc_large_object_region_count(), 1);
    assert_eq!(willow_gc_old_region_count(), 1);
    let address = large;
    willow_gc_collect();
    assert_eq!(large, address, "major collection must not move old objects");
    // SAFETY: The test retains this nonempty allocation and accesses a byte within its requested
    // size.
    assert_eq!(unsafe { *large }, 0xA5);
    // SAFETY: The test retains this nonempty allocation and accesses a byte within its requested
    // size.
    assert_eq!(unsafe { *large.add(payload_size - 1) }, 0x5A);
    assert_eq!(willow_gc_large_object_region_count(), 1);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_large_object_region_count(), 0);
    assert_eq!(willow_gc_old_region_count(), 0);
    reset_gc();
}

#[test]
fn test_gc_regular_old_allocation_rolls_over_to_multiple_regions() {
    let _guard = isolated_runtime();
    reset_gc();
    let count = GC_OLD_REGION_SIZE / (GC_HEADER_SIZE + 8) + 10;
    let mut roots = Vec::with_capacity(count);
    for value in 0..count as i64 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let object = unsafe { willow_alloc_object(70, 8) };
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe { *(object as *mut i64) = value };
        roots.push(object);
    }
    for root in &mut roots {
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(root) };
    }
    assert!(
        willow_gc_old_region_count() >= 2,
        "regular allocations must roll over at the region bound"
    );
    let first = roots[0];
    let last = roots[count - 1];

    willow_gc_collect();

    assert_eq!(roots[0], first);
    assert_eq!(roots[count - 1], last);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(roots[0] as *mut i64) }, 0);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *(roots[count - 1] as *mut i64) }, count as i64 - 1);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(roots.len() as i32) };
    willow_gc_collect();
    assert_eq!(willow_gc_old_region_count(), 0);
    reset_gc();
}

#[test]
fn test_gc_minor_promotion_target_is_old_region_backed() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 68, 0, 8, 0) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let mut parent = unsafe { willow_gc_alloc_layout(69, 0, 8, 0b1) };
    // SAFETY: The destination describes this reference update. Any asserted header belongs to
    // its live GC payload.
    unsafe {
        willow_gc_write_barrier(
            parent,
            std::ptr::null_mut(),
            young,
            GcStoreDestination::ObjectField as i64,
        )
    };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *(parent as *mut *mut u8) = young };
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut parent) };

    crate::gc::minor_collect_internal();
    assert_eq!(willow_gc_survivor_copies(), 1);
    crate::gc::minor_collect_internal();

    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let promoted = unsafe { *(parent as *mut *mut u8) };
    let state = runtime().heap.lock().unwrap();
    let region = state
        .old_regions
        .iter()
        .find(|region| region.contains(promoted as usize))
        .expect("copied young survivor must be allocated in an old region");
    assert_eq!(region.kind, RegionKind::Old);
    drop(state);
    assert_eq!(willow_gc_remembered_set_size(), 0);

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

#[test]
fn test_gc_alloc_typed_mask_traces_child_pointer_slot() {
    let _guard = isolated_runtime();
    reset_gc();
    let child = willow_alloc(8);
    let parent = willow_alloc_typed(8, 0b1);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *(parent as *mut *mut u8) = child };
    let mut slot = parent;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8) * 2,
        "mask-traced child should survive with rooted parent"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 回収: unreachable objects
// -------------------------------------------------------------------------

#[test]
fn test_gc_collect_frees_unreachable_objects() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 128) };
    let before = willow_gc_allocated_bytes();
    assert!(before > 0);
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "unrooted object should be freed"
    );
    reset_gc();
}

/// collect 後に total_frees が増えること
#[test]
fn test_gc_total_frees_counter_after_collect() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 16) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 16) };
    let before = total_frees();
    willow_gc_collect();
    assert_eq!(
        total_frees(),
        before + 2,
        "two unrooted objects should be freed"
    );
    reset_gc();
}

/// collect を複数回呼んでも壊れない (2回目以降は何も回収しない)
#[test]
fn test_gc_collect_idempotent_on_empty_heap() {
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_collect();
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

/// collect 後に生き残ったオブジェクトの mark bit がリセットされること
/// (リセットされないと次サイクルで全部生存扱いになる)
#[test]
fn test_gc_survivor_mark_bit_cleared_after_collection() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 16) };
    let mut slot: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };

    // 1回目のGC: 生き残る
    willow_gc_collect();
    // mark bit が false に戻っているかヘッダで確認
    let hdr = payload_to_header(ptr);
    assert!(
        // SAFETY: The isolated heap retains the aligned header while the test inspects or updates
        // collector metadata.
        !unsafe { (*hdr).marked },
        "mark bit must be cleared after collection"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// ルート管理
// -------------------------------------------------------------------------

#[test]
fn test_gc_collect_preserves_rooted_objects() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(2, 32) };
    let mut slot: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    assert!(
        willow_gc_allocated_bytes() > 0,
        "rooted object must survive"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "unrooted object freed after pop"
    );
    reset_gc();
}

#[test]
fn test_gc_runtime_root_preserves_object_without_stack_root() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(2, 32) };

    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_add_runtime_root(ptr) };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(32),
        "persistent runtime root must keep object alive"
    );

    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_remove_runtime_root(ptr) };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "object should be collectible after runtime root removal"
    );
    reset_gc();
}

#[test]
fn runtime_root_set_distinct_snapshots_and_balanced_owners() {
    for distinct in [16, 64, 256] {
        let roots = RuntimeRootSet::default();
        let mut objects = vec![0u8; distinct];
        let pointers: Vec<_> = objects.iter_mut().map(|object| object as *mut u8).collect();
        roots.add(std::ptr::null_mut());
        roots.remove(std::ptr::null_mut());
        assert_eq!(roots.len(), 0);
        for &pointer in &pointers {
            for _ in 0..4 {
                roots.add(pointer);
            }
        }
        assert_eq!(roots.len(), distinct);
        let mut snapshot = roots.snapshot();
        snapshot.sort_unstable();
        assert_eq!(snapshot, pointers);
        for remaining_owners in (0..4).rev() {
            for &pointer in &pointers {
                roots.remove(pointer);
            }
            assert_eq!(
                roots.len(),
                if remaining_owners == 0 { 0 } else { distinct }
            );
        }
        assert!(roots.snapshot().is_empty());
        // Removing an absent root must remain a no-op.
        roots.remove(pointers[0]);
        roots.add(pointers[0]);
        roots.clear();
        assert_eq!(roots.len(), 0);
        assert!(roots.snapshot().is_empty());
    }
}

#[test]
fn test_gc_runtime_root_ignores_null_and_ref_counts_retentions() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(2, 32) };

    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_add_runtime_root(std::ptr::null_mut()) };
    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_add_runtime_root(ptr) };
    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_add_runtime_root(ptr) };
    assert_eq!(runtime().runtime_roots.len(), 1);
    assert_eq!(runtime().runtime_roots.snapshot(), vec![ptr]);

    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_remove_runtime_root(std::ptr::null_mut()) };
    assert_eq!(runtime().runtime_roots.len(), 1);
    assert_eq!(runtime().runtime_roots.snapshot(), vec![ptr]);

    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_remove_runtime_root(ptr) };
    assert_eq!(runtime().runtime_roots.len(), 1);
    assert_eq!(runtime().runtime_roots.snapshot(), vec![ptr]);
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(32),
        "one remaining runtime retention must keep the object alive"
    );

    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_remove_runtime_root(ptr) };
    assert_eq!(runtime().runtime_roots.len(), 0);
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[test]
fn test_gc_foreign_thread_collect_skips_live_root_stack_owner() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(2, 32) };
    let ptr_addr = ptr as usize;
    let (rooted_tx, rooted_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let owner_thread = std::thread::spawn(crate::runtime::serving(move || {
        let mut slot = ptr_addr as *mut u8;
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut slot) };
        rooted_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_root() };
    }));

    rooted_rx.recv().unwrap();
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(32),
        "a foreign-thread collection must not scan only its own root stack"
    );

    release_tx.send(()).unwrap();
    owner_thread.join().unwrap();
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

#[cfg(debug_assertions)]
#[test]
fn test_gc_debug_validation_rejects_invalid_runtime_root_pointer() {
    let _guard = isolated_runtime();
    let mut forged = [0u64; 8];
    // Looks like the old static header marker, but was never registered.
    let bytes = forged.as_mut_ptr().cast::<u8>();
    // SAFETY: the marker byte is within the exclusively owned 64-byte fixture.
    unsafe {
        bytes
            .add(willow_abi::gc_header::SHARED_OFFSET as usize)
            .write(willow_abi::gc_header::SHARED_STATIC);
    }
    for address in [
        1usize,
        0x1000,
        usize::MAX & !7,
        bytes as usize + GC_HEADER_SIZE,
    ] {
        reset_gc();
        let tls = tlab_state_for_test();
        // SAFETY: this fixture owns the registered TLAB and initializes no references.
        assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) }.is_null());
        runtime().runtime_roots.add(address as *mut u8);
        let result = std::panic::catch_unwind(collect_internal);
        let err = result.expect_err("invalid runtime root must fail clearly");
        let message = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(message.contains("invalid GC pointer"), "{message}");
        assert!(message.contains("current GC heap"), "{message}");
        reset_gc();
        let result = std::panic::catch_unwind(|| {
            traceable_payload_to_header(
                crate::runtime::current(),
                address as *mut u8,
                "GC root graph",
            )
        });
        assert!(
            result.is_err(),
            "unregistered pointers must fail synchronous graph validation"
        );
    }
    reset_gc();
}

#[test]
fn test_gc_root_push_pop_symmetry() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut slot1: *mut u8 = std::ptr::null_mut();
    let mut slot2: *mut u8 = std::ptr::null_mut();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut slot1);
        willow_push_root(&raw mut slot2);
    }
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 2));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 1));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 0));
    reset_gc();
}

#[test]
fn test_gc_root_depth_mirror_tracks_mutations_and_stack_transfers() {
    let _guard = isolated_runtime();
    reset_gc();
    let check = |expected: usize| {
        crate::generated_context::with_roots(|stack| assert_eq!(stack.borrow().len(), expected));
        assert_eq!(gc_thread_root_depth(), expected);
        assert_eq!(willow_root_depth(), expected as i32);
    };
    check(0);
    let mut slots = [std::ptr::null_mut(); 3];
    for (index, slot) in slots.iter_mut().enumerate() {
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(slot) };
        check(index + 1);
    }
    // A new worker's view must not inherit this worker's three roots.
    std::thread::spawn(crate::runtime::serving(|| {
        assert_eq!(willow_root_depth(), 0);
        assert_eq!(gc_thread_root_depth(), 0);
    }))
    .join()
    .unwrap();
    check(3);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(0) };
    check(3);
    // Slots stay alive and no collection/safepoint occurs while detached.
    // SAFETY: The owning thread parks its live shadow stack at a valid depth and keeps the slots
    // alive until discharge.
    let token = unsafe { park_current_roots(1) };
    check(1);
    // SAFETY: The matching park token still owns these live slots and is resumed by their owner.
    unsafe { resume_parked_roots(token) };
    check(3);
    // SAFETY: The owning thread parks its live shadow stack at a valid depth and keeps the slots
    // alive until discharge.
    let token = unsafe { park_current_roots(0) };
    check(0);
    // SAFETY: The matching park token still owns these live slots and is resumed by their owner.
    unsafe { resume_parked_roots(token) };
    check(3);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    check(2);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
    check(1);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(100) };
    check(0);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    check(0);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slots[0]) };
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(-1) }; // Preserve the existing clamp behavior.
    check(0);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slots[0]) };
    reset_gc();
    check(0);
}

#[test]
fn test_gc_root_depth_mirror_overflow_is_fatal() {
    const CHILD: &str = "WILLOW_ROOT_DEPTH_OVERFLOW_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        crate::generated_context::with_roots(|roots| {
            roots.set_depth_for_test(i32::MAX as usize + 1)
        });
        willow_root_depth();
        panic!("root depth overflow unexpectedly returned");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "gc::tests::test_gc_root_depth_mirror_overflow_is_fatal",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("runtime fatal: generated-code root depth overflow")
    );
}

/// pop_roots(0) はスタックを変えない
#[test]
fn test_gc_pop_roots_zero_is_noop() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut slot: *mut u8 = std::ptr::null_mut();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(0) };
    crate::generated_context::with_roots(|rs| {
        assert_eq!(rs.borrow().len(), 1, "pop_roots(0) must not change stack")
    });
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

/// pop_roots(n > stack size) はアンダーフローしない
#[test]
fn test_gc_pop_roots_excess_clamps_to_zero() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut slot: *mut u8 = std::ptr::null_mut();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // スタックに1つしかないのに100個pop → 0になるだけ、クラッシュしない
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(100) };
    crate::generated_context::with_roots(|rs| {
        assert_eq!(rs.borrow().len(), 0, "stack must clamp to 0")
    });
    reset_gc();
}

/// スロットの値が null のルートがあっても GC はクラッシュしない
#[test]
fn test_gc_null_root_value_does_not_crash() {
    let _guard = isolated_runtime();
    reset_gc();
    // slot は非null だが、slot の指す先 (ポインタ値) が null
    let mut slot: *mut u8 = std::ptr::null_mut();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    // GC はこの null ポインタをスキップするだけ、クラッシュしない
    willow_gc_collect();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

// -------------------------------------------------------------------------
// 複合シナリオ
// -------------------------------------------------------------------------

#[test]
fn test_gc_multiple_allocs_and_collect() {
    let _guard = isolated_runtime();
    reset_gc();
    for _ in 0..9 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 16) };
    }
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let last_ptr = unsafe { willow_alloc_object(1, 16) };
    let mut slot = last_ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };

    willow_gc_collect();

    let expected = (header_size() + 16) as i64;
    assert_eq!(
        willow_gc_allocated_bytes(),
        expected,
        "exactly one object must survive"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

/// 100個確保して1つだけルートを張る → collect後にちょうど1個残る
#[test]
fn test_gc_large_population_single_survivor() {
    let _guard = isolated_runtime();
    reset_gc();
    for _ in 0..99 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let survivor = unsafe { willow_alloc_object(2, 8) };
    let mut slot = survivor;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };

    willow_gc_collect();

    let expected = (header_size() + 8) as i64;
    assert_eq!(
        willow_gc_allocated_bytes(),
        expected,
        "100 objects allocated, only the rooted one should survive"
    );
    assert_eq!(total_frees(), 99, "99 unreachable objects should be freed");
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

/// collect後にまた確保できること (ヒープが壊れていないこと)
#[test]
fn test_gc_reallocation_after_collection() {
    let _guard = isolated_runtime();
    reset_gc();
    // 1回目の確保・回収サイクル
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 32) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);

    // 2回目: 回収後も新規確保できること
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 32) };
    assert!(!ptr.is_null(), "allocation after collection must succeed");
    assert_eq!(willow_gc_allocated_bytes(), (header_size() + 32) as i64);

    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

/// しきい値を超えた確保が自動でGCをトリガーすること
#[test]
fn test_gc_auto_trigger_by_threshold() {
    let _guard = isolated_runtime();
    reset_gc();

    // まず1つ確保してしきい値をそのオブジェクトのサイズより小さく設定
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let obj1 = unsafe { willow_alloc_object(1, 16) };
    assert!(!obj1.is_null());
    let bytes_after_first = willow_gc_allocated_bytes();

    // しきい値を「現在の確保量より小さい値」に設定
    // → 次の willow_alloc_object の冒頭で auto-collect が走る
    set_threshold(1); // 1 バイト → 確実に超えている

    let frees_before = total_frees();

    // obj1 はルートなし → 自動GCで回収されるはず
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let obj2 = unsafe { willow_alloc_object(1, 16) };
    assert!(!obj2.is_null());

    // obj1 (unrooted) が回収されて obj2 だけ残っているはず
    let expected = (header_size() + 16) as i64;
    assert_eq!(
        willow_gc_allocated_bytes(),
        expected,
        "auto-triggered GC should have freed obj1"
    );
    assert!(
        total_frees() > frees_before,
        "auto-triggered GC should have incremented total_frees"
    );
    let _ = bytes_after_first;

    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

/// 複数ルートのうち1つだけ外すと、外したものだけ回収される
#[test]
fn test_gc_partial_roots_partial_collection() {
    let _guard = isolated_runtime();
    reset_gc();

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr_a = unsafe { willow_alloc_object(1, 16) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr_b = unsafe { willow_alloc_object(2, 16) };
    let mut slot_a: *mut u8 = ptr_a;
    let mut slot_b: *mut u8 = ptr_b;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot_a) }; // A をルート
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot_b) }; // B をルート

    // B のルートを外す
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };

    willow_gc_collect();

    // A だけ生き残っているはず
    let expected = (header_size() + 16) as i64;
    assert_eq!(
        willow_gc_allocated_bytes(),
        expected,
        "only A (still rooted) should survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() }; // A のルートを外す
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// 観点1: 大きなペイロード (1MB) の確保が成功する
// =========================================================================
#[test]
fn test_gc_large_payload_alloc_succeeds() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 1024 * 1024) };
    assert!(!ptr.is_null(), "1 MiB payload allocation must succeed");
    reset_gc();
}

// Consecutive allocations must enter the authoritative region index.
#[test]
fn test_gc_consecutive_allocs_update_region_index() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let first = unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let second = unsafe { willow_alloc_object(2, 8) };
    let state = runtime().heap.lock().unwrap();
    let objects: HashSet<_> = old_region_objects(&state)
        .map(|object| object.payload().as_ptr())
        .collect();
    assert_eq!(objects, HashSet::from([first, second]));
    drop(state);
    reset_gc();
}

// 観点3: 確保したペイロード領域に読み書きできる
#[test]
fn test_gc_payload_is_readable_writable() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = (unsafe { willow_alloc_object(1, 8) }) as *mut i64;
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    unsafe {
        *ptr = 0x0DEADBEEF_i64;
        assert_eq!(*ptr, 0x0DEADBEEF_i64);
    }
    reset_gc();
}

// 観点4: 複数の type_id を持つオブジェクトが混在して確保できる
#[test]
fn test_gc_multiple_type_ids_work() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let p1 = unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let p2 = unsafe { willow_alloc_object(2, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let p3 = unsafe { willow_alloc_object(99, 8) };
    assert!(!p1.is_null() && !p2.is_null() && !p3.is_null());
    assert_eq!(
        HeapObject::from_raw(payload_to_header(p1))
            .unwrap()
            .type_id(),
        1
    );
    assert_eq!(
        HeapObject::from_raw(payload_to_header(p2))
            .unwrap()
            .type_id(),
        2
    );
    assert_eq!(
        HeapObject::from_raw(payload_to_header(p3))
            .unwrap()
            .type_id(),
        99
    );
    reset_gc();
}

// 観点5: 確保直後の GcHeader.marked が false
#[test]
fn test_gc_header_marked_false_after_alloc() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    assert!(!unsafe { (*payload_to_header(ptr)).marked });
    reset_gc();
}

// 観点6: 確保直後の GcHeader.type_id が指定値と一致
#[test]
fn test_gc_header_type_id_matches() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(42, 8) };
    assert_eq!(
        HeapObject::from_raw(payload_to_header(ptr))
            .unwrap()
            .trace_metadata()
            .type_id,
        42
    );
    reset_gc();
}

// 観点7: GcHeader.size がヘッダ+ペイロードと一致
#[test]
fn test_gc_header_size_field_matches_total() {
    let _guard = isolated_runtime();
    reset_gc();
    let payload: i64 = 24;
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, payload) };
    let expected = header_size() + payload as usize;
    assert_eq!(
        HeapObject::from_raw(payload_to_header(ptr)).unwrap().size(),
        expected
    );
    reset_gc();
}

// Region membership is authoritative; no linkage word exists.
#[test]
fn test_gc_region_allocations_do_not_publish_heap_links() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let first = unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let second = unsafe { willow_alloc_object(2, 8) };
    assert_ne!(first, second);
    assert_eq!(GC_HEADER_SIZE, 16);
    reset_gc();
}

// =========================================================================
// 観点9: push_root n回でスタックが n 増える
// =========================================================================
#[test]
fn test_gc_push_root_n_times_increases_stack_by_n() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut slots = [std::ptr::null_mut::<u8>(); 5];
    for s in slots.iter_mut() {
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(s as *mut *mut u8) };
    }
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 5));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(5) };
    reset_gc();
}

// 観点10: pop_roots(n) でちょうど n 個減る
#[test]
fn test_gc_pop_roots_n_decreases_by_exactly_n() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut slot = std::ptr::null_mut::<u8>();
    for _ in 0..6 {
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut slot) };
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(4) };
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 2));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
    reset_gc();
}

// 観点11: push→pop→push のスロット再利用
#[test]
fn test_gc_push_pop_push_slot_reuse() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr1 = unsafe { willow_alloc_object(1, 8) };
    let mut slot: *mut u8 = ptr1;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect(); // ptr1 survives
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };

    // 新しいオブジェクトを確保してスロットを再利用
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr2 = unsafe { willow_alloc_object(2, 8) };
    slot = ptr2;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect(); // ptr1 freed, ptr2 survives
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8));

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// 観点12: 同じスロットを2回 push するとスタックに2エントリ入る
#[test]
fn test_gc_same_slot_pushed_twice_creates_two_entries() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut slot = std::ptr::null_mut::<u8>();
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut slot);
        willow_push_root(&raw mut slot);
    }
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 2));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
    reset_gc();
}

// 観点13: 空スタックで pop_root を呼んでもクラッシュしない
#[test]
fn test_gc_pop_root_on_empty_stack_no_crash() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 0));
    reset_gc();
}

// 観点14: 空スタックで pop_roots(n) を呼んでもクラッシュしない
#[test]
fn test_gc_pop_roots_on_empty_stack_no_crash() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(5) };
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 0));
    reset_gc();
}

// 観点15: 4000個近くまで push_root できる
#[test]
fn test_gc_push_root_near_max_capacity() {
    let _guard = isolated_runtime();
    reset_gc();
    const N: usize = 4000;
    let mut slots = vec![std::ptr::null_mut::<u8>(); N];
    for s in slots.iter_mut() {
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(s as *mut *mut u8) };
    }
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), N));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(N as i32) };
    crate::generated_context::with_roots(|rs| assert_eq!(rs.borrow().len(), 0));
    reset_gc();
}

// =========================================================================
// 観点16-17: マークフェーズ
// =========================================================================

// 観点16: 同じオブジェクトを2つのルートが指しても二重マークでクラッシュしない
#[test]
fn test_gc_two_roots_same_object_no_double_mark_crash() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 8) };
    let mut s1: *mut u8 = ptr;
    let mut s2: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut s1);
        willow_push_root(&raw mut s2);
    }
    willow_gc_collect(); // must not crash or double-free
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8),
        "object must survive"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// 観点21-25: スイープフェーズ
// =========================================================================

// 観点21: ヒープ先頭 (heap_head) が unreachable でも正しく回収
#[test]
fn test_gc_sweep_head_object_unreachable() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr_a = unsafe { willow_alloc_object(1, 8) }; // first alloc → becomes tail
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _ptr_b = unsafe { willow_alloc_object(2, 8) }; // second alloc → becomes head (unreachable)
    let mut slot_a: *mut u8 = ptr_a;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot_a) }; // only A rooted
    willow_gc_collect();
    // B (head) freed, A (tail→new head) survives
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8));
    assert_eq!(
        old_region_objects(&runtime().heap.lock().unwrap())
            .map(HeapObject::as_ptr)
            .collect::<Vec<_>>(),
        vec![payload_to_header(ptr_a)]
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// 観点22: ヒープ末尾が unreachable でも正しく回収
#[test]
fn test_gc_sweep_tail_object_unreachable() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _ptr_a = unsafe { willow_alloc_object(1, 8) }; // first → tail (unreachable)
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr_b = unsafe { willow_alloc_object(2, 8) }; // second → head (rooted)
    let mut slot_b: *mut u8 = ptr_b;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot_b) };
    willow_gc_collect();
    // A (tail) freed, B (head) survives
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8));
    assert_eq!(
        old_region_objects(&runtime().heap.lock().unwrap())
            .map(HeapObject::as_ptr)
            .collect::<Vec<_>>(),
        vec![payload_to_header(ptr_b)]
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// 観点23: ヒープ中間のオブジェクトだけ unreachable でも正しく回収
#[test]
fn test_gc_sweep_middle_object_unreachable() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr_a = unsafe { willow_alloc_object(1, 8) }; // tail
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _ptr_b = unsafe { willow_alloc_object(2, 8) }; // middle (unreachable)
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr_c = unsafe { willow_alloc_object(3, 8) }; // head
    let mut sa: *mut u8 = ptr_a;
    let mut sc: *mut u8 = ptr_c;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut sa);
        willow_push_root(&raw mut sc);
    }
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8) * 2,
        "A and C survive, B freed"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// 観点24: sweep後にヒープリストが null で終端される
#[test]
fn test_gc_heap_null_terminated_after_sweep() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 8) };
    let mut slot: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    reset_gc();
}

// 観点25: 全員生き残ったときリンクリストが壊れていない
#[test]
fn test_gc_survivors_remain_indexed_after_sweep() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let pa = unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let pb = unsafe { willow_alloc_object(2, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let pc = unsafe { willow_alloc_object(3, 8) };
    let mut sa: *mut u8 = pa;
    let mut sb: *mut u8 = pb;
    let mut sc: *mut u8 = pc;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe {
        willow_push_root(&raw mut sa);
        willow_push_root(&raw mut sb);
        willow_push_root(&raw mut sc);
    }
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8) * 3);
    let objects: HashSet<_> = old_region_objects(&runtime().heap.lock().unwrap())
        .map(|object| object.payload().as_ptr())
        .collect();
    assert_eq!(objects, HashSet::from([pa, pb, pc]));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(3) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// 観点26-29: allocated_bytes の正確性
// =========================================================================

// 観点26: 確保するたびに正確に (header+payload) ずつ増える
#[test]
fn test_gc_allocated_bytes_grows_precisely_per_alloc() {
    let _guard = isolated_runtime();
    reset_gc();
    let step = obj_size(16);
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 16) };
    assert_eq!(willow_gc_allocated_bytes(), step);
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 16) };
    assert_eq!(willow_gc_allocated_bytes(), step * 2);
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 16) };
    assert_eq!(willow_gc_allocated_bytes(), step * 3);
    reset_gc();
}

// 観点28: partial collect で回収分だけ減り、生存分は保持される
#[test]
fn test_gc_partial_collect_bytes_accurate() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let pa = unsafe { willow_alloc_object(1, 8) }; // freed
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let pb = unsafe { willow_alloc_object(2, 8) }; // survives
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let _pc = unsafe { willow_alloc_object(3, 8) }; // freed
    let mut sb: *mut u8 = pb;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut sb) };
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8) * 3);
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8), "only B survives");
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    let _ = pa;
    reset_gc();
}

// 観点29: 5つルートを張った5個全員の合計バイトが正確
#[test]
fn test_gc_five_roots_five_survivors_bytes() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let mut ptrs: Vec<*mut u8> = (0..5)
        .map(|i| unsafe { willow_alloc_object(i, 8) })
        .collect();
    for p in ptrs.iter_mut() {
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(p as *mut *mut u8) };
    }
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), obj_size(8) * 5);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(5) };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// 観点30-34: threshold / 自動トリガー
// =========================================================================

// 観点30: threshold 未満では auto-collect が走らない
#[test]
fn test_gc_no_auto_trigger_below_threshold() {
    let _guard = isolated_runtime();
    reset_gc();
    set_threshold(usize::MAX);
    let before = total_frees();
    for _ in 0..10 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    assert_eq!(total_frees(), before, "no auto-collect should have run");
    reset_gc();
}

// 観点31: auto-collect 後に threshold が2倍になる
#[test]
fn test_gc_threshold_doubles_after_auto_trigger() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 8) }; // allocated_bytes = header+8
    set_threshold(1); // 現在の allocated_bytes より小さく設定
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 8) }; // 先頭で auto-collect、その後確保
    let new_threshold = runtime().heap.lock().unwrap().threshold_bytes;
    assert!(
        new_threshold >= 2,
        "threshold must have at least doubled from 1"
    );
    reset_gc();
}

// 観点32: auto-collect 後に新規確保が正常にできる
#[test]
fn test_gc_realloc_after_auto_trigger_works() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 16) };
    set_threshold(1);
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 16) };
    assert!(!ptr.is_null());
    assert!(willow_gc_allocated_bytes() > 0);
    reset_gc();
}

// 観点33: threshold=1 でも runtime 確保は TLAB チャンク 1 つ分ごとにだけ
// ポリシーを確認する。先頭の確保と予算を超えた確保で
// auto-collect が走り、確保ごとにヒープロックを取らない。
#[test]
fn test_gc_threshold_one_triggers_collect_once_per_policy_budget() {
    let _guard = isolated_runtime();
    reset_gc();
    set_threshold(1);
    let before = total_frees();
    let collections_before = runtime().heap.lock().unwrap().major_collections;
    let object_bytes = (header_size() + 8) as u64;
    let budgets = 3;
    let count = budgets * GC_TLAB_CHUNK_SIZE as u64 / object_bytes;
    for _ in 0..count {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    let collections = runtime().heap.lock().unwrap().major_collections - collections_before;
    assert!(
        total_frees() > before,
        "auto-collect must fire after the policy budget is spent"
    );
    assert!(
        collections <= budgets + 1,
        "{collections} collections for {count} allocations: policy checked per allocation"
    );
    reset_gc();
}

// 観点34: 100回 auto-collect サイクルを繰り返してもメモリリークなし
#[test]
fn test_gc_100_auto_trigger_cycles_no_leak() {
    let _guard = isolated_runtime();
    reset_gc();
    set_threshold(1);
    for _ in 0..100 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// 観点35-39: ライフサイクル
// =========================================================================

// 観点35: alloc→root→collect(生存)→unroot→collect(回収) の完全1サイクル
#[test]
fn test_gc_full_lifecycle() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 16) };
    let mut slot: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    assert!(
        willow_gc_allocated_bytes() > 0,
        "rooted object must survive"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "unrooted object must be freed"
    );
    reset_gc();
}

// 観点36: rooted のまま collect を 10回繰り返しても毎回生き残る
#[test]
fn test_gc_repeated_collect_rooted_object_survives() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 8) };
    let mut slot: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    for i in 0..10 {
        willow_gc_collect();
        assert!(
            willow_gc_allocated_bytes() > 0,
            "object must survive collection #{i}"
        );
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// 観点37: alloc→collect を 100サイクル繰り返してもリークなし
#[test]
fn test_gc_100_alloc_collect_cycles_no_leak() {
    let _guard = isolated_runtime();
    reset_gc();
    for _ in 0..100 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 16) };
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0);
    }
    reset_gc();
}

// 観点38: collect 後も生き残ったオブジェクトのペイロード値が変化していない
#[test]
fn test_gc_payload_unchanged_after_collection() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = (unsafe { willow_alloc_object(1, 8) }) as *mut i64;
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    unsafe {
        *ptr = 0xCAFEBABE_i64;
    }
    let mut slot: *mut u8 = ptr as *mut u8;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    assert_eq!(
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        unsafe { *ptr },
        0xCAFEBABE_i64,
        "GC must not corrupt payload data"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

// 観点39: unroot 直後の collect でオブジェクトが即座に回収される
#[test]
fn test_gc_collect_immediately_after_unroot() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 8) };
    let mut slot: *mut u8 = ptr;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    willow_gc_collect();
    assert!(willow_gc_allocated_bytes() > 0);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "must be freed immediately after unroot"
    );
    reset_gc();
}

// =========================================================================
// 観点40-42: カウンタの正確性
// =========================================================================

// 観点40: reset 後に total_allocs が 0 から始まる
#[test]
fn test_gc_total_allocs_starts_at_zero_after_reset() {
    let _guard = isolated_runtime();
    reset_gc();
    assert_eq!(total_allocs(), 0);
    reset_gc();
}

// 観点42: partial collect で total_frees が回収個数分だけ増える
#[test]
fn test_gc_partial_collect_total_frees_count() {
    let _guard = isolated_runtime();
    reset_gc();
    for _ in 0..5 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let survivor = unsafe { willow_alloc_object(1, 8) };
    let mut slot: *mut u8 = survivor;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut slot) };
    let before = total_frees();
    willow_gc_collect();
    assert_eq!(
        total_frees(),
        before + 5,
        "exactly 5 unrooted objects freed"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    reset_gc();
}

// =========================================================================
// 観点43-46: エッジケース / 境界値
// =========================================================================

// 観点43: ペイロード 1 バイトの確保が成功する
#[test]
fn test_gc_alloc_payload_size_one() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(1, 1) };
    assert!(!ptr.is_null());
    reset_gc();
}

// 観点44: 奇数ペイロードサイズでも正しく動く
#[test]
fn test_gc_alloc_odd_payload_sizes() {
    let _guard = isolated_runtime();
    reset_gc();
    for &size in &[1i64, 3, 5, 7, 9, 11] {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let ptr = unsafe { willow_alloc_object(1, size) };
        assert!(!ptr.is_null(), "alloc of {size} bytes must succeed");
    }
    reset_gc();
}

// 観点45: 10,000個確保して全部回収される
#[test]
fn test_gc_ten_thousand_allocs_all_freed() {
    let _guard = isolated_runtime();
    reset_gc();
    set_threshold(usize::MAX); // 自動トリガー無効
    for _ in 0..10_000 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    assert!(willow_gc_allocated_bytes() > 0);
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// 観点46: 確保→回収サイクルを 20回繰り返した後にヒープが空
#[test]
fn test_gc_empty_heap_after_many_cycles() {
    let _guard = isolated_runtime();
    reset_gc();
    for _ in 0..20 {
        for _ in 0..10 {
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_alloc_object(1, 8) };
        }
        willow_gc_collect();
        assert_eq!(
            willow_gc_allocated_bytes(),
            0,
            "heap must be empty after each cycle"
        );
    }
    reset_gc();
}

// =========================================================================
// 観点47-48: payload_to_header ヘルパー
// =========================================================================

// 観点47: alloc から返ったポインタを payload_to_header に渡すと元のヘッダが返る
#[test]
fn test_gc_payload_to_header_roundtrip() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let ptr = unsafe { willow_alloc_object(7, 16) };
    let hdr = payload_to_header(ptr);
    assert_eq!(
        HeapObject::from_raw(hdr).unwrap().trace_metadata().type_id,
        7
    );
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    let expected_payload = unsafe { (hdr as *mut u8).add(header_size()) };
    assert_eq!(
        ptr, expected_payload,
        "payload pointer must be header + header_size"
    );
    reset_gc();
}

// 観点48: 2個確保したとき、それぞれ payload_to_header が別のヘッダを返す
#[test]
fn test_gc_payload_to_header_two_objects_distinct() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let p1 = unsafe { willow_alloc_object(1, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let p2 = unsafe { willow_alloc_object(2, 8) };
    let h1 = payload_to_header(p1);
    let h2 = payload_to_header(p2);
    assert_ne!(h1, h2, "two allocations must have distinct headers");
    assert_eq!(
        HeapObject::from_raw(h1).unwrap().trace_metadata().type_id,
        1
    );
    assert_eq!(
        HeapObject::from_raw(h2).unwrap().trace_metadata().type_id,
        2
    );
    reset_gc();
}

// =========================================================================
// 観点49: WILLOW_GC_LOG 環境変数があってもパニックしない
// =========================================================================
#[test]
fn test_gc_log_env_var_does_not_panic() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    unsafe { willow_alloc_object(1, 8) };
    // WILLOW_GC_LOG が設定されていても collect はクラッシュしない
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// 観点50: 複数スレッドからの同時 alloc でパニックしない (Mutex保護の確認)
// =========================================================================
#[test]
fn test_gc_concurrent_alloc_no_panic() {
    let _guard = isolated_runtime();
    reset_gc();

    let handles: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(crate::runtime::serving(|| {
                for _ in 0..100 {
                    // SAFETY: The requested layout describes the initialized words of this
                    // object and its type’s tracing or finalization contract.
                    let _ptr = unsafe { willow_alloc_object(1, 16) };
                }
            }))
        })
        .collect();

    for h in handles {
        h.join().expect("concurrent alloc thread must not panic");
    }

    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// =========================================================================
// TypeInfo / オブジェクトグラフ トレーステスト
// =========================================================================
//
// テスト用 type_id 定数
const TYPE_NODE: u32 = 200; // payload = [child: *mut u8]              (8 bytes)
const TYPE_NODE2: u32 = 201; // payload = [child0: *mut u8, child1: *mut u8] (16 bytes)
const TYPE_LEAF: u32 = 202; // 内部ポインタなし — TraceFn 未登録
const TYPE_CLASS: u32 = 203; // payload = [i64_field: 8, gc_ptr: 8]    (16 bytes)
const TYPE_ARRAY: u32 = 204; // payload = [len: i64, ptr0, ptr1, ...]
const TYPE_MSG: u32 = 210; // enum: [tag: i64, data: i64|*mut u8]    (16 bytes)

// テスト用 trace 関数 (naked unsafe fn → TraceFn として使用)

// Test payloads are immutable while their bounded concurrent snapshots run.
unsafe fn snapshot_test_range(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
    start: usize,
    len: usize,
) -> TraceSliceProgress {
    let end = cursor.saturating_add(limit).min(len);
    for index in cursor..end {
        // SAFETY: The live object's trace layout reserves these aligned pointer slots.
        children.push(unsafe { load_gc_reference(payload.add((start + index) * 8).cast()) });
    }
    if end < len {
        TraceSliceProgress::Continue(end)
    } else {
        TraceSliceProgress::Done
    }
}

unsafe fn slice_node(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> TraceSliceProgress {
    // SAFETY: The live object's trace layout reserves these aligned pointer slots.
    unsafe { snapshot_test_range(payload, cursor, limit, children, 0, 1) }
}

unsafe fn slice_node2(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> TraceSliceProgress {
    // SAFETY: The live object's trace layout reserves these aligned pointer slots.
    unsafe { snapshot_test_range(payload, cursor, limit, children, 0, 2) }
}

unsafe fn slice_class(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> TraceSliceProgress {
    // SAFETY: The live object's trace layout reserves these aligned pointer slots.
    unsafe { snapshot_test_range(payload, cursor, limit, children, 1, 1) }
}

unsafe fn slice_array(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> TraceSliceProgress {
    // SAFETY: The live object's trace layout reserves these aligned pointer slots.
    unsafe {
        snapshot_test_range(
            payload,
            cursor,
            limit,
            children,
            1,
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            *payload.cast::<i64>() as usize,
        )
    }
}

unsafe fn slice_msg(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> TraceSliceProgress {
    // SAFETY: The live object's trace layout reserves these aligned pointer slots.
    unsafe {
        snapshot_test_range(
            payload,
            cursor,
            limit,
            children,
            1,
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            usize::from(*payload.cast::<i64>() == 0),
        )
    }
}

unsafe fn trace_node(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // payload[0..8] = child pointer
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    slots.push(payload.cast::<*mut u8>());
}

unsafe fn trace_node2(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // payload[0..8] = child0, payload[8..16] = child1
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    slots.push(payload.cast::<*mut u8>());
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    slots.push(unsafe { payload.cast::<*mut u8>().add(1) });
}

unsafe fn trace_class(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // payload[0..8] = i64 field (not a pointer), payload[8..16] = gc_ptr
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    slots.push(unsafe { payload.add(8).cast::<*mut u8>() });
}

unsafe fn trace_array(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // payload[0..8] = len: i64, payload[8 + i*8] = ptr_i
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    let len = unsafe { *(payload as *mut i64) } as usize;
    for i in 0..len {
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        slots.push(unsafe { payload.add(8 + i * 8).cast::<*mut u8>() });
    }
}

unsafe fn trace_msg(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // payload[0..8] = tag: i64
    // tag == 0 (Text)  → payload[8..16] is a GC pointer
    // tag == 1 (Number) → payload[8..16] is an i64, must NOT be traced
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    let tag = unsafe { *(payload as *mut i64) };
    if tag == 0 {
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        slots.push(unsafe { payload.add(8).cast::<*mut u8>() });
    }
}

// -------------------------------------------------------------------------
// 観点T1: root → child が生き残る
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_root_child_survives() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_NODE,
            trace_node,
            NativeTraceCapability::SliceConcurrentSafe(slice_node),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let child = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let parent = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(parent as *mut *mut u8) = child;
    }

    let mut root_slot: *mut u8 = parent;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8) * 2,
        "parent and child must both survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T2: root → child → grandchild が生き残る
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_root_child_grandchild_survives() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_NODE,
            trace_node,
            NativeTraceCapability::SliceConcurrentSafe(slice_node),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let grandchild = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let child = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(child as *mut *mut u8) = grandchild;
    }
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let parent = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(parent as *mut *mut u8) = child;
    }

    let mut root_slot: *mut u8 = parent;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8) * 3,
        "parent, child, and grandchild must all survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T3: root なしの cycle は回収される
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_rootless_cycle_collected() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_NODE,
            trace_node,
            NativeTraceCapability::SliceConcurrentSafe(slice_node),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let a = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let b = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(a as *mut *mut u8) = b; // A → B
        *(b as *mut *mut u8) = a; // B → A
    }

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "rootless cycle must be collected"
    );
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T4: root ありの cycle は生き残る
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_rooted_cycle_survives() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_NODE,
            trace_node,
            NativeTraceCapability::SliceConcurrentSafe(slice_node),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let a = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let b = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(a as *mut *mut u8) = b;
        *(b as *mut *mut u8) = a;
    }

    let mut root_slot: *mut u8 = a;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(8) * 2,
        "rooted cycle must survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T5: class の GC フィールドが trace される
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_class_field_traced() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_CLASS,
            trace_class,
            NativeTraceCapability::SliceConcurrentSafe(slice_class),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let field_obj = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // payload: [i64_field: 8, gc_ptr: 8] = 16 bytes
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let instance = unsafe { willow_alloc_object(TYPE_CLASS as i64, 16) };
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    unsafe {
        *(instance as *mut i64) = 42i64;
        *((instance.add(8)) as *mut *mut u8) = field_obj;
    }

    let mut root_slot: *mut u8 = instance;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(16) + obj_size(8),
        "class instance and its GC field must both survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T6: 2子 (TYPE_NODE2) が両方 trace される
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_two_children_traced() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_NODE2,
            trace_node2,
            NativeTraceCapability::SliceConcurrentSafe(slice_node2),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let child0 = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let child1 = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // payload: [child0_ptr: 8, child1_ptr: 8] = 16 bytes
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let parent = unsafe { willow_alloc_object(TYPE_NODE2 as i64, 16) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(parent as *mut *mut u8) = child0;
        *((parent as *mut *mut u8).add(1)) = child1;
    }

    let mut root_slot: *mut u8 = parent;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(16) + obj_size(8) * 2,
        "parent and both children must survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T7: array の全要素が trace される
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_array_elements_traced() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_ARRAY,
            trace_array,
            NativeTraceCapability::SliceConcurrentSafe(slice_array),
        )
    };

    const N: usize = 4;
    // Stable slots keep earlier elements alive during later allocations.
    let mut elems = [std::ptr::null_mut(); N];
    for slot in &mut elems {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        *slot = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(slot) };
    }

    // payload: [len: i64, ptr0, ptr1, ptr2, ptr3] = 8 + 4*8 = 40 bytes
    let array_payload: usize = 8 + N * 8;
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let array = unsafe { willow_alloc_object(TYPE_ARRAY as i64, array_payload as i64) };
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    unsafe {
        *(array as *mut i64) = N as i64;
        for (i, &ep) in elems.iter().enumerate() {
            *((array.add(8 + i * 8)) as *mut *mut u8) = ep;
        }
    }

    // Construction is complete. Remove temporary roots before collecting,
    // so survival proves that the array trace visits every element.
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(N as i32) };
    let mut root_slot: *mut u8 = array;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(array_payload) + obj_size(8) * (N as i64),
        "array and all elements must survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T8: enum Text バリアント — 内部 GC ポインタが trace される
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_enum_text_variant_traced() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_MSG,
            trace_msg,
            NativeTraceCapability::SliceConcurrentSafe(slice_msg),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let text_obj = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // payload: [tag=0: i64, ptr: *mut u8] = 16 bytes
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let msg = unsafe { willow_alloc_object(TYPE_MSG as i64, 16) };
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    unsafe {
        *(msg as *mut i64) = 0i64; // tag = Text
        *((msg.add(8)) as *mut *mut u8) = text_obj;
    }

    let mut root_slot: *mut u8 = msg;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(16) + obj_size(8),
        "Message::Text and its string payload must both survive"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T9: enum Number バリアント — i64 フィールドをポインタとして trace しない
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_enum_number_variant_not_traced() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_MSG,
            trace_msg,
            NativeTraceCapability::SliceConcurrentSafe(slice_msg),
        )
    };

    // payload: [tag=1: i64, data=12345: i64] = 16 bytes
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let msg = unsafe { willow_alloc_object(TYPE_MSG as i64, 16) };
    // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word offsets.
    unsafe {
        *(msg as *mut i64) = 1i64; // tag = Number
        *((msg.add(8)) as *mut i64) = 12345i64; // numeric data, NOT a pointer
    }

    let mut root_slot: *mut u8 = msg;
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root_slot) };

    // GC must not crash treating 12345 as a pointer
    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        obj_size(16),
        "only msg survives; no child was traced"
    );

    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    reset_gc();
}

// -------------------------------------------------------------------------
// 観点T10: root なしの parent+child は両方回収される
// -------------------------------------------------------------------------
#[test]
fn test_gc_typeinfo_unrooted_parent_child_both_collected() {
    let _guard = isolated_runtime();
    reset_gc();
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe {
        willow_register_type_capability(
            TYPE_NODE,
            trace_node,
            NativeTraceCapability::SliceConcurrentSafe(slice_node),
        )
    };

    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let child = unsafe { willow_alloc_object(TYPE_LEAF as i64, 8) };
    // SAFETY: The requested layout describes the initialized words of this object and its
    // type’s tracing or finalization contract.
    let parent = unsafe { willow_alloc_object(TYPE_NODE as i64, 8) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *(parent as *mut *mut u8) = child;
    }

    willow_gc_collect();
    assert_eq!(
        willow_gc_allocated_bytes(),
        0,
        "unrooted parent and child must both be collected"
    );
    reset_gc();
}

#[test]
fn enum_variant_mixed_pair_words_preserve_offsets_and_gc_edges() {
    use willow_abi::SlotKind::{GcRef, InterfacePair, ScalarPair, Word};
    let _guard = isolated_runtime();
    reset_gc();
    for count in [1, 4, 8] {
        let mut slots = Vec::new();
        let mut words = Vec::new();
        let mut expected_refs = Vec::new();
        // Keep child root addresses stable while assembling increasing inputs.
        let mut children = vec![std::ptr::null_mut(); count * 2];
        for (index, child) in children.iter_mut().enumerate() {
            *child = willow_alloc(8);
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            unsafe { child.cast::<i64>().write(100 + index as i64) };
            // SAFETY: The slot storage stays live and stationary through the matching pop,
            // including during collection.
            unsafe { willow_push_root(child) };
        }
        for index in 0..count {
            slots.extend([ScalarPair, InterfacePair, Word, GcRef]);
            words.extend([
                i64::MIN,
                i64::MAX,
                children[index * 2] as i64,
                1234,
                -99,
                children[index * 2 + 1] as i64,
            ]);
            expected_refs.extend([3 + index * 6, 6 + index * 6]);
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(children.len() as i32) };
        let layout = willow_abi::EnumVariantLayout::new(7, &slots);
        let depth = willow_root_depth();
        set_gc_stress_for_test(Some("alloc"));
        // SAFETY: The variant layout selects its initialized word or reference payload,
        // including the traced low word for a pair.
        let mut variant = unsafe { willow_alloc_enum_variant(0, layout, &words) };
        set_gc_stress_for_test(None);
        assert_eq!(willow_root_depth(), depth);
        assert!(!variant.is_null());
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut variant) };
        willow_gc_collect();
        let object = HeapObject::from_raw(payload_to_header(variant)).unwrap();
        let metadata = object.trace_metadata();
        assert_eq!(metadata.payload_size, (1 + count * 6) * 8);
        assert_eq!(
            metadata.gc_ref_mask,
            expected_refs
                .iter()
                .fold(0u64, |mask, bit| mask | (1 << bit))
        );
        let traced = object_reference_slots(object, &HashMap::new());
        assert_eq!(traced.len(), count * 2);
        for (slot, expected_word) in traced.iter().zip(&expected_refs) {
            assert_eq!(*slot as usize - variant as usize, expected_word * 8);
        }
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        unsafe {
            assert_eq!(variant.cast::<i64>().read(), 7);
            for index in 0..count {
                let payload = variant.cast::<i64>().add(1 + index * 6);
                assert_eq!(payload.read(), i64::MIN);
                assert_eq!(payload.add(1).read(), i64::MAX);
                assert_eq!(
                    (payload.add(2).read() as *const i64).read(),
                    100 + (index * 2) as i64
                );
                assert_eq!(payload.add(3).read(), 1234);
                assert_eq!(payload.add(4).read(), -99);
                assert_eq!(
                    (payload.add(5).read() as *const i64).read(),
                    101 + (index * 2) as i64
                );
            }
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
    }
    reset_gc();
}

// root push/pop asks whether the current thread is a
// registered mutator. A thread-local epoch cache answers without the
// coordination lock and must track register, unregister and heap resets.
#[test]
fn registration_cache_tracks_register_unregister_and_reset() {
    let _guard = isolated_runtime();
    reset_gc();
    assert!(!current_thread_is_registered());
    willow_gc_register_mutator();
    assert!(current_thread_is_registered());
    willow_gc_unregister_mutator();
    assert!(!current_thread_is_registered());
    willow_gc_register_mutator();
    assert!(current_thread_is_registered());
    // A reset clears the registry; the cached registration must expire too.
    reset_gc();
    assert!(!current_thread_is_registered());
    assert!(
        !runtime()
            .coord
            .0
            .lock()
            .unwrap()
            .mutators
            .contains_key(&std::thread::current().id())
    );
    willow_gc_register_mutator();
    assert!(current_thread_is_registered());
    willow_gc_unregister_mutator();
    reset_gc();
}

#[test]
fn registration_cache_is_per_thread() {
    let _guard = isolated_runtime();
    reset_gc();
    let (registered, release) = (
        std::sync::Arc::new(std::sync::Barrier::new(2)),
        std::sync::Arc::new(std::sync::Barrier::new(2)),
    );
    let worker = {
        let (registered, release) = (registered.clone(), release.clone());
        std::thread::spawn(crate::runtime::serving(move || {
            willow_gc_register_mutator();
            let seen = current_thread_is_registered();
            registered.wait();
            release.wait();
            willow_gc_unregister_mutator();
            seen
        }))
    };
    registered.wait();
    // Another thread's registration does not register this one.
    assert!(!current_thread_is_registered());
    release.wait();
    assert!(worker.join().unwrap());
    assert!(!current_thread_is_registered());
    reset_gc();
}

#[test]
fn registered_root_pushes_match_the_coordination_registry() {
    // Registered threads keep bypassing the legacy single-owner guard: many
    // pushes and pops leave no root-stack owner behind.
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator();
    let mut roots = vec![std::ptr::null_mut::<u8>(); 64];
    for root in &mut roots {
        *root = willow_alloc(8);
        // SAFETY: The slot storage stays live and stationary through the matching pop,
        // including during collection.
        unsafe { willow_push_root(root) };
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(roots.len() as i32) };
    assert!(current_thread_is_registered());
    willow_gc_unregister_mutator();
    reset_gc();
}

// runtime allocations consult the collection policy (which
// locks the heap) once per TLAB-chunk budget per thread, not per allocation.
#[test]
fn runtime_policy_budget_checks_first_then_once_per_chunk() {
    let _guard = isolated_runtime();
    reset_gc();
    assert!(runtime_policy_check_due(16), "first allocation checks");
    let step = 64;
    let mut checks = 0;
    let rounds = 4 * GC_TLAB_CHUNK_SIZE / step;
    for _ in 0..rounds {
        checks += runtime_policy_check_due(step as u64) as usize;
    }
    assert_eq!(checks, 4);
    // A policy input change re-arms the next check at once.
    willow_gc_set_memory_limit(0);
    assert!(runtime_policy_check_due(1));
    assert!(!runtime_policy_check_due(1));
    // Oversized allocations always check.
    assert!(runtime_policy_check_due(GC_TLAB_CHUNK_SIZE as u64));
    reset_gc();
    assert!(runtime_policy_check_due(1), "reset expires every budget");
}

// a locked policy check that finds nothing to do publishes a
// bounded lock-free headroom; it is zero at a trigger, under any memory cap,
// and after every policy-input change.
#[test]
fn runtime_policy_headroom_is_bounded_and_invalidated() {
    let _guard = isolated_runtime();
    reset_gc();
    willow_alloc(64);
    {
        let mut state = runtime().heap.lock().unwrap();
        state.threshold_bytes = usize::MAX / 2;
        state.pacer_trigger = u64::MAX / 2;
    }
    assert!(!allocation_should_collect_with_sync_in(
        crate::runtime::current(),
        true
    ));
    assert_eq!(
        runtime().headroom.policy.load(Ordering::Acquire),
        POLICY_HEADROOM_CAP
    );
    assert!(consume_policy_headroom(runtime(), POLICY_HEADROOM_CAP - 1));
    assert!(
        !consume_policy_headroom(runtime(), 2),
        "headroom never goes negative"
    );
    assert!(consume_policy_headroom(runtime(), 1));
    {
        let mut state = runtime().heap.lock().unwrap();
        let occupied = memory_inputs(&state).occupied;
        state.pacer_trigger = occupied;
        let expected = if state.pacer.enabled() {
            0
        } else {
            POLICY_HEADROOM_CAP
        };
        assert_eq!(policy_headroom(&state), expected, "at the pacer trigger");
        state.pacer_trigger = u64::MAX / 2;
        state.threshold_bytes = occupied as usize;
        state.last_major_live_bytes = 0;
        assert_eq!(policy_headroom(&state), 0, "at the heap goal");
        state.threshold_bytes = usize::MAX / 2;
        state.memory_limit_bytes = Some(1 << 40);
        assert_eq!(policy_headroom(&state), 0, "under a hard cap");
        state.memory_limit_bytes = None;
    }
    assert!(!allocation_should_collect_with_sync_in(
        crate::runtime::current(),
        true
    ));
    assert!(runtime().headroom.policy.load(Ordering::Acquire) > 0);
    invalidate_runtime_policy_budgets();
    assert_eq!(runtime().headroom.policy.load(Ordering::Acquire), 0);
    reset_gc();
    assert_eq!(runtime().headroom.policy.load(Ordering::Acquire), 0);
}

#[test]
fn runtime_policy_budget_rearms_on_reservation_growth_only_under_hard_cap() {
    let _guard = isolated_runtime();
    reset_gc();
    assert!(runtime_policy_check_due(1));
    {
        let state = runtime().heap.lock().unwrap();
        note_reservation_growth(&state);
    }
    assert!(
        !runtime_policy_check_due(1),
        "no cap: growth is not an input"
    );
    runtime().heap.lock().unwrap().memory_limit_bytes = Some(1 << 30);
    {
        let state = runtime().heap.lock().unwrap();
        note_reservation_growth(&state);
    }
    assert!(
        runtime_policy_check_due(1),
        "capped growth re-arms the check"
    );
    reset_gc();
}

#[test]
fn runtime_policy_budget_is_per_thread() {
    let _guard = isolated_runtime();
    reset_gc();
    assert!(runtime_policy_check_due(1));
    assert!(!runtime_policy_check_due(1));
    // A fresh thread has no budget yet and checks at its first allocation.
    assert!(
        std::thread::spawn(crate::runtime::serving(|| runtime_policy_check_due(1)))
            .join()
            .unwrap()
    );
    assert!(!runtime_policy_check_due(1));
    reset_gc();
}

#[path = "root_handle_tests.rs"]
mod root_handle_tests;

#[path = "foreign_owner_tests.rs"]
mod foreign_owner_tests;

#[test]
fn cumulative_allocation_bytes_survive_collection_and_repeated_reads() {
    let _guard = isolated_runtime();
    for count in [1, 8, 64, 512] {
        reset_gc();
        assert_eq!(willow_gc_total_allocated_bytes(), 0);
        for _ in 0..count {
            assert!(!willow_alloc(8).is_null());
        }
        let expected = count * (GC_HEADER_SIZE + 8) as i64;
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        assert_eq!(willow_gc_allocated_bytes(), expected);
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0);
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        willow_gc_minor_collect();
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        willow_alloc(8);
        assert_eq!(willow_gc_total_allocated_bytes(), expected + obj_size(8));
        println!("cumulative count={count} bytes={expected}");
    }
    reset_gc();
}

#[test]
fn cumulative_allocation_bytes_merge_fast_path_once_and_scale_by_tlabs() {
    let _guard = isolated_runtime();
    for count in [1, 8, 64] {
        reset_gc();
        willow_gc_register_mutator();
        let mut states: Vec<_> = (0..count).map(|_| new_tlab_state()).collect();
        for tls in &mut states {
            // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
            // size and tracing metadata describe the object initialized here.
            unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
            fast_alloc_for_test(tls, GC_HEADER_SIZE + 8);
        }
        runtime().heap.lock().unwrap().tlab_accounting_observation = 0;
        let expected = (count * 2 * (GC_HEADER_SIZE + 8)) as i64;
        for _ in 0..3 {
            assert_eq!(willow_gc_total_allocated_bytes(), expected);
        }
        assert_eq!(
            runtime().heap.lock().unwrap().tlab_accounting_observation,
            3 * count
        );
        assert_eq!(willow_gc_allocated_bytes(), expected);
        willow_gc_unregister_mutator();
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0);
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        println!(
            "cumulative tlabs={count} reads={} bytes={expected}",
            3 * count
        );
        reset_gc();
    }
}

#[test]
fn cumulative_allocation_bytes_clamp_without_wrapping() {
    let _guard = isolated_runtime();
    reset_gc();
    for total in [i64::MAX as u64 - 1, i64::MAX as u64, u64::MAX] {
        runtime().heap.lock().unwrap().total_allocated_bytes = total;
        assert_eq!(
            willow_gc_total_allocated_bytes(),
            total.min(i64::MAX as u64) as i64
        );
    }
    reset_gc();
}

/// young bytes up to the nursery budget belong to minor
/// collections and never shorten the major runway; deferred young growth past
/// the budget and promoted bytes do.
#[test]
fn major_policy_domain_counts_young_bytes_only_past_the_nursery_budget() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut state = runtime().heap.lock().unwrap();
    let old = 4096;
    state.nursery_threshold_bytes = 1 << 20;
    for young in [0, 1, 1 << 19, 1 << 20, (1 << 20) + 1, 1 << 22] {
        state.allocated_bytes = old + young;
        state.young_allocated_bytes = young;
        let expected = old + young.saturating_sub(1 << 20);
        assert_eq!(
            major_policy_managed_bytes(&state),
            expected,
            "young={young}"
        );
        assert_eq!(
            memory_inputs(&state).occupied,
            (expected + external_bytes()) as u64
        );
        // Hard reservation pressure still sees every reserved byte.
        assert_eq!(
            memory_inputs(&state).pressure_bytes,
            (state.old_reserved_bytes + state.tlab_reserved_bytes + external_bytes()) as u64
        );
    }
    // Allocation history: young allocation enters only once promoted.
    state.total_allocated_bytes = 10_000;
    state.young_allocation_clock = 8_000;
    state.promoted_bytes = 300;
    let base = policy_allocated_total(&state);
    assert_eq!(
        base,
        2_300
            + runtime()
                .native_accounting
                .allocated_bytes
                .load(Ordering::Relaxed)
    );
    state.total_allocated_bytes += 5_000;
    state.young_allocation_clock += 5_000;
    assert_eq!(policy_allocated_total(&state), base);
    state.promoted_bytes += 700;
    assert_eq!(policy_allocated_total(&state), base + 700);
    drop(state);
    reset_gc();
}

/// a soft limit budgets every managed byte. However large
/// the nursery grows, young bytes count toward the soft decision, so the heap
/// cannot exceed the limit by a nursery budget. Without a soft limit the same
/// young bytes stay with minor collections.
#[test]
fn soft_memory_limit_counts_young_bytes_at_every_nursery_size() {
    let _guard = isolated_runtime();
    reset_gc();
    let mut state = runtime().heap.lock().unwrap();
    let limit: usize = 8 << 20;
    let old = 1 << 20;
    state.threshold_bytes = usize::MAX / 2;
    state.total_allocated_bytes = 1 << 30;
    for nursery in [1 << 20, 16 << 20, 64 << 20] {
        state.nursery_threshold_bytes = nursery;
        // A full nursery: every young byte is within the nursery budget.
        let young = nursery;
        state.allocated_bytes = old + young;
        state.young_allocated_bytes = young;
        state.soft_memory = memory_control::Controller::default();
        let unlimited = memory_inputs(&state);
        assert_eq!(
            unlimited.occupied,
            (major_policy_managed_bytes(&state) + external_bytes()) as u64
        );
        assert!(
            !state.soft_memory.decide(unlimited).collect,
            "nursery={nursery}"
        );
        state.soft_memory.set_limit(limit as u64);
        let input = memory_inputs(&state);
        assert_eq!(
            input.occupied,
            (state.allocated_bytes + external_bytes()) as u64
        );
        let decision = state.soft_memory.decide(input);
        assert!(decision.goal <= limit as u64);
        // Old bytes alone sit far below the limit; a nursery past the soft
        // trigger requests a collection.
        assert!(((old + external_bytes()) as u64) < decision.trigger);
        assert_eq!(
            decision.collect,
            input.occupied >= decision.trigger,
            "nursery={nursery}"
        );
        assert_eq!(decision.collect, nursery > 1 << 20, "nursery={nursery}");
    }
    drop(state);
    reset_gc();
}

/// chunk storage is prepared outside the heap lock; a refill
/// the reservation refuses keeps it for a retry, and installation takes it.
#[test]
fn tlab_chunk_storage_is_kept_when_refused_and_taken_when_installed() {
    let _guard = isolated_runtime();
    reset_gc();
    let tls = new_tlab_state();
    let owner = tls.as_ptr() as usize;
    let mut storage = tlab::ChunkStorage::allocate(&RuntimeStorageAllocator::default());
    assert!(storage.is_some());
    let mut state = runtime().heap.lock().unwrap();
    // SAFETY: The mutator owns this initialized block at a stable address through retirement
    // and removal from this runtime.
    unsafe { tlab::register_tlab_state(&mut state, owner) };
    let chunks = state.tlab_chunks.len();
    for limit in [1, 64 * 1024, GC_TLAB_CHUNK_SIZE - 1] {
        state.memory_limit_bytes = Some(limit);
        assert!(
            tlab::install_tlab_chunk(crate::runtime::current(), &mut state, owner, &mut storage)
                .is_none()
        );
        assert_eq!(state.tlab_reserved_bytes, 0);
    }
    assert!(storage.is_some(), "a refused refill keeps its storage");
    assert_eq!(state.tlab_chunks.len(), chunks);
    state.memory_limit_bytes = Some(GC_TLAB_CHUNK_SIZE);
    let base = tlab::install_tlab_chunk(crate::runtime::current(), &mut state, owner, &mut storage);
    assert!(base.is_some());
    assert!(storage.is_none(), "installation takes the storage");
    assert_eq!(state.tlab_chunks.len(), chunks + 1);
    assert_eq!(state.tlab_chunks.last().unwrap().base, base.unwrap());
    // Nothing left to install: no chunk without storage.
    assert!(
        tlab::install_tlab_chunk(crate::runtime::current(), &mut state, owner, &mut storage)
            .is_none()
    );
    assert_eq!(state.tlab_chunks.len(), chunks + 1);
    let footprint = crate::gc_telemetry::footprint::Counters::new();
    let other = crate::gc_telemetry::footprint::Counters::new();
    tlab::retire_tlab_locked_in(&footprint, &mut state, owner);
    assert_eq!(footprint.snapshot(), (0, GC_TLAB_CHUNK_SIZE as u64));
    assert_eq!(other.snapshot(), (0, 0));
    tlab::retire_tlab_locked_in(&footprint, &mut state, owner);
    assert_eq!(footprint.snapshot(), (0, GC_TLAB_CHUNK_SIZE as u64));
    drop(state);
    reset_gc();
    // An uninstalled value releases its storage on drop.
    drop(tlab::ChunkStorage::allocate(
        &RuntimeStorageAllocator::default(),
    ));
}

// Keep several inactive/partially filled owners while one owner repeatedly
// refills: accounting must neither visit the idle owners nor accumulate lag
// across the hot owner's retired chunks.
#[test]
fn refill_accounting_constant_visits_and_bounded_lag() {
    let _guard = isolated_runtime();
    let bytes = GC_HEADER_SIZE + 8;
    for count in [1, 4, 16, 64] {
        reset_gc();
        willow_gc_register_mutator();
        {
            let mut state = runtime().heap.lock().unwrap();
            state.threshold_bytes = usize::MAX;
            state.nursery_threshold_bytes = usize::MAX;
            state.pacer.set_enabled_for_test(false);
        }
        let mut states: Vec<_> = (0..count).map(|_| new_tlab_state()).collect();
        for tls in &mut states {
            // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
            // size and tracing metadata describe the object initialized here.
            assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null());
            fast_alloc_for_test(tls, bytes);
        }
        let mut expected = (2 * count * bytes) as u64;
        runtime().heap.lock().unwrap().tlab_accounting_observation = 0;
        for round in 1..=8 {
            // Both fragmented tails and full chunks exercise retirement.
            let tls = &mut states[0];
            if round % 2 == 0 {
                while tls.limit.load(Ordering::Acquire) - tls.cursor.load(Ordering::Acquire)
                    >= bytes
                {
                    fast_alloc_for_test(tls, bytes);
                    expected += bytes as u64;
                }
            }
            // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
            // size and tracing metadata describe the object initialized here.
            assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null());
            expected += bytes as u64;
            assert_eq!(
                runtime().heap.lock().unwrap().tlab_accounting_observation,
                round
            );
            let state = runtime().heap.lock().unwrap();
            let lag = expected - state.total_allocated_bytes;
            assert_eq!(lag, ((count - 1) * bytes) as u64);
            assert!(lag <= ((count - 1) * GC_TLAB_CHUNK_SIZE) as u64);
            assert_eq!(state.young_allocation_clock, state.total_allocated_bytes);
        }
        println!(
            "refill accounting T={count} refills=8 record_visits=8 lag={}",
            (count - 1) * bytes
        );
        // A later full sync and unregister must not double charge any delta.
        assert_eq!(willow_gc_total_allocated_bytes() as u64, expected);
        assert_eq!(willow_gc_total_allocated_bytes() as u64, expected);
        willow_gc_unregister_mutator();
        assert_eq!(willow_gc_total_allocated_bytes() as u64, expected);
        reset_gc();
    }
}

#[test]
fn refill_accounting_triggers_without_registry_rescan() {
    let _guard = isolated_runtime();
    reset_gc();
    willow_gc_register_mutator();
    let tls = new_tlab_state();
    let bytes = GC_HEADER_SIZE + 8;
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null());
    fast_alloc_for_test(&tls, bytes);
    {
        let mut state = runtime().heap.lock().unwrap();
        state.nursery_threshold_bytes = 2 * bytes;
        assert!(!minor_allocation_due(&state));
        sync_tlab_record_bytes(&mut state, tls.as_ptr() as usize);
        assert!(minor_allocation_due(&state));
    }
    runtime().heap.lock().unwrap().tlab_accounting_observation = 0;
    assert!(allocation_should_minor_collect_in(crate::runtime::current()));
    // Queued-minor retries consume the same monotonic published clock.
    {
        let mut state = runtime().heap.lock().unwrap();
        state.minor_deferral_start_bytes = Some(state.young_allocation_clock);
        state.minor_retry_bytes = state.young_allocation_clock + 1;
    }
    assert!(!allocation_should_minor_collect_in(
        crate::runtime::current()
    ));
    {
        let mut state = runtime().heap.lock().unwrap();
        state.minor_retry_bytes = state.young_allocation_clock;
    }
    assert!(allocation_should_minor_collect_in(crate::runtime::current()));
    for paced in [false, true] {
        let mut state = runtime().heap.lock().unwrap();
        state.nursery_threshold_bytes = 0;
        state.threshold_bytes = 1;
        state.pacer_trigger = 1;
        state.pacer.set_enabled_for_test(paced);
        drop(state);
        assert!(allocation_should_collect_with_sync_in(
            crate::runtime::current(),
            false
        ));
    }
    assert_eq!(
        runtime().heap.lock().unwrap().tlab_accounting_observation,
        0
    );
    willow_gc_unregister_mutator();
    reset_gc();
}

#[test]
fn inline_slot_enumeration_preserves_payload_bounds_and_existing_slots() {
    let _guard = isolated_runtime();
    for words in [0usize, 1, 2, 63, 64, 65, 128] {
        for mask in [0u64, 1, 1 << 63, u64::MAX, 0xaaaaaaaaaaaaaaaa] {
            reset_gc();
            let payload = willow_alloc_typed((words * GC_STORAGE_WORD_BYTES) as i64, mask);
            let object = HeapObject::from_raw(payload_to_header(payload)).unwrap();
            let actual_words = object.trace_metadata().payload_size / GC_STORAGE_WORD_BYTES;
            let mut slots = vec![std::ptr::null_mut()];
            append_object_reference_slots(object, &HashMap::new(), &mut slots);
            let expected: Vec<_> = (0..actual_words.min(64))
                .filter(|&bit| mask & (1u64 << bit) != 0)
                // SAFETY: The fixture allocates these fields in word-aligned GC storage at
                // whole-word offsets.
                .map(|bit| unsafe { payload.add(bit * GC_STORAGE_WORD_BYTES).cast() })
                .collect();
            assert!(slots[0].is_null());
            assert_eq!(
                &slots[1..],
                expected.as_slice(),
                "words={words} mask={mask:x}"
            );
        }
    }
    reset_gc();
}

// Exercise both index publication paths independently of a pooled runtime's policy.
fn with_verifier_allocation_policies(mut check: impl FnMut(bool)) {
    struct RestorePolicy(bool);
    impl Drop for RestorePolicy {
        fn drop(&mut self) {
            runtime().old_lab_policy.store(self.0, Ordering::Release);
        }
    }
    let _restore = RestorePolicy(runtime().old_lab_policy.load(Ordering::Acquire));
    for buffered in [false, true] {
        reset_gc();
        runtime().old_lab_policy.store(buffered, Ordering::Release);
        check(buffered);
    }
    reset_gc();
}

#[test]
fn barrier_verifier_preserves_both_membership_flag_implications() {
    let _guard = isolated_runtime();
    with_verifier_allocation_policies(|buffered| {
        for remembered in [false, true] {
            for flagged in [false, true] {
                for carded in [false, true] {
                    reset_gc();
                    // SAFETY: The requested layout describes the initialized words of this object
                    // and its type’s tracing or finalization contract.
                    let owner = unsafe { willow_gc_alloc_layout(52, 0, 8, 0) };
                    let object = HeapObject::from_raw(payload_to_header(owner)).unwrap();
                    let mut state = runtime().heap.lock().unwrap();
                    // The stopped verifier consumes indexed old objects. Publish the
                    // buffered owner as the minor collector does before verification.
                    old_lab::flush_all(&mut state);
                    assert_eq!(object.generation(), GC_GENERATION_OLD);
                    assert_eq!(
                        state
                            .old_regions
                            .iter()
                            .map(|r| r.allocations.len())
                            .sum::<usize>(),
                        1
                    );
                    if remembered {
                        if carded {
                            state.remembered_set.insert_card(owner as usize, 0);
                        } else {
                            state.remembered_set.insert(owner as usize);
                        }
                    }
                    object.set_remembered(flagged);
                    let result = verify_remembered_set(&state, &HashMap::new());
                    assert_eq!(
                        result.is_ok(),
                        flagged == (remembered && !carded),
                        "buffered={buffered} remembered={remembered} flagged={flagged} carded={carded}"
                    );
                }
            }
        }
    });
}

#[test]
fn verifier_trace_cache_tracks_type_changes_and_registry_lifetime() {
    unsafe fn first(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        slots.push(payload.cast());
    }
    unsafe fn second(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        slots.push(unsafe { payload.add(GC_STORAGE_WORD_BYTES).cast() });
    }
    let _guard = isolated_runtime();
    for target in 0..3 {
        reset_gc();
        let tls = new_tlab_state();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 51, 0, 8, 0) };
        let owners = [
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_alloc_object(71, 16) },
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_alloc_object(72, 16) },
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_alloc_object(71, 16) },
        ];
        let slot = if target == 1 {
            GC_STORAGE_WORD_BYTES
        } else {
            0
        };
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe {
            owners[target].add(slot).cast::<*mut u8>().write(young);
        }
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_locked(&mut state);
        let mut registry: HashMap<u32, TraceFn> = HashMap::new();
        assert!(verify_remembered_set(&state, &registry).is_ok());
        registry.insert(71, first);
        registry.insert(72, second);
        assert!(
            verify_remembered_set(&state, &registry)
                .unwrap_err()
                .contains("without a remembered-set entry")
        );
        remember_owner(&mut state, owners[target] as usize);
        assert!(verify_remembered_set(&state, &registry).is_ok());
        drop(state);
    }
    reset_gc();
}

#[test]
fn barrier_verifier_visits_dense_sparse_and_fragmented_objects_once() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn trace(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        slots.push(payload.cast());
    }
    let _guard = isolated_runtime();
    for count in [16usize, 1024, 4096] {
        for payload_bytes in [8, 4096] {
            reset_gc();
            runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
            let objects: Vec<_> = (0..count)
                // SAFETY: The requested layout describes the initialized words of this object
                // and its type’s tracing or finalization contract.
                .map(|_| unsafe { willow_alloc_object(91, payload_bytes) })
                .collect();
            let mut registry: HashMap<u32, TraceFn> = HashMap::new();
            registry.insert(91, trace);
            let mut state = runtime().heap.lock().unwrap();
            retire_all_tlabs_locked(&mut state);
            for fragmented in [false, true] {
                if fragmented {
                    for region in &mut state.old_regions {
                        let offsets: Vec<_> =
                            region.allocations.keys().copied().step_by(2).collect();
                        for offset in offsets {
                            let object =
                                // SAFETY: Allocation metadata identifies a header-aligned object
                                // start within this live region or chunk.
                                HeapObject::from_raw(unsafe { region.base.add(offset) }.cast())
                                    .unwrap();
                            region.release_object(object);
                        }
                    }
                }
                let expected: usize = state.old_regions.iter().map(|r| r.allocations.len()).sum();
                CALLS.store(0, Ordering::Relaxed);
                assert!(verify_remembered_set(&state, &registry).is_ok());
                assert_eq!(CALLS.load(Ordering::Relaxed), expected);
                let bitmap_words: usize = state
                    .old_regions
                    .iter()
                    .filter(|r| r.mark_bitmap.bits.word_count() <= r.allocations.len())
                    .map(|r| r.mark_bitmap.bits.word_count())
                    .sum();
                assert!(bitmap_words <= expected);
                eprintln!(
                    "verifier count={count} payload={payload_bytes} fragmented={fragmented} objects={expected} trace_calls={expected} bitmap_words={bitmap_words}"
                );
            }
            drop(state);
            std::hint::black_box(objects);
        }
    }
    reset_gc();
}

#[test]
fn barrier_verifier_checks_active_and_retired_zero_payload_boundaries() {
    let _guard = isolated_runtime();
    with_verifier_allocation_policies(|buffered| {
        for bytes in [0, 8, 128] {
            for retired in [false, true] {
                reset_gc();
                let tls = new_tlab_state();
                // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
                // size and tracing metadata describe the object initialized here.
                let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 51, 0, bytes, 0) };
                // SAFETY: The requested layout describes the initialized words of this object and
                // its type’s tracing or finalization contract.
                let owner = unsafe { willow_gc_alloc_layout(52, 0, 8, 1) };
                // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the
                // accessed words.
                unsafe { owner.cast::<*mut u8>().write(child) };
                let mut state = runtime().heap.lock().unwrap();
                // Publish only old objects here: the active-young branch must
                // still exercise the live TLAB cursor, including a zero-size payload.
                old_lab::flush_all(&mut state);
                assert_eq!(
                    state
                        .old_regions
                        .iter()
                        .map(|r| r.allocations.len())
                        .sum::<usize>(),
                    1
                );
                if retired {
                    retire_all_tlabs_locked(&mut state);
                }
                assert_eq!(
                    tlab_payload_generation(&state, child as usize),
                    Some(GC_GENERATION_YOUNG),
                    "buffered={buffered} bytes={bytes} retired={retired}"
                );
                assert!(
                    verify_remembered_set(&state, &HashMap::new())
                        .expect_err(&format!(
                            "buffered={buffered} bytes={bytes} retired={retired}"
                        ))
                        .contains("without a remembered-set entry"),
                    "buffered={buffered} bytes={bytes} retired={retired}"
                );
                remember_owner(&mut state, owner as usize);
                assert!(verify_remembered_set(&state, &HashMap::new()).is_ok());
            }
        }
    });
}

#[test]
fn verifier_layout_cache_distinguishes_masks_with_the_same_type() {
    let _guard = isolated_runtime();
    for target in 0..3 {
        reset_gc();
        let tls = new_tlab_state();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 51, 0, 8, 0) };
        let objects = [
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_gc_alloc_layout(90, 1, 16, 1) },
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_gc_alloc_layout(90, 2, 16, 2) },
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_gc_alloc_layout(90, 1, 16, 1) },
        ];
        let offset = if target == 1 {
            GC_STORAGE_WORD_BYTES
        } else {
            0
        };
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        unsafe { objects[target].add(offset).cast::<*mut u8>().write(child) };
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_locked(&mut state);
        assert!(
            verify_remembered_set(&state, &HashMap::new())
                .unwrap_err()
                .contains("without a remembered-set entry")
        );
        remember_owner(&mut state, objects[target] as usize);
        assert!(verify_remembered_set(&state, &HashMap::new()).is_ok());
    }
    reset_gc();
}

#[test]
fn barrier_verifier_checks_all_streams_after_single_slot_fast_path() {
    unsafe fn native_slot(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        slots.push(unsafe { payload.add(2 * GC_STORAGE_WORD_BYTES).cast() });
    }
    static BITMAP: [u64; 3] = [2, 0b10, 0b10];
    let _guard = isolated_runtime();
    for mode in 0..4 {
        reset_gc();
        let tls = new_tlab_state();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 51, 0, 8, 0) };
        // Exercise ordinary singleton objects in the same stopped traversal.
        for _ in 0..16 {
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_gc_alloc_layout(90, 1, 16, 1) };
        }
        let (owner, slot) = if mode == 1 || mode == 2 {
            let bytes = 66 * GC_STORAGE_WORD_BYTES;
            let id = willow_abi::gc_bitmap_layout_id(
                bytes as i64,
                17,
                willow_abi::gc_bitmap_fingerprint(&BITMAP[1..]),
            );
            (
                // SAFETY: The immutable count-prefixed tracing bitmap covers the requested
                // payload and outlives its GC users.
                unsafe { willow_gc_alloc_bitmap(id as i64, bytes as i64, BITMAP.as_ptr()) },
                if mode == 1 { 1 } else { 65 },
            )
        } else {
            (
                // SAFETY: The requested layout describes the initialized words of this object
                // and its type’s tracing or finalization contract.
                unsafe { willow_gc_alloc_layout(1, 92, 24, 1) },
                if mode == 0 { 0 } else { 2 },
            )
        };
        // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
        // offsets.
        unsafe {
            owner
                .add(slot * GC_STORAGE_WORD_BYTES)
                .cast::<*mut u8>()
                .write(child)
        };
        let mut registry: HashMap<u32, TraceFn> = HashMap::new();
        if mode == 3 {
            registry.insert(92, native_slot);
        }
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_locked(&mut state);
        assert!(
            verify_remembered_set(&state, &registry)
                .expect_err(&format!("mode={mode}"))
                .contains("without a remembered-set entry"),
            "mode={mode}"
        );
        remember_owner(&mut state, owner as usize);
        assert!(
            verify_remembered_set(&state, &registry).is_ok(),
            "mode={mode}"
        );
    }
    reset_gc();
}

#[test]
fn private_allocation_headrooms_consume_and_invalidate_independently() {
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let handles: Vec<_> = [16usize, 64]
            .into_iter()
            .map(|stride| {
                let barrier = &barrier;
                scope.spawn(crate::runtime::serving(move || {
                    let owner = GcRuntime::default();
                    let room = &owner.headroom;
                    room.policy.store(stride as u64, Ordering::Release);
                    barrier.wait();
                    assert!(!consume_policy_headroom(&owner, stride as u64 + 1));
                    assert_eq!(room.policy.load(Ordering::Acquire), stride as u64);
                    assert!(consume_policy_headroom(&owner, stride as u64 - 1));
                    barrier.wait();
                    assert_eq!(room.policy.load(Ordering::Acquire), 1);
                    assert!(consume_policy_headroom(&owner, 1));
                    assert!(!consume_policy_headroom(&owner, 1));
                    assert!(consume_policy_headroom(&owner, 0));
                    barrier.wait();
                    assert_eq!(room.policy.load(Ordering::Acquire), 0);
                    room.external.store(stride * 8, Ordering::Release);
                    room.policy.store((stride * 4) as u64, Ordering::Release);
                    for round in 1..=8 {
                        room.consume(stride);
                        barrier.wait();
                        assert_eq!(room.external.load(Ordering::Acquire), stride * (8 - round));
                        assert_eq!(
                            room.policy.load(Ordering::Acquire),
                            (stride * 4).saturating_sub(stride * round) as u64
                        );
                        barrier.wait();
                    }
                    room.external.store(stride, Ordering::Release);
                    room.policy.store(stride as u64, Ordering::Release);
                    barrier.wait();
                    if stride == 16 {
                        room.invalidate();
                    }
                    barrier.wait();
                    let expected = if stride == 16 { 0 } else { stride };
                    assert_eq!(room.external.load(Ordering::Acquire), expected);
                    assert_eq!(room.policy.load(Ordering::Acquire), expected as u64);
                }))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

#[test]
fn policy_budgets_distinguish_owners_and_invalidate_only_the_selected_epoch() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    assert!(runtime_policy_check_due_in(&first, 1));
    assert!(!runtime_policy_check_due_in(&first, 1));
    assert!(runtime_policy_check_due_in(&second, 1));
    assert!(!runtime_policy_check_due_in(&second, 1));
    invalidate_runtime_policy_budgets_in(&first);
    assert!(!runtime_policy_check_due_in(&second, 1));
    assert!(runtime_policy_check_due_in(&first, 1));
    assert!(!runtime_policy_check_due_in(&first, 1));
    invalidate_runtime_policy_budgets_in(&first);
    assert!(runtime_policy_check_due_in(&first, 1));
    assert!(!runtime_policy_check_due_in(
        &first,
        GC_TLAB_CHUNK_SIZE as u64 - 1
    ));
    assert!(runtime_policy_check_due_in(&first, 1));
    let old_identity = first.policy_identity;
    drop(first);
    let replacement = GcRuntime::default();
    assert_ne!(replacement.policy_identity, old_identity);
    assert!(runtime_policy_check_due_in(&replacement, 1));
}

#[test]
fn cached_mark_cycles_distinguish_equal_generations_and_owner_removal() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    let make_cycle = || {
        Arc::new(ConcurrentCycle::new(
            std::iter::empty(),
            Default::default(),
            Default::default(),
            0,
        ))
    };
    let first_cycle = make_cycle();
    let second_cycle = make_cycle();
    marking::set_concurrent_cycle_in(
        &first,
        &mut first.heap.lock().unwrap(),
        Some(first_cycle.clone()),
    );
    marking::set_concurrent_cycle_in(
        &second,
        &mut second.heap.lock().unwrap(),
        Some(second_cycle.clone()),
    );
    for _ in 0..16 {
        let (a, cycle) = marking::cached_cycle_in(&first).unwrap();
        assert!(Arc::ptr_eq(&cycle, &first_cycle));
        let (b, cycle) = marking::cached_cycle_in(&second).unwrap();
        assert_eq!(a, b);
        assert!(Arc::ptr_eq(&cycle, &second_cycle));
    }
    marking::set_concurrent_cycle_in(&first, &mut first.heap.lock().unwrap(), None);
    assert!(marking::cached_cycle_in(&first).is_none());
    assert!(Arc::ptr_eq(
        &marking::cached_cycle_in(&second).unwrap().1,
        &second_cycle
    ));
    marking::set_concurrent_cycle_in(&second, &mut second.heap.lock().unwrap(), None);
    assert!(marking::cached_cycle_in(&second).is_none());
}

#[test]
fn private_mark_phases_are_independent_and_default_preserves_abi_address() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    assert!(std::ptr::eq(
        crate::runtime::process_default().mark_phase(),
        &GC_MARK_PHASE
    ));
    assert!(!std::ptr::eq(first.mark_phase(), &GC_MARK_PHASE));
    for phase in [1, 2, 0] {
        first.mark_phase().store(phase, Ordering::Release);
        assert_eq!(first.mark_phase().load(Ordering::Acquire), phase);
        assert_eq!(second.mark_phase().load(Ordering::Acquire), 0);
    }
}

#[cfg(debug_assertions)]
#[test]
fn checked_payload_validation_uses_only_the_selected_private_heap() {
    let first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let allocate = |owner: &crate::runtime::Runtime| {
        // SAFETY: This fixture selects the payload size and tracing layout for its object and
        // initializes any native fields before collection.
        unsafe {
            allocate_old_region_object_locked(&mut owner.gc.heap.lock().unwrap(), 0, 0, 8, 0, true)
        }
        .unwrap()
        .payload()
        .as_ptr() as usize
    };
    let first_payload = allocate(&first);
    let second_payload = allocate(&second);
    std::thread::scope(|scope| {
        for (owner, payload) in [(&first, first_payload), (&second, second_payload)] {
            scope.spawn(crate::runtime::serving(move || {
                assert_eq!(
                    checked_payload_to_header(owner, payload as *mut u8, "private heap validation"),
                    payload_to_header(payload as *mut u8),
                );
            }));
        }
    });
    for (owner, foreign) in [(&first, second_payload), (&second, first_payload)] {
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                checked_payload_to_header(owner, foreign as *mut u8, "foreign heap validation");
            }))
            .is_err()
        );
        assert!(
            owner.gc.heap.lock().is_ok(),
            "validation must release heap before panic"
        );
    }
}

fn runtime_policy_check_due(bytes: u64) -> bool {
    runtime_policy_check_due_in(runtime(), bytes)
}

#[test]
fn rootless_park_publishes_nothing_and_restores_relocation_state() {
    let _guard = isolated_runtime();
    reset_gc();
    let before = parked_root_counts_for_test();
    for relocatable in [false, true] {
        let scope = relocatable.then(super::safepoint::RelocationSafeScope::enter);
        // SAFETY: No shadow roots are live above depth 0 on this thread.
        let token = unsafe { park_current_roots(0) };
        assert_eq!(parked_root_counts_for_test(), before, "no entry published");
        assert!(
            !super::safepoint::relocation_safe(),
            "scheduler side is runtime code"
        );
        crate::gc::minor_collect_internal();
        // SAFETY: The token belongs to this park and no slots depend on it.
        unsafe { resume_parked_roots(token) };
        assert_eq!(super::safepoint::relocation_safe(), relocatable);
        drop(scope);
    }
    for relocatable in [false, true] {
        let scope = relocatable.then(super::safepoint::RelocationSafeScope::enter);
        // SAFETY: No shadow roots are live above depth 0 on this thread.
        let token = unsafe { park_current_roots(0) };
        // SAFETY: Discarding a rootless park releases nothing any frame uses.
        unsafe { discard_parked_roots(token) };
        assert_eq!(parked_root_counts_for_test(), before);
        drop(scope);
    }
    reset_gc();
}

#[test]
fn static_data_membership_requires_an_exact_registered_start() {
    let bytes = [0u64; 16];
    let starts = [1u8 << 6, 0];
    let base = bytes.as_ptr() as usize;
    let data = StaticData {
        base,
        length: std::mem::size_of_val(&bytes),
        starts: starts.as_ptr() as usize,
    };
    assert!(data.contains(base + 48));
    for address in [
        0,
        0x1000,
        usize::MAX,
        base - 8,
        base,
        base + 16,
        base + 47,
        base + 49,
        base + 56,
        base + 128,
    ] {
        assert!(
            !data.contains(address),
            "unexpected admitted address {address:#x}"
        );
    }
}
