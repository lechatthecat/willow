//! Automatic collection eligibility and bounded small-graph marking.
use super::*;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn automatic_collection_inline_preserves_idle_roots() {
    let _guard = isolated_runtime();
    for peers in [0, 1, 8, 32] {
        // SAFETY: All peers from the preceding case joined and no roots remain.
        unsafe { reset_internal_for_test() };
        let caller = MutatorRegistration::new();
        let mut workers = Vec::new();
        for index in 0..peers {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let worker = std::thread::spawn(crate::runtime::serving(move || {
                let _mutator = MutatorRegistration::new();
                // SAFETY: A scalar word has no reference fields and is initialized below.
                let mut root = unsafe { willow_alloc_object(0, 8) };
                // SAFETY: This aligned allocation and stable root slot remain owned until pop.
                unsafe {
                    root.cast::<usize>().write(index);
                    willow_push_root(&raw mut root);
                }
                // SAFETY: The thread touches only native channels until it resumes.
                let idle = unsafe { IdleMutator::enter() };
                ready_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                drop(idle);
                // SAFETY: The registered root retained this initialized word across collection.
                unsafe {
                    assert_eq!(root.cast::<usize>().read(), index);
                    willow_pop_roots(1);
                }
            }));
            ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            workers.push((resume_tx, worker));
        }
        let before = runtime().heap.lock().unwrap().major_collections;
        // A large unrooted object bypasses the nursery and must be reclaimed by this call.
        let _garbage = willow_alloc(128 * 1024);
        automatic_collect(false);
        assert!(runtime().coordinator.lock().unwrap().is_none());
        let state = runtime().heap.lock().unwrap();
        assert!(state.major_collections > before);
        assert_eq!(state.allocated_bytes, peers * (GC_HEADER_SIZE + 8));
        drop(state);
        let jobs = crate::runtime::current()
            .telemetry
            .workers
            .snapshot()
            .completed_jobs;
        // A descheduled collector may reach its deadline before draining this
        // tiny graph. In that case one marker dispatch is still permitted.
        assert!(jobs <= *crate::runtime::current().marker_count as u64);
        eprintln!("idle peers={peers}: marker jobs={jobs}, retained scalar roots={peers}");
        for (resume, worker) in workers {
            resume.send(()).unwrap();
            worker.join().unwrap();
        }
        drop(caller);
        collect_internal();
        assert_eq!(willow_gc_allocated_bytes(), 0);
    }
    // SAFETY: All peer threads joined and all managed roots were removed.
    unsafe { reset_internal_for_test() };
}

#[test]
fn automatic_collection_unregistered_caller_reclaims_before_returning() {
    let _guard = isolated_runtime();
    // SAFETY: This test exclusively owns the runtime and has no retained objects.
    unsafe { reset_internal_for_test() };
    let _garbage = willow_alloc(128 * 1024);
    automatic_collect(false);
    assert_eq!(willow_gc_allocated_bytes(), 0);
    assert!(runtime().coordinator.lock().unwrap().is_none());
    // SAFETY: The unrooted allocation was reclaimed and no threads were started.
    unsafe { reset_internal_for_test() };
}

#[test]
fn automatic_inline_eligibility_tracks_registration_replacement_and_reset() {
    let _guard = isolated_runtime();
    // SAFETY: Exclusive runtime; no managed instances survive the reset.
    unsafe { reset_internal_for_test() };
    assert!(automatic_inline_eligible(crate::runtime::current()));
    crate::array::ensure_trace_registered();
    assert!(automatic_inline_eligible(crate::runtime::current()));
    const TYPE: u32 = willow_abi::runtime_type_ids::ARRAY_REF_TYPE_ID;
    unsafe fn empty_trace(_: *mut u8, _: &mut Vec<*mut *mut u8>) {}
    unsafe fn empty_slice(
        _: *mut u8,
        _: usize,
        _: usize,
        _: &mut Vec<*mut u8>,
    ) -> TraceSliceProgress {
        TraceSliceProgress::Done
    }
    unsafe fn empty_drop(_: *mut u8) {}
    // SAFETY: There are no objects or active epochs of the replaced type.
    unsafe {
        willow_register_type_capability(
            TYPE,
            empty_trace,
            NativeTraceCapability::SliceConcurrentSafe(empty_slice),
        );
    }
    assert!(!automatic_inline_eligible(crate::runtime::current()));
    // SAFETY: There are no instances requiring these hooks.
    unsafe { willow_unregister_type(TYPE) };
    assert!(automatic_inline_eligible(crate::runtime::current()));
    // SAFETY: No instances exist, and the callback accepts any empty payload.
    unsafe { willow_register_drop(TYPE, empty_drop) };
    assert!(!automatic_inline_eligible(crate::runtime::current()));
    // SAFETY: No objects or threads remain; reset invalidates all registrations.
    unsafe { reset_internal_for_test() };
    assert!(automatic_inline_eligible(crate::runtime::current()));
    crate::array::ensure_trace_registered();
    assert!(automatic_inline_eligible(crate::runtime::current()));
    // SAFETY: The isolated runtime has no objects or active collection.
    unsafe { reset_internal_for_test() };
}

#[test]
fn automatic_inline_rechecks_callbacks_registered_before_handshake() {
    let _guard = isolated_runtime();
    // SAFETY: Exclusive runtime and no surviving objects.
    unsafe { reset_internal_for_test() };
    let caller = MutatorRegistration::new();
    unsafe fn unused_trace(_: *mut u8, _: &mut Vec<*mut *mut u8>) {
        panic!("no instance of this type exists");
    }
    fn install_hook() {
        // SAFETY: Reserved fixture type with no instances; registration precedes publication.
        unsafe { willow_register_type(0xFAAF, unused_trace) };
    }
    assert!(automatic_inline_eligible(crate::runtime::current()));
    let hook = runtime().wait_observation.initial_hook(install_hook);
    let _garbage = willow_alloc(128 * 1024);
    automatic_collect(false);
    drop(hook);
    assert!(runtime().coordinator.lock().unwrap().is_some());
    finish_background_request();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    assert!(runtime().heap.lock().unwrap().major_collections >= 1);
    drop(caller);
    // SAFETY: Coordinator joined, caller unregistered, garbage reclaimed.
    unsafe { reset_internal_for_test() };
}

#[test]
fn automatic_collection_keeps_background_path_with_an_active_peer() {
    let _guard = isolated_runtime();
    // SAFETY: Exclusive runtime and no surviving objects.
    unsafe { reset_internal_for_test() };
    let caller = MutatorRegistration::new();
    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let peer_running = running.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let peer = std::thread::spawn(crate::runtime::serving(move || {
        let _registration = MutatorRegistration::new();
        ready_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while peer_running.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "peer was never released"
            );
            safepoint::safepoint_in(crate::runtime::current());
            std::thread::yield_now();
        }
    }));
    ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(!automatic_inline_eligible(crate::runtime::current()));
    let _garbage = willow_alloc(128 * 1024);
    automatic_collect(false);
    assert!(runtime().coordinator.lock().unwrap().is_some());
    finish_background_request();
    running.store(false, Ordering::Release);
    peer.join().unwrap();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    drop(caller);
    // SAFETY: All service/peer threads joined and no managed roots remain.
    unsafe { reset_internal_for_test() };
}

#[test]
fn exhausted_mark_runway_waits_for_completion_even_when_queue_is_empty() {
    let _guard = isolated_runtime();
    for closing in [false, true] {
        // SAFETY: The preceding synthetic cycle and its only mutator finished.
        unsafe { reset_internal_for_test() };
        let mut cycle =
            ConcurrentCycle::new(std::iter::empty(), IdSet::default(), IdMap::default(), 0);
        cycle.assist_pacing = Some(assist::Pacing::new(1, 0));
        cycle.closing.store(closing, Ordering::Release);
        let cycle = Arc::new(cycle);
        marking::set_concurrent_cycle(&mut runtime().heap.lock().unwrap(), Some(cycle.clone()));
        runtime().mark_phase().store(1, Ordering::Release);
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_returned = returned.clone();
        let before = runtime()
            .wait_observation
            .mark_budget_waits
            .load(Ordering::Acquire);
        let worker = std::thread::spawn(crate::runtime::serving(move || {
            let _registration = MutatorRegistration::new();
            marking::assist_concurrent_mark_in(crate::runtime::current(), 1);
            worker_returned.store(true, Ordering::Release);
        }));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while runtime()
            .wait_observation
            .mark_budget_waits
            .load(Ordering::Acquire)
            == before
            && !returned.load(Ordering::Acquire)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "mutator never reached mark budget wait"
            );
            std::thread::yield_now();
        }
        let returned_before_completion = returned.load(Ordering::Acquire);
        runtime().mark_phase().store(0, Ordering::Release);
        worker.join().unwrap();
        assert!(
            !returned_before_completion,
            "empty work queue bypassed exhausted credit"
        );
        assert!(
            runtime()
                .wait_observation
                .mark_budget_waits
                .load(Ordering::Acquire)
                > before
        );
        marking::set_concurrent_cycle(&mut runtime().heap.lock().unwrap(), None);
        assert_eq!(cycle.queue.end_epoch(), 0);
    }
    // SAFETY: Synthetic cycles completed and all mutators joined.
    unsafe { reset_internal_for_test() };
}

fn finish_background_request() {
    let receipt = coordinator::request_tracked().expect("registered caller");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !receipt.is_complete() {
        assert!(
            std::time::Instant::now() < deadline,
            "background collection never completed"
        );
        safepoint::safepoint_in(crate::runtime::current());
        std::thread::yield_now();
    }
    coordinator::shutdown();
}
