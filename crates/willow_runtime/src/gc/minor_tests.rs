//! Deterministic tracing-work checks for the minor-collector extraction.

use super::{MinorCollector, MinorRoots, PinSource, verify_no_pin_enabled};

#[test]
fn minor_registry_active_collection_retains_trace_during_registration() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static OLD_TRACES: AtomicUsize = AtomicUsize::new(0);
    static NEW_TRACES: AtomicUsize = AtomicUsize::new(0);
    unsafe fn old_trace(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        OLD_TRACES.fetch_add(1, Ordering::Relaxed);
        slots.push(payload.cast());
    }
    unsafe fn new_trace(_: *mut u8, _: &mut Vec<*mut *mut u8>) {
        NEW_TRACES.fetch_add(1, Ordering::Relaxed);
    }
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    OLD_TRACES.store(0, Ordering::Relaxed);
    NEW_TRACES.store(0, Ordering::Relaxed);
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe { crate::gc::willow_register_type(123_456, old_trace) };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut root = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 123_456, 8, 0) };
    assert!(!child.is_null() && !root.is_null());
    // SAFETY: root owns one initialized pointer slot, exposed by old_trace.
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *root.cast::<*mut u8>() = child };
    let registry = minor_registry_snapshot();
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = Default::default();
    let collector = MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
    std::thread::spawn(crate::runtime::serving(|| {
        // SAFETY: The fixture controls every instance of this ID and installs the matching
        // stopped tracer and synchronized snapshot capability, if present.
        unsafe { crate::gc::willow_register_type(123_456, new_trace) }
    }))
    .join()
    .unwrap();
    let (_, work) = collector.run(
        MinorRoots {
            slots: vec![&raw mut root],
            values: Vec::new(),
        },
        Default::default(),
    );
    assert_eq!(OLD_TRACES.load(Ordering::Relaxed), 1);
    assert_eq!(NEW_TRACES.load(Ordering::Relaxed), 0);
    assert_eq!(work.marked_bytes, (2 * (GC_HEADER_SIZE + 8)) as u64);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn minor_registry_active_collection_retains_drop_during_registration() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static OLD_DROPS: AtomicUsize = AtomicUsize::new(0);
    static NEW_DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn old_drop(_: *mut u8) {
        OLD_DROPS.fetch_add(1, Ordering::Relaxed);
    }
    unsafe fn new_drop(_: *mut u8) {
        NEW_DROPS.fetch_add(1, Ordering::Relaxed);
    }
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    OLD_DROPS.store(0, Ordering::Relaxed);
    NEW_DROPS.store(0, Ordering::Relaxed);
    // SAFETY: This fixture reserves the type ID for the payload consumed by this finalizer
    // and initializes each instance before collection.
    unsafe { crate::gc::willow_register_drop(123_456, old_drop) };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 123_456, 8, 0) }.is_null());
    let registry = minor_registry_snapshot();
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = Default::default();
    let collector = MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
    // Deterministically pause the collection after capture while a mutator
    // replaces the callback. Its finalization must still use the old snapshot.
    std::thread::spawn(crate::runtime::serving(|| {
        // SAFETY: This fixture reserves the type ID for the payload consumed by this
        // finalizer and initializes each instance before collection.
        unsafe { crate::gc::willow_register_drop(123_456, new_drop) }
    }))
    .join()
    .unwrap();
    collector.run(MinorRoots::default(), Default::default());
    assert_eq!(OLD_DROPS.load(Ordering::Relaxed), 1);
    assert_eq!(NEW_DROPS.load(Ordering::Relaxed), 0);
    assert!(std::ptr::fn_addr_eq(
        minor_registry_snapshot().drops[&123_456],
        new_drop as crate::gc::DropFn
    ));
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn scoped_lease_policy_visits_scale_with_roots_plus_loans() {
    use crate::gc::*;
    for leases in [1, 16, 256, 4096] {
        for fanout in [1, 8] {
            let mut roots = MinorRoots::default();
            for index in 1..=leases {
                // Policy never dereferences these opaque addresses: every
                // unsafe alias is covered by an explicit loan before the
                // young-generation query. Large spacing models fragmentation.
                let value = (index * 32768) as *mut u8;
                roots.values.extend(std::iter::repeat_n(
                    (value, PinSource::RuntimeCodeStack),
                    fanout,
                ));
                roots.values.push((value, PinSource::ScopedLoan));
            }
            let mut state = GcState::default();
            assert!(!super::should_defer_minor(&mut state, &roots, false));
            let visits = state.minor_observation.policy_visits.get();
            assert_eq!(visits, 2 * roots.values.len());
            eprintln!(
                "leases={leases} aliases={} policy_visits={visits}",
                leases * fanout
            );
        }
    }
}
use crate::gc::{
    GC_HEADER_SIZE, isolated_runtime, minor_registry_snapshot, reset_internal,
    retire_all_tlabs_unindexed, runtime, tlab_state_for_test, type_registry,
    verify_old_region_metadata, willow_gc_alloc_slow,
};

#[test]
fn minor_tracing_work_scales_with_graph_and_roots() {
    let _guard = isolated_runtime();
    for shape in ["chain", "fanout", "shared", "duplicate_roots"] {
        for n in [32usize, 128, 512, 1024] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
            let tls = tlab_state_for_test();
            let mut nodes = Vec::with_capacity(n);
            for _ in 0..n {
                // SAFETY: The fixture owns the stable TLAB through unregistration. The
                // requested size and tracing metadata describe the object initialized here.
                let node = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 16, 0b11) };
                assert!(!node.is_null());
                nodes.push(node);
                // Explicit slow-path calls retire the previous chunk. Mix
                // unreachable chunks with survivors to exercise swap_remove
                // cleanup while the root's sparse chunk remains pinned.
                // SAFETY: The fixture owns the stable TLAB through unregistration. The
                // requested size and tracing metadata describe the object initialized here.
                assert!(!unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 16, 0) }.is_null());
            }
            for (i, &node) in nodes.iter().enumerate() {
                let children = match shape {
                    "fanout" => [2 * i + 1, 2 * i + 2],
                    "shared" => [i + 1, i + 1],
                    _ => [i + 1, n],
                };
                for (slot, child) in children.into_iter().enumerate() {
                    // SAFETY: each live fixture payload owns two pointer slots;
                    // all graph construction precedes the sole collection.
                    unsafe {
                        // SAFETY: The GC allocator word-aligns this payload and the fixture
                        // reserves the accessed words.
                        *node.cast::<*mut u8>().add(slot) =
                            nodes.get(child).copied().unwrap_or(std::ptr::null_mut());
                    }
                }
            }

            let root_count = if shape == "duplicate_roots" { n } else { 1 };
            let registry = minor_registry_snapshot();
            let mut state = runtime().heap.lock().unwrap();
            retire_all_tlabs_unindexed(&mut state);
            let mut stop = crate::gc_telemetry::stops::StopWorkV2::default();
            let (_, work) =
                MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop)
                    .run(
                        MinorRoots {
                            slots: Vec::new(),
                            values: vec![(nodes[0], PinSource::RuntimeCodeStack); root_count],
                        },
                        Default::default(),
                    );
            // Existing production telemetry counts objects and reference slots,
            // not elapsed time. Duplicate edges/roots must not rescan objects.
            assert_eq!(work.marked_bytes, (n * (GC_HEADER_SIZE + 16)) as u64);
            assert_eq!(work.scanned_bytes, (2 * n * size_of::<usize>()) as u64);
            assert_eq!(
                work.root_scan_bytes,
                (root_count * size_of::<usize>()) as u64
            );
            // Debug indexes every reachable source and poisons moved ones.
            // Release indexes only swept chunks: the value-root chunk is
            // retained in place; evacuated sources are released whole.
            // Dead chunks and new survivor destinations need no header walk.
            let swept = if super::moved_sources_poisoned(&crate::runtime::current().diagnostics) {
                n
            } else {
                1
            };
            assert_eq!(
                stop.metadata_objects,
                if cfg!(debug_assertions) {
                    (n + swept) as u64
                } else {
                    (2 * swept) as u64
                }
            );
            assert_eq!(state.promoted_objects, 1);
            assert_eq!(state.survivor_stats.survivor_copies, (n - 1) as u64);
            assert_eq!(state.moved_objects, (n - 1) as u64);
            assert_eq!(state.total_frees, n as u64);
            verify_old_region_metadata(&state).unwrap();
            eprintln!(
                "minor shape={shape} n={n} roots={root_count} metadata={} marked_bytes={} scanned_bytes={} promoted={} moved={} freed={}",
                stop.metadata_objects,
                work.marked_bytes,
                work.scanned_bytes,
                state.promoted_objects,
                state.moved_objects,
                state.total_frees,
            );
            drop(state);
            let second = collect(vec![nodes[0]; root_count]);
            let state = runtime().heap.lock().unwrap();
            assert_eq!(second.marked_bytes, (n * (GC_HEADER_SIZE + 16)) as u64);
            assert_eq!(state.survivor_stats.tenured_objects, (n - 1) as u64);
            assert_eq!(state.promoted_objects, n as u64);
            assert_eq!(state.moved_objects, (2 * (n - 1)) as u64);
            assert_eq!(state.young_allocated_bytes, 0);
            assert!(state.remembered_set.is_empty());
            eprintln!(
                "tenure shape={shape} n={n} marked_bytes={} scanned_bytes={} copies={} tenured={} moved={}",
                second.marked_bytes,
                second.scanned_bytes,
                state.survivor_stats.survivor_copies,
                state.survivor_stats.tenured_objects,
                state.moved_objects
            );
            drop(state);
            // Reset while the registered TLS storage is still alive.
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
        }
    }
}

fn collect(roots: Vec<*mut u8>) -> crate::gc_telemetry::MarkWork {
    let registry = minor_registry_snapshot();
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let remembered = state.remembered_set.take();
    state.dirty_cards.clear();
    let (_, work) = MinorCollector::new(
        crate::runtime::current(),
        &mut state,
        registry,
        &mut Default::default(),
    )
    .run(
        MinorRoots {
            slots: Vec::new(),
            values: roots
                .into_iter()
                .map(|root| (root, PinSource::RuntimeCodeStack))
                .collect(),
        },
        remembered,
    );
    verify_old_region_metadata(&state).unwrap();
    crate::gc::verify_remembered_set(&state, &type_registry().lock().unwrap()).unwrap();
    work
}

#[test]
fn survivor_remembered_edge_tenures_without_root_or_mutator_store() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    let owner = willow_alloc_typed(8, 1);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe {
        *owner.cast::<*mut u8>() = child;
        *child.cast::<u64>() = 42;
    }
    collect(vec![owner]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let survivor = unsafe { *owner.cast::<*mut u8>() };
    assert_ne!(child, survivor);
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    assert_eq!(unsafe { (*payload_to_header(survivor)).age }, 1);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(survivor)).generation },
        GC_GENERATION_YOUNG
    );
    assert_eq!(willow_gc_survivor_copies(), 1);
    assert_eq!(willow_gc_promoted_objects(), 0);
    assert_eq!(willow_gc_remembered_set_size(), 1);
    assert_eq!(willow_gc_dirty_card_count(), 1);
    // No root and no new barrier: only the remembered owner keeps child alive.
    collect(vec![]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let tenured = unsafe { *owner.cast::<*mut u8>() };
    assert_ne!(survivor, tenured);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *tenured.cast::<u64>() }, 42);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(tenured)).generation },
        GC_GENERATION_OLD
    );
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    assert_eq!(unsafe { (*payload_to_header(tenured)).age }, 0);
    assert_eq!(willow_gc_tenured_objects(), 1);
    assert_eq!(willow_gc_promoted_objects(), 1);
    assert_eq!(willow_gc_moved_objects(), 2);
    assert_eq!(willow_gc_survivor_space_reserved(), 0);
    assert_eq!(willow_gc_remembered_set_size(), 0);
    assert_eq!(willow_gc_dirty_card_count(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn survivor_dies_young_and_drop_hook_runs_exactly_once() {
    use crate::gc::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn drop_child(_: *mut u8) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    DROPS.store(0, Ordering::Relaxed);
    // SAFETY: This fixture reserves the type ID for the payload consumed by this finalizer
    // and initializes each instance before collection.
    unsafe { willow_register_drop(98761, drop_child) };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 98761, 8, 0) };
    let owner = willow_alloc_typed(8, 1);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *owner.cast::<*mut u8>() = child;
    }
    collect(vec![owner]);
    assert_eq!(DROPS.load(Ordering::Relaxed), 0);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *owner.cast::<*mut u8>() = std::ptr::null_mut();
    }
    collect(vec![]);
    collect(vec![]);
    assert_eq!(DROPS.load(Ordering::Relaxed), 1);
    assert_eq!(willow_gc_promoted_objects(), 0);
    assert_eq!(willow_gc_survivor_space_live(), 0);
    assert_eq!(runtime().heap.lock().unwrap().young_allocated_bytes, 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn survivor_direct_root_and_budget_fallback_promote_in_place() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for limit in [false, true] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
        let owner = willow_alloc_typed(8, 1);
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe {
            *owner.cast::<*mut u8>() = child;
        }
        if limit {
            let mut state = runtime().heap.lock().unwrap();
            state.memory_limit_bytes = Some(state.tlab_reserved_bytes + state.old_reserved_bytes);
        }
        collect(vec![owner]);
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        let survivor = unsafe { *owner.cast::<*mut u8>() };
        if limit {
            assert_eq!(survivor, child);
            assert_eq!(willow_gc_survivor_copies(), 0);
            let state = runtime().heap.lock().unwrap();
            assert_eq!(
                state.survivor_stats.pin_reasons[PinSource::MemoryBudget as usize],
                1
            );
            assert_eq!(
                state.survivor_stats.active_pin_bytes,
                (GC_HEADER_SIZE + 8) as u64
            );
            assert!(
                state.tlab_reserved_bytes + state.old_reserved_bytes
                    <= state.memory_limit_bytes.unwrap()
            );
        } else {
            collect(vec![survivor]);
            // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the
            // accessed words.
            assert_eq!(unsafe { *owner.cast::<*mut u8>() }, survivor);
        }
        assert_eq!(
            // SAFETY: The current GC payload follows its aligned header; its owner keeps it live
            // here.
            unsafe { (*payload_to_header(survivor)).generation },
            GC_GENERATION_OLD
        );
        assert_eq!(
            runtime().root_tlabs.generation(survivor as usize),
            Some(GC_GENERATION_OLD)
        );
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_add_runtime_root(survivor) };
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(survivor) };
        assert_eq!(willow_gc_pinned_promotions(), 1);
        assert_eq!(willow_gc_tenured_objects(), 0);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn major_collection_traces_and_reclaims_survivor_storage() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    let mut owner = willow_alloc_typed(8, 1);
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    unsafe {
        *owner.cast::<*mut u8>() = child;
        *child.cast::<u64>() = 73;
    }
    collect(vec![owner]);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut owner) };
    willow_gc_collect();
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let survivor = unsafe { *owner.cast::<*mut u8>() };
    // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
    assert_eq!(unsafe { *survivor.cast::<u64>() }, 73);
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    assert_eq!(unsafe { (*payload_to_header(survivor)).age }, 1);
    assert!(willow_gc_survivor_space_live() > 0);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    assert_eq!(willow_gc_survivor_space_reserved(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn minor_metadata_skips_pinned_chunks_across_repeated_collections() {
    use crate::gc::{RegionKind, willow_alloc_typed};
    let _guard = isolated_runtime();
    for n in [32usize, 128, 512] {
        for young in [0usize, 4] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
            let tls = tlab_state_for_test();
            let roots = (0..n)
                // SAFETY: The fixture owns the stable TLAB through unregistration. The
                // requested size and tracing metadata describe the object initialized here.
                .map(|_| unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) })
                .collect();
            collect(roots);
            // An old owner keeps a fixed young population alive through copying
            // and tenuring. Pinned chunks themselves are deliberately unrooted:
            // only a major collection may reclaim them.
            let owner = willow_alloc_typed((young * size_of::<usize>()) as i64, (1 << young) - 1);
            for cycle in 0..6 {
                if cycle % 2 == 0 {
                    for slot in 0..young {
                        // Interleave dead source chunks to exercise swap removal
                        // and address-index remapping around retained chunks.
                        assert!(
                            // SAFETY: The fixture owns the stable TLAB through unregistration.
                            // The requested size and tracing metadata describe the object
                            // initialized here.
                            !unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) }.is_null()
                        );
                        // SAFETY: The fixture owns the stable TLAB through unregistration.
                        // The requested size and tracing metadata describe the object
                        // initialized here.
                        let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
                        // SAFETY: The GC allocator word-aligns this payload and the fixture
                        // reserves the accessed words.
                        unsafe { *owner.cast::<*mut u8>().add(slot) = child };
                    }
                }
                let mut state = runtime().heap.lock().unwrap();
                retire_all_tlabs_unindexed(&mut state);
                let remembered = state.remembered_set.take();
                state.dirty_cards.clear();
                let mut stop = crate::gc_telemetry::stops::StopWorkV2::default();
                let roots = if young == 0 { vec![] } else { vec![owner] };
                let (_, work) = MinorCollector::new(
                    crate::runtime::current(),
                    &mut state,
                    Default::default(),
                    &mut stop,
                )
                .run(
                    MinorRoots {
                        slots: Vec::new(),
                        values: roots
                            .into_iter()
                            .map(|root| (root, PinSource::RuntimeCodeStack))
                            .collect(),
                    },
                    remembered,
                );
                // New child chunks require an index only for poisoning;
                // existing survivor sources already have their full index.
                // Release discards fully evacuated sources without a walk.
                let swept = if super::moved_sources_poisoned(&crate::runtime::current().diagnostics)
                {
                    young
                } else {
                    0
                };
                let expected = if cycle % 2 == 0 { 2 * swept } else { swept };
                assert_eq!(stop.metadata_objects, expected as u64);
                if young == 0 {
                    assert_eq!(work.marked_bytes, 0);
                }
                assert_eq!(
                    state
                        .tlab_chunks
                        .iter()
                        .filter(|c| c.kind == RegionKind::Pinned)
                        .count(),
                    n
                );
                for (index, chunk) in state.tlab_chunks.iter().enumerate() {
                    assert_eq!(state.tlab_addresses.exact(chunk.base as usize), Some(index));
                }
                assert_eq!(
                    state.survivor_stats.survivor_space_live,
                    if cycle % 2 == 0 {
                        (young * (GC_HEADER_SIZE + 8)) as u64
                    } else {
                        0
                    }
                );
                verify_old_region_metadata(&state).unwrap();
                eprintln!(
                    "pinned-metadata n={n} young={young} cycle={cycle} chunks={} metadata={}",
                    state.tlab_chunks.len(),
                    stop.metadata_objects
                );
            }
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
        }
    }
}

#[test]
fn tenured_parent_remembers_younger_cycle_and_shared_child() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let parent = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 16, 0b11) };
    let owner = willow_alloc_typed(8, 1);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *owner.cast::<*mut u8>() = parent;
    }
    collect(vec![owner]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let parent = unsafe { *owner.cast::<*mut u8>() };
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 1) };
    // A cycle with two equivalent edges, and two different age cohorts.
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *parent.cast::<*mut u8>() = child;
        *parent.cast::<*mut u8>().add(1) = child;
        *child.cast::<*mut u8>() = parent;
    }
    collect(vec![]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let parent = unsafe { *owner.cast::<*mut u8>() };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let child = unsafe { *parent.cast::<*mut u8>() };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    assert_eq!(unsafe { *parent.cast::<*mut u8>().add(1) }, child);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    assert_eq!(unsafe { *child.cast::<*mut u8>() }, parent);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(parent)).generation },
        GC_GENERATION_OLD
    );
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(child)).generation },
        GC_GENERATION_YOUNG
    );
    assert_eq!(willow_gc_tenured_objects(), 1);
    assert_eq!(willow_gc_survivor_copies(), 2);
    collect(vec![]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let child = unsafe { *parent.cast::<*mut u8>() };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    assert_eq!(unsafe { *parent.cast::<*mut u8>().add(1) }, child);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    assert_eq!(unsafe { *child.cast::<*mut u8>() }, parent);
    assert_eq!(willow_gc_tenured_objects(), 2);
    assert_eq!(willow_gc_remembered_set_size(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn tenure_budget_failure_retains_survivor_chunk_as_pinned() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let owner = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 1) };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe {
        *owner.cast::<*mut u8>() = child;
    }
    collect(vec![owner]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    let survivor = unsafe { *owner.cast::<*mut u8>() };
    {
        let mut state = runtime().heap.lock().unwrap();
        assert!(state.old_regions.is_empty());
        state.memory_limit_bytes = Some(state.tlab_reserved_bytes);
    }
    collect(vec![]);
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    assert_eq!(unsafe { *owner.cast::<*mut u8>() }, survivor);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(survivor)).generation },
        GC_GENERATION_OLD
    );
    assert_eq!(willow_gc_survivor_copies(), 1);
    assert_eq!(willow_gc_pinned_promotions(), 2);
    assert_eq!(willow_gc_tenured_objects(), 0);
    assert_eq!(willow_gc_survivor_space_reserved(), 0);
    assert_eq!(willow_gc_pinned_region_count(), 2);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

/// Membership comes from the chunk index and start bitmap:
/// only exact payload starts of young objects in pre-cycle chunks qualify.
#[test]
fn young_source_accepts_only_exact_pre_cycle_young_payloads() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 16, 0) };
    assert!(!young.is_null());
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = crate::gc_telemetry::stops::StopWorkV2::default();
    let mut collector = MinorCollector::new(
        crate::runtime::current(),
        &mut state,
        Default::default(),
        &mut stop,
    );
    let address = young as usize;
    assert!(collector.young_source(address).is_some());
    assert!(collector.young_source(address + 8).is_none(), "interior");
    assert!(
        collector.young_source(address - GC_HEADER_SIZE).is_none(),
        "header"
    );
    assert!(
        collector.young_source(GC_HEADER_SIZE).is_none(),
        "outside heap"
    );
    let copy = collector.evacuate(young);
    assert_ne!(copy, young);
    assert!(
        collector.young_source(copy as usize).is_none(),
        "destinations are never sources"
    );
    assert_eq!(collector.evacuate(young), copy, "forwarded exactly once");
    drop(collector);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn remembered_header_flag_mirrors_remembered_set_membership() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    let remembered = |payload: *mut u8| unsafe { (*payload_to_header(payload)).remembered };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    let other_old = willow_alloc_typed(8, 0);
    let owner = willow_alloc_typed(8, 1);
    assert_eq!(remembered(owner), 0, "fresh old objects start unremembered");
    // An old-to-old edge does not remember the owner.
    // SAFETY: The destination describes this reference update. Any asserted header belongs to
    // its live GC payload.
    unsafe {
        willow_gc_write_barrier(
            owner,
            std::ptr::null_mut(),
            other_old,
            GcStoreDestination::ObjectField as i64,
        )
    };
    assert_eq!(remembered(owner), 0);
    assert_eq!(willow_gc_remembered_set_size(), 0);
    // An old-to-young edge sets the flag together with the set entry.
    // SAFETY: The destination describes this reference update. Any asserted header belongs to
    // its live GC payload.
    unsafe {
        willow_gc_write_barrier(
            owner,
            other_old,
            child,
            GcStoreDestination::ObjectField as i64,
        )
    };
    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
    // words.
    unsafe { *owner.cast::<*mut u8>() = child };
    assert_eq!(remembered(owner), 1);
    assert_eq!(willow_gc_remembered_set_size(), 1);
    // A repeated store keeps one entry and the flag.
    // SAFETY: The destination describes this reference update. Any asserted header belongs to
    // its live GC payload.
    unsafe { willow_gc_write_barrier(owner, child, child, GcStoreDestination::ObjectField as i64) };
    assert_eq!(willow_gc_remembered_set_size(), 1);
    // The survivor copy is still young: the collector re-remembers the owner.
    collect(vec![]);
    assert_eq!(remembered(owner), 1);
    assert_eq!(willow_gc_remembered_set_size(), 1);
    // Tenuring the child removes the entry and clears the flag.
    collect(vec![]);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(*owner.cast::<*mut u8>())).generation },
        GC_GENERATION_OLD
    );
    assert_eq!(remembered(owner), 0);
    assert_eq!(willow_gc_remembered_set_size(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn runtime_object_owner_filter_calls_barrier_only_for_new_young_edges() {
    // runtime container stores skip the locked barrier
    // exactly when the generated inline filter would.
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let calls = || {
        runtime()
            .write_barrier_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let store = |owner: *mut u8, value: *mut u8| {
        // SAFETY: The owner and non-null referent are live GC payloads with headers at the
        // addresses used by this filter.
        unsafe {
            write_barrier_object_owner(
                owner,
                std::ptr::null_mut(),
                value,
                GcStoreDestination::MapValue as i64,
            )
        }
    };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let young_owner = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    let old_value = willow_alloc_typed(8, 0);
    let owner = willow_alloc_typed(8, 1);
    let before = calls();
    store(owner, old_value);
    store(owner, std::ptr::null_mut());
    store(std::ptr::null_mut(), young);
    store(young_owner, young);
    assert_eq!(calls(), before, "old, null and young-owner stores skip");
    assert_eq!(willow_gc_remembered_set_size(), 0);
    store(owner, young);
    assert_eq!(
        calls(),
        before + 1,
        "a new old-to-young edge takes the barrier"
    );
    assert_eq!(willow_gc_remembered_set_size(), 1);
    store(owner, young);
    assert_eq!(calls(), before + 1, "a remembered owner skips");
    // Active marking always reaches the barrier, even for old values.
    crate::runtime::current()
        .mark_phase()
        .store(1, std::sync::atomic::Ordering::Release);
    store(owner, old_value);
    crate::runtime::current()
        .mark_phase()
        .store(0, std::sync::atomic::Ordering::Release);
    assert_eq!(calls(), before + 2);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn in_place_promotion_clears_stale_remembered_byte() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let pinned = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    // Inject a nonzero byte to check that promotion establishes the flag
    // for the new generation independently of its previous value.
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    unsafe { (*payload_to_header(pinned)).remembered = 1 };
    // A direct root is promoted in place; the verifier in `collect` checks
    // that the old object's flag matches remembered-set membership.
    collect(vec![pinned]);
    assert_eq!(
        // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
        unsafe { (*payload_to_header(pinned)).generation },
        GC_GENERATION_OLD
    );
    // SAFETY: The current GC payload follows its aligned header; its owner keeps it live here.
    assert_eq!(unsafe { (*payload_to_header(pinned)).remembered }, 0);
    assert_eq!(willow_gc_remembered_set_size(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn verify_no_pin_accepts_only_non_empty_non_zero_values() {
    use std::ffi::OsStr;
    assert!(!verify_no_pin_enabled(None));
    assert!(!verify_no_pin_enabled(Some(OsStr::new(""))));
    assert!(!verify_no_pin_enabled(Some(OsStr::new("0"))));
    assert!(verify_no_pin_enabled(Some(OsStr::new("1"))));
    assert!(verify_no_pin_enabled(Some(OsStr::new("yes"))));
}

/// Fill `chunks` TLAB chunks with `per_chunk` objects each: the slow-path
/// first object of `first_type`, then generated-style fast allocations of
/// `fast_type`. Returns every payload; the last chunk stays active.
fn fill_chunks(
    tls: &crate::gc::TestTlab,
    chunks: usize,
    per_chunk: usize,
    first_type: impl Fn(usize) -> u32,
    fast_type: u32,
) -> Vec<*mut u8> {
    use crate::gc::*;
    use std::sync::atomic::Ordering;
    // Keep the slow path from collecting the fixture before it is complete.
    runtime().heap.lock().unwrap().nursery_threshold_bytes = usize::MAX;
    let size = GC_HEADER_SIZE + 8;
    let mut payloads = Vec::with_capacity(chunks * per_chunk);
    for chunk in 0..chunks {
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        payloads.push(unsafe {
            willow_gc_alloc_slow(tls.as_ptr(), 1, i64::from(first_type(chunk)), 8, 0)
        });
        for _ in 1..per_chunk {
            let cursor = tls.cursor.load(Ordering::Acquire);
            // SAFETY: The allocation cursor reserves this aligned header and its complete
            // payload. The supplied type and mask describe the initialized words.
            unsafe {
                initialize_generated_object_at_for_test(cursor as *mut u8, size, fast_type, 1, 0)
            }
            .unwrap();
            tls.cursor.store(cursor + size, Ordering::Release);
            payloads.push((cursor + GC_HEADER_SIZE) as *mut u8);
        }
    }
    payloads
}

/// Run one minor collection over the production (unindexed) retirement and
/// return its stop counters.
fn collect_with_stop(slots: Vec<*mut *mut u8>) -> crate::gc_telemetry::stops::StopWorkV2 {
    let registry = minor_registry_snapshot();
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = crate::gc_telemetry::stops::StopWorkV2::default();
    MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop).run(
        MinorRoots {
            slots,
            values: Vec::new(),
        },
        Default::default(),
    );
    verify_old_region_metadata(&state).unwrap();
    stop
}

/// Source validation and evacuation must not index unrelated nursery objects.
/// Debug builds deliberately retain the full publication invariant check.
#[test]
fn sparse_source_validation_does_not_index_dead_neighbors() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    for count in [1, 16, 256, GC_TLAB_CHUNK_SIZE / (GC_HEADER_SIZE + 8)] {
        for position in [0, count / 2, count - 1] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
            let tls = tlab_state_for_test();
            let payloads = fill_chunks(&tls, 1, count, |_| 0, 0);
            let mut state = runtime().heap.lock().unwrap();
            retire_all_tlabs_unindexed(&mut state);
            let mut stop = Default::default();
            let mut collector = MinorCollector::new(
                crate::runtime::current(),
                &mut state,
                Default::default(),
                &mut stop,
            );
            let source = payloads[position];
            for _ in 0..16 {
                assert!(collector.young_source(source as usize).is_some());
            }
            let copy = collector.evacuate(source);
            assert_ne!(copy, source);
            for _ in 0..16 {
                assert_eq!(collector.evacuate(source), copy);
            }
            assert_eq!(collector.forwarded_per_chunk[0], 1);
            let indexed = if cfg!(debug_assertions) { count } else { 0 };
            assert_eq!(collector.state.tlab_chunks[0].header_offsets.len(), indexed);
            drop(collector);
            assert_eq!(stop.metadata_objects, indexed as u64);
            assert_eq!(stop.metadata_bytes, (indexed * GC_HEADER_SIZE) as u64);
            eprintln!(
                "source count={count} position={position} metadata={} bytes={}",
                stop.metadata_objects, stop.metadata_bytes
            );
            drop(state);
        }
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn sparse_unindexed_source_keeps_relocation_poisoning() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _normal = GcStressTestScope::normal();
    for count in [16, 256] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        let payloads = fill_chunks(&tls, 1, count, |_| 0, 0);
        let mut root = payloads[count / 2];
        let _stress = GcStressTestScope::with_modes("relocate");
        assert!(super::moved_sources_poisoned(
            &crate::runtime::current().diagnostics
        ));
        let stop = collect_with_stop(vec![&raw mut root]);
        assert_ne!(root, payloads[count / 2]);
        // A full index and poison sweep remain required even in release.
        assert_eq!(stop.metadata_objects, 2 * count as u64);
        assert_eq!(stop.swept_objects, count as u64);
        assert_eq!(
            runtime()
                .heap
                .lock()
                .unwrap()
                .survivor_stats
                .survivor_copies,
            1
        );
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

/// After the one-time prefix materialization, dead nursery chunks need no
/// second header walk. Debug builds still index and poison reachable sources.
#[test]
fn fully_dead_nursery_chunks_are_released_without_second_header_walks() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let size = GC_HEADER_SIZE + 8;
    let chunks = 4;
    for per_chunk in [1, 16, 256, GC_TLAB_CHUNK_SIZE / size] {
        for rooted in [false, true] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
            let tls = tlab_state_for_test();
            let payloads = fill_chunks(&tls, chunks, per_chunk, |_| 0, 0);
            let mut root = payloads[per_chunk / 2];
            let slots = if rooted {
                vec![&raw mut root]
            } else {
                Vec::new()
            };
            let objects = (chunks * per_chunk) as u64;
            let prefixes: Vec<_> = runtime()
                .heap
                .lock()
                .unwrap()
                .tlab_chunks
                .iter()
                .map(|chunk| chunk.starts.clone())
                .collect();
            let stop = collect_with_stop(slots);
            let visits: usize = prefixes
                .iter()
                .map(|prefix| prefix.scanned.load(std::sync::atomic::Ordering::Relaxed))
                .sum();
            assert_eq!(
                visits as u64, objects,
                "each prefix header is materialized once"
            );
            let state = runtime().heap.lock().unwrap();
            if rooted {
                // Debug indexes and poisons the rooted source; release
                // trusts published starts and discards the source whole.
                // The copy's destination chunk is not swept.
                let walks = if super::moved_sources_poisoned(&crate::runtime::current().diagnostics)
                {
                    2
                } else {
                    0
                };
                assert_eq!(stop.metadata_objects, walks * per_chunk as u64);
                assert_ne!(root, payloads[per_chunk / 2]);
                assert_eq!(state.survivor_stats.survivor_copies, 1);
                assert_eq!(state.young_allocated_bytes, size);
                assert_eq!(state.tlab_chunks.len(), 1);
            } else {
                assert_eq!(stop.metadata_objects, 0, "per_chunk={per_chunk}");
                assert_eq!(state.young_allocated_bytes, 0);
                assert_eq!(state.allocated_bytes, 0);
                assert!(state.tlab_chunks.is_empty());
                assert_eq!(state.tlab_reserved_bytes, 0);
            }
            assert_eq!(stop.swept_objects, objects);
            assert_eq!(state.total_frees, objects - u64::from(rooted));
            // Unused pre-admitted survivor destinations are released too; the
            // rooted copy keeps one.
            let unused_reserve = state.survivor_reserve_stats.admitted_bytes
                - u64::from(rooted) * GC_TLAB_CHUNK_SIZE as u64;
            assert_eq!(
                state.released_bytes,
                (chunks * GC_TLAB_CHUNK_SIZE) as u64 + unused_reserve
            );
            eprintln!(
                "dead-chunk per_chunk={per_chunk} rooted={rooted} prefix_visits={visits} minor_metadata={} swept={}",
                stop.metadata_objects, stop.swept_objects
            );
            drop(state);
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal() };
        }
    }
}

/// Sparse survivors: an evacuated source chunk whose remaining objects are
/// dead and need no drop hook is released whole, without a sweep walk; a
/// chunk starting with a droppable object is still walked and drops each dead
/// object exactly once. Accounting is identical on both paths.
#[test]
fn evacuated_sparse_survivor_chunks_release_whole_or_drop_dead_objects_once() {
    use crate::gc::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn count_drop(_: *mut u8) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
    let native = willow_abi::runtime_type_ids::NETWORK_HANDLE_TYPE_ID;
    let _guard = isolated_runtime();
    let size = GC_HEADER_SIZE + 8;
    let chunks = 4;
    let stride = 8;
    for per_chunk in [64, GC_TLAB_CHUNK_SIZE / size] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        DROPS.store(0, Ordering::Relaxed);
        // SAFETY: This fixture reserves the type ID for the payload consumed by this
        // finalizer and initializes each instance before collection.
        unsafe { willow_register_drop(native, count_drop) };
        let tls = tlab_state_for_test();
        // Odd chunks start with a droppable native object that dies.
        let payloads = fill_chunks(
            &tls,
            chunks,
            per_chunk,
            |chunk| if chunk % 2 == 1 { native } else { 0 },
            0,
        );
        let mut roots: Vec<*mut u8> = payloads
            .iter()
            .enumerate()
            .filter(|(index, _)| index % per_chunk % stride == 1)
            .map(|(_, &payload)| payload)
            .collect();
        let survivors = roots.len();
        let slots = roots.iter_mut().map(|root| root as *mut *mut u8).collect();
        let stop = collect_with_stop(slots);
        let objects = chunks * per_chunk;
        let walked_chunks = if super::moved_sources_poisoned(&crate::runtime::current().diagnostics)
        {
            chunks
        } else {
            chunks / 2
        };
        assert_eq!(DROPS.load(Ordering::Relaxed), chunks / 2);
        assert_eq!(
            stop.metadata_objects,
            (2 * walked_chunks * per_chunk) as u64,
            "only swept sources require a complete header index"
        );
        assert_eq!(stop.swept_objects, objects as u64);
        {
            let state = runtime().heap.lock().unwrap();
            assert_eq!(state.survivor_stats.survivor_copies, survivors as u64);
            assert_eq!(state.total_frees, (objects - survivors) as u64);
            assert_eq!(state.young_allocated_bytes, survivors * size);
            assert_eq!(state.allocated_bytes, survivors * size);
            // Only the survivor destination chunk remains.
            assert_eq!(state.tlab_chunks.len(), 1);
        }
        for (root, old) in roots.iter().zip(
            payloads
                .iter()
                .enumerate()
                .filter(|(index, _)| index % per_chunk % stride == 1),
        ) {
            assert_ne!(*root, *old.1);
        }
        collect_with_stop(Vec::new());
        assert_eq!(DROPS.load(Ordering::Relaxed), chunks / 2);
        eprintln!(
            "sparse-survivor per_chunk={per_chunk} survivors={survivors} metadata={} walked_chunks={walked_chunks}",
            stop.metadata_objects
        );
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

/// A survivor chunk receives copies at any offset, including droppable
/// native objects. When such a copy dies while another object in the same
/// survivor chunk is forwarded, the sweep must still run its drop hook: the
/// first-object drop check only holds for nursery chunks.
#[test]
fn dead_droppable_copy_inside_evacuated_survivor_chunk_still_drops() {
    use crate::gc::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn count_drop(_: *mut u8) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
    let native = willow_abi::runtime_type_ids::NETWORK_HANDLE_TYPE_ID;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    DROPS.store(0, Ordering::Relaxed);
    // SAFETY: This fixture reserves the type ID for the payload consumed by this finalizer
    // and initializes each instance before collection.
    unsafe { willow_register_drop(native, count_drop) };
    let tls = tlab_state_for_test();
    runtime().heap.lock().unwrap().nursery_threshold_bytes = usize::MAX;
    // A plain object first, then a droppable native object.
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut plain = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut handle = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, i64::from(native), 8, 0) };
    collect_with_stop(vec![&raw mut plain, &raw mut handle]);
    {
        // Both copies share one survivor chunk; the handle is not at offset 0.
        let state = runtime().heap.lock().unwrap();
        let chunk = state
            .tlab_chunks
            .iter()
            .find(|chunk| {
                let base = chunk.base as usize;
                (base..base + chunk.used).contains(&(handle as usize))
            })
            .expect("handle copied into a survivor chunk");
        assert_eq!(chunk.kind, RegionKind::Survivor);
        assert!((chunk.base as usize..handle as usize).contains(&(plain as usize)));
        assert!(handle as usize - chunk.base as usize > GC_HEADER_SIZE);
    }
    assert_eq!(DROPS.load(Ordering::Relaxed), 0);
    // The plain copy is forwarded again; the handle dies in the same chunk.
    collect_with_stop(vec![&raw mut plain]);
    assert_eq!(DROPS.load(Ordering::Relaxed), 1);
    collect_with_stop(vec![&raw mut plain]);
    assert_eq!(DROPS.load(Ordering::Relaxed), 1);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

/// Drop hooks still run exactly once when the dead-chunk shortcut cannot be
/// taken: a droppable slow-path first object, or a drop hook registered for
/// a type that generated code can allocate on the fast path.
#[test]
fn droppable_nursery_chunks_are_walked_and_drop_exactly_once() {
    use crate::gc::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe fn count_drop(_: *mut u8) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
    const GENERATED: u32 = 98_771;
    let native = willow_abi::runtime_type_ids::NETWORK_HANDLE_TYPE_ID;
    let _guard = isolated_runtime();
    let chunks = 4;
    let per_chunk = 32;
    for generated in [false, true] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        DROPS.store(0, Ordering::Relaxed);
        let tls = tlab_state_for_test();
        if generated {
            // SAFETY: This fixture reserves the type ID for the payload consumed by this
            // finalizer and initializes each instance before collection.
            unsafe { willow_register_drop(GENERATED, count_drop) };
            fill_chunks(&tls, chunks, per_chunk, |_| 0, GENERATED);
        } else {
            // Only even chunks start with an object owning a native resource.
            // SAFETY: This fixture reserves the type ID for the payload consumed by this
            // finalizer and initializes each instance before collection.
            unsafe { willow_register_drop(native, count_drop) };
            fill_chunks(
                &tls,
                chunks,
                per_chunk,
                |chunk| if chunk % 2 == 0 { native } else { 0 },
                0,
            );
        }
        let stop = collect_with_stop(Vec::new());
        let (expected_drops, walked_chunks) = if generated {
            (chunks * (per_chunk - 1), chunks)
        } else {
            (chunks / 2, chunks / 2)
        };
        assert_eq!(DROPS.load(Ordering::Relaxed), expected_drops);
        // Each walked chunk is validated once and swept once.
        assert_eq!(
            stop.metadata_objects,
            (2 * walked_chunks * per_chunk) as u64
        );
        assert_eq!(stop.swept_objects, (chunks * per_chunk) as u64);
        {
            let state = runtime().heap.lock().unwrap();
            assert!(state.tlab_chunks.is_empty());
            assert_eq!(state.young_allocated_bytes, 0);
        }
        collect_with_stop(Vec::new());
        assert_eq!(DROPS.load(Ordering::Relaxed), expected_drops);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

/// A chunk retired without its header index is validated when the minor
/// collector first finds a reachable object in it in debug builds: gaps and
/// overlaps in its start bits are still rejected. Release trusts publication.
#[test]
#[cfg(debug_assertions)]
fn minor_rejects_unpublished_and_overlapping_start_bits_in_unindexed_chunk() {
    use crate::gc::*;
    use std::sync::atomic::Ordering;
    let _guard = isolated_runtime();
    for extra_bit in [false, true] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let mut root = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
        let bytes = GC_HEADER_SIZE + 8;
        let cursor = tls.cursor.load(Ordering::Acquire);
        // SAFETY: The allocation cursor reserves this aligned header and its complete
        // payload. The supplied type and mask describe the initialized words.
        unsafe { initialize_generated_object_at_for_test(cursor as *mut u8, bytes, 0, 1, 0) }
            .unwrap();
        tls.cursor.store(cursor + bytes, Ordering::Release);
        let slot = &raw mut root as usize;
        let result = std::panic::catch_unwind(|| {
            let mut state = runtime().heap.lock().unwrap_or_else(|p| p.into_inner());
            retire_all_tlabs_unindexed(&mut state);
            assert!(state.tlab_chunks[0].needs_index());
            let chunk = &state.tlab_chunks[0];
            if extra_bit {
                chunk.mark_bitmap.mark(bytes + GC_REGION_MARK_GRANULE);
            } else {
                chunk.mark_bitmap.unmark(bytes);
            }
            let mut stop = crate::gc_telemetry::stops::StopWorkV2::default();
            MinorCollector::new(
                crate::runtime::current(),
                &mut state,
                Default::default(),
                &mut stop,
            )
            .run(
                MinorRoots {
                    slots: vec![slot as *mut *mut u8],
                    values: Vec::new(),
                },
                Default::default(),
            );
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
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn persistent_old_roots_only_scan_changed_young_edges() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for count in [1_000, 10_000, 100_000] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        {
            let mut state = runtime().heap.lock().unwrap();
            state.threshold_bytes = usize::MAX;
            state.pacer.disable_for_test();
        }
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            let frame = willow_alloc_typed(8, 1);
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_add_runtime_root(frame) };
            frames.push(frame);
        }
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let first = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) };
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe { *first.cast::<u64>() = 73 };
        let frame = frames[count / 2];
        // SAFETY: The store uses its heap fixture’s objects for proven payloads and the
        // addressed element for a slot-specific barrier.
        unsafe {
            willow_gc_write_barrier(
                frame,
                std::ptr::null_mut(),
                first,
                GcStoreDestination::ObjectField as i64,
            )
        };
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe { *frame.cast::<*mut u8>() = first };
        let run = || {
            let result = with_stw(
                crate::gc_telemetry::stops::StopReason::Minor,
                |coord, work| super::collect_stopped(crate::runtime::current(), coord, false, work),
            );
            result.unwrap().2
        };
        // The changed old frame and one leaf survive; every other frame is
        // retained by the major root registry without a per-minor scan.
        for cycle in 1..=2 {
            let work = run();
            assert_eq!(work.root_scan_bytes, 0);
            assert_eq!(work.marked_bytes, 2 * (GC_HEADER_SIZE + 8) as u64);
            assert_eq!(work.scanned_bytes, 8);
            // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the
            // accessed words.
            let child = unsafe { *frame.cast::<*mut u8>() };
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            assert_eq!(unsafe { *child.cast::<u64>() }, 73);
            eprintln!(
                "persistent_frames={count} cycle={cycle} root_slots=0 scanned_owners=1 scanned_slots=1"
            );
        }
        for cycle in 3..=5 {
            let work = run();
            assert_eq!(work.marked_bytes, 0);
            assert_eq!(work.scanned_bytes, 0);
            eprintln!(
                "persistent_frames={count} cycle={cycle} root_slots=0 scanned_owners=0 scanned_slots=0"
            );
        }
        // Roots registered after nursery activation are conservatively dirty
        // once. Registration work is not repeated on unchanged later cycles.
        let late: Vec<_> = (0..count)
            .map(|_| {
                let frame = willow_alloc_typed(8, 1);
                // SAFETY: The runtime keeps this nonmoving payload at its registered address
                // through removal.
                unsafe { willow_gc_add_runtime_root(frame) };
                frame
            })
            .collect();
        let first_scan = run();
        assert_eq!(
            first_scan.marked_bytes,
            (count * (GC_HEADER_SIZE + 8)) as u64
        );
        assert_eq!(first_scan.remembered_owners, count as u64);
        for _ in 0..3 {
            assert_eq!(run().marked_bytes, 0);
        }
        for frame in late {
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_remove_runtime_root(frame) };
        }
        // Registration itself retains a freshly initialized old owner's
        // young child, even before the first subsequent barriered mutation.
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let second = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) };
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe { *second.cast::<u64>() = 91 };
        let initial = willow_alloc_typed(8, 1);
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe { *initial.cast::<*mut u8>() = second };
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_add_runtime_root(initial) };
        run();
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        assert_eq!(unsafe { **initial.cast::<*mut u64>() }, 91);
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(initial) };
        for frame in frames {
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_remove_runtime_root(frame) };
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn minor_reference_slot_scratch_reuses_capacity_across_shapes() {
    use crate::gc::*;
    use crate::scheduler::scaling_measurements::counting_allocator as counter;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let _stress = GcStressTestScope::normal();
    unsafe fn native_trace(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        slots.push(payload.cast());
        slots.push(std::ptr::null_mut());
    }
    let mut registry = std::collections::HashMap::new();
    registry.insert(123456, native_trace as TraceFn);
    static BITMAP: [u64; 4] = [3, 1, 1_u64 << 63, 1];
    let shapes = [
        (willow_alloc_typed(0, 0), vec![]),
        (willow_alloc_typed(8, 0), vec![]),
        (willow_alloc_typed(8, 1), vec![0]),
        (willow_alloc_typed(512, 1_u64 << 63), vec![63]),
        (willow_alloc_typed(32, 15), vec![0, 1, 2, 3]),
        (
            // SAFETY: The requested layout describes the initialized words of this object and its
            // type’s tracing or finalization contract.
            unsafe { willow_alloc_object(123456, 8) },
            vec![0, usize::MAX],
        ),
        (
            // SAFETY: The immutable count-prefixed tracing bitmap covers the requested
            // payload and outlives its GC users.
            unsafe { willow_gc_alloc_bitmap(0, 129 * 8, BITMAP.as_ptr()) },
            vec![0, 127, 128],
        ),
    ];
    let mut slots = Vec::with_capacity(8);
    for count in [1, 100, 10000] {
        let before = counter::thread_allocations();
        let mut visited = 0;
        for _ in 0..count {
            for (payload, indices) in &shapes {
                slots.clear();
                let object = HeapObject::from_payload(GcPayload::from_raw(*payload).unwrap());
                append_object_reference_slots(object, &registry, &mut slots);
                assert_eq!(slots.len(), indices.len());
                for (&slot, &index) in slots.iter().zip(indices) {
                    let expected = if index == usize::MAX {
                        std::ptr::null_mut()
                    } else {
                        object.payload_slot(index)
                    };
                    assert_eq!(slot, expected);
                    visited += 1;
                }
            }
        }
        assert_eq!(counter::thread_allocations() - before, 0);
        assert_eq!(visited, count * 11);
        eprintln!(
            "slot_scratch scans={} slots={visited} allocations=0",
            count * shapes.len()
        );
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn minor_collector_keeps_reference_scratch_between_objects() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let _stress = GcStressTestScope::normal();
    unsafe fn native_slots(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
        for index in 0..4 {
            // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the
            // accessed words.
            slots.push(unsafe { payload.cast::<*mut u8>().add(index) });
        }
    }
    // SAFETY: The fixture controls every instance of this ID and installs the matching
    // stopped tracer and synchronized snapshot capability, if present.
    unsafe { willow_register_type(123_459, native_slots) };
    // SAFETY: This fixture selects the payload size and tracing layout for its object and
    // initializes any native fields before collection.
    let first = unsafe { crate::gc::allocate_old(0, 123_459, 32, 0) };
    // SAFETY: This fixture selects the payload size and tracing layout for its object and
    // initializes any native fields before collection.
    let second = unsafe { crate::gc::allocate_old(0, 123_459, 32, 0) };
    let registry = minor_registry_snapshot();
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = Default::default();
    let mut collector =
        MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
    collector.scan_object(HeapObject::from_payload(
        GcPayload::from_raw(first).unwrap(),
    ));
    let buffer = collector.reference_slots.as_ptr();
    assert!(collector.reference_slots.capacity() >= 4);
    assert!(collector.reference_slots.is_empty());
    collector.scan_object(HeapObject::from_payload(
        GcPayload::from_raw(second).unwrap(),
    ));
    assert_eq!(collector.reference_slots.as_ptr(), buffer);
    assert!(collector.reference_slots.is_empty());
    drop(collector);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn promotion_cursor_rekeys_regions_instead_of_each_object() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for count in [1usize, 1_000, 100_000] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let _stress = GcStressTestScope::normal();
        let mut source = HeapObject::from_payload(GcPayload::from_raw(willow_alloc(8)).unwrap());
        let registry = minor_registry_snapshot();
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_unindexed(&mut state);
        let mut stop = Default::default();
        let mut collector =
            MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
        let mut switches = 0;
        let mut previous = None;
        for _ in 0..count {
            // Repeatedly transfer one descriptor through fresh destinations;
            // payload contents are immaterial to allocation/index ownership.
            source = collector
                .allocate_promotion(source, source.trace_metadata())
                .unwrap();
            let index = collector.promotion_destination.unwrap();
            if previous != Some(index) {
                switches += 1;
                previous = Some(index);
            }
            assert!(
                !collector
                    .state
                    .old_region_candidates
                    .iter()
                    .any(|&(_, id)| id == index)
            );
        }
        assert!(switches <= 1 + count * (GC_HEADER_SIZE + 8) / GC_OLD_REGION_SIZE);
        eprintln!("promotions={count} candidate_regions={switches}");
        // Drop restores a partially filled candidate, including during unwind.
        drop(collector);
        assert!(verify_old_region_metadata(&state).is_ok());
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn persistent_survival_skips_intermediate_copy_and_churn_restores_it() {
    use crate::gc::{
        GC_GENERATION_OLD, GC_GENERATION_YOUNG, minor_collect_internal, payload_to_header,
        reset_internal_for_test,
    };
    let _guard = isolated_runtime();
    for count in [16usize, 1_000, 10_000] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        {
            let mut state = runtime().heap.lock().unwrap();
            state.threshold_bytes = usize::MAX;
            state.pacer_trigger = u64::MAX;
            state.pacer.disable_for_test();
            state.nursery_threshold_bytes = usize::MAX;
        }
        let tls = tlab_state_for_test();
        let mut head = std::ptr::null_mut();
        let slot = (&mut head as *mut *mut u8).cast::<u8>();
        runtime().runtime_root_slots.add(slot);
        for round in 0..5 {
            let before = runtime()
                .heap
                .lock()
                .unwrap()
                .survivor_stats
                .survivor_copies;
            for _ in 0..count {
                // SAFETY: The fixture owns the stable TLAB through unregistration. The
                // requested size and tracing metadata describe the object initialized here.
                let node = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 1) };
                // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the
                // accessed words.
                unsafe {
                    *node.cast::<*mut u8>() = head;
                }
                head = node;
            }
            minor_collect_internal();
            let state = runtime().heap.lock().unwrap();
            assert_eq!(
                state.survivor_stats.survivor_copies - before,
                if round >= 2 { 0 } else { count as u64 }
            );
            assert_eq!(
                // SAFETY: The current GC payload follows its aligned header; its owner keeps it
                // live here.
                unsafe { (*payload_to_header(head)).generation },
                if round >= 2 {
                    GC_GENERATION_OLD
                } else {
                    GC_GENERATION_YOUNG
                }
            );
            verify_old_region_metadata(&state).unwrap();
            drop(state);
            let mut cursor = head;
            for _ in 0..((round + 1) * count) {
                assert!(!cursor.is_null());
                // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the
                // accessed words.
                cursor = unsafe { *cursor.cast::<*mut u8>() };
            }
            assert!(cursor.is_null());
        }
        // An allocation wave that dies young resets the policy. No roots or
        // thresholds are weakened to retain those dead objects.
        for _ in 0..count {
            // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
            // size and tracing metadata describe the object initialized here.
            unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
        }
        minor_collect_internal();
        assert_eq!(runtime().heap.lock().unwrap().tenuring.age(), 2);
        runtime().runtime_root_slots.remove(slot);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }
}

#[test]
fn old_reference_slots_do_not_probe_the_young_page_index() {
    let _guard = isolated_runtime();
    for count in [1, 1000, 100000] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        // SAFETY: This fixture selects the payload size and tracing layout for its object and
        // initializes any native fields before collection.
        let old = unsafe { crate::gc::allocate_old(0, 0, 8, 0) };
        let registry = minor_registry_snapshot();
        let mut state = runtime().heap.lock().unwrap();
        let mut stop = Default::default();
        let mut collector =
            MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
        collector.state.minor_observation.page_queries.set(0);
        for _ in 0..count {
            let mut slot = old;
            collector.scan_slot(&raw mut slot);
            assert_eq!(slot, old);
        }
        assert_eq!(collector.state.minor_observation.page_queries.get(), 0);
        assert!(collector.worklist.is_empty());
        drop(collector);
        drop(state);
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn fully_forwarded_chunks_release_without_a_second_header_walk() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    for chunks in [1usize, 16, 256] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        let mut payloads = fill_chunks(&tls, chunks, 32, |_| 0, 0);
        for (index, payload) in payloads.iter().enumerate() {
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            unsafe {
                *(*payload).cast::<usize>() = index;
            }
        }
        {
            let mut state = runtime().heap.lock().unwrap();
            for _ in 0..3 {
                state.tenuring.complete(1024, 1024);
            }
        }
        let stop = collect_with_stop(payloads.iter_mut().map(|p| p as *mut *mut u8).collect());
        let count = payloads.len() as u64;
        assert_eq!(stop.swept_objects, count);
        // Debug retains validation and source poisoning; release discards
        // the fully forwarded chunk without indexing its headers.
        assert_eq!(
            stop.metadata_objects,
            count * if cfg!(debug_assertions) { 2 } else { 0 }
        );
        for (index, payload) in payloads.iter().enumerate() {
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            assert_eq!(unsafe { *(*payload).cast::<usize>() }, index);
            assert_eq!(
                // SAFETY: The current GC payload follows its aligned header; its owner keeps it
                // live here.
                unsafe { (*payload_to_header(*payload)).generation },
                GC_GENERATION_OLD
            );
        }
        let state = runtime().heap.lock().unwrap();
        assert_eq!(state.moved_objects, count);
        assert!(state.tlab_chunks.is_empty());
        verify_old_region_metadata(&state).unwrap();
        eprintln!(
            "forwarded_chunks={chunks} objects={count} metadata_objects={}",
            stop.metadata_objects
        );
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn minor_survivor_cost_and_page_index_scale() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    for chunks in [1usize, 4, 16, 64] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        let mut payloads = fill_chunks(&tls, chunks, 32, |_| 0, 0);
        for (i, payload) in payloads.iter().enumerate() {
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            unsafe { *(*payload).cast::<usize>() = i };
        }
        let registry = minor_registry_snapshot();
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_unindexed(&mut state);
        let mut stop = Default::default();
        let mut collector =
            MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
        // A fixed-size, potentially unaligned chunk intersects at most two pages.
        assert!(collector.chunk_pages.capacity() >= 2 * chunks);
        let capacity = collector.chunk_pages.capacity();
        let pages = collector.chunk_pages.len();
        // Reconstruct the source index without permitting any hash-table growth.
        collector.chunk_pages.clear();
        for index in 0..chunks {
            collector.index_chunk(index);
            assert_eq!(collector.chunk_pages.capacity(), capacity);
        }
        assert_eq!(collector.chunk_pages.len(), pages);
        let roots = MinorRoots {
            slots: payloads.iter_mut().map(|p| p as *mut *mut u8).collect(),
            values: Vec::new(),
        };
        let started = std::time::Instant::now();
        collector.run(roots, Default::default());
        let elapsed = started.elapsed().as_nanos();
        let count = payloads.len();
        assert_eq!(state.moved_objects, count as u64);
        assert_eq!(state.survivor_stats.survivor_copies, count as u64);
        assert_eq!(stop.root_values, count as u64);
        assert_eq!(stop.swept_objects, count as u64);
        for (i, payload) in payloads.iter().enumerate() {
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            assert_eq!(unsafe { *(*payload).cast::<usize>() }, i);
        }
        eprintln!(
            "survivors={count} source_chunks={chunks} pages={pages} capacity={capacity} index_growths=0 moved={} elapsed_ns={elapsed} ns_per_move={:.2}",
            state.moved_objects,
            elapsed as f64 / count as f64
        );
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn m4_survivor_admission_accounts_before_stop_and_transfers_without_storage_allocation() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    for count in [1, 16, 128] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        let mut payloads = fill_chunks(&tls, count, 8, |_| 0, 0);
        for (index, payload) in payloads.iter().enumerate() {
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            unsafe { payload.cast::<usize>().write(index ^ 0x1234) };
        }
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_unindexed(&mut state);
        let before = state.tlab_reserved_bytes;
        runtime().storage_allocator.set_zeroed_bytes(0);
        runtime().storage_allocator.set_attempts(0);
        super::prepare_survivor_reserve(&mut state);
        assert_eq!(runtime().storage_allocator.zeroed_bytes(), 0);
        assert_eq!(runtime().storage_allocator.attempts(), count);
        assert_eq!(state.survivor_reserve.len(), count);
        assert_eq!(
            state.survivor_reserve_stats.admitted_bytes,
            (count * GC_TLAB_CHUNK_SIZE) as u64
        );
        assert_eq!(
            state.survivor_reserve_stats.available_bytes,
            state.survivor_reserve_stats.admitted_bytes
        );
        assert_eq!(
            state.tlab_reserved_bytes,
            before + count * GC_TLAB_CHUNK_SIZE
        );
        assert!(
            state.survivor_reserve.iter().all(|c| c.used == 0
                && c.header_offsets.capacity() >= GC_TLAB_CHUNK_SIZE / GC_HEADER_SIZE)
        );
        for chunk in &state.survivor_reserve {
            // Poison even the unused tail: copying must initialize every live
            // field and sweeping must never interpret an unpublished header.
            // SAFETY: The test owns the allocated span for the full stated length during this byte
            // access.
            unsafe { chunk.base.write_bytes(0xa5, chunk.capacity) };
        }
        runtime().storage_allocator.set_attempts(0);
        let mut stop = Default::default();
        MinorCollector::new(
            crate::runtime::current(),
            &mut state,
            minor_registry_snapshot(),
            &mut stop,
        )
        .run(
            MinorRoots {
                slots: payloads.iter_mut().map(|p| p as *mut *mut u8).collect(),
                values: Vec::new(),
            },
            Default::default(),
        );
        assert_eq!(runtime().storage_allocator.attempts(), 0);
        assert_eq!(state.survivor_stats.survivor_copies, (count * 8) as u64);
        for (index, payload) in payloads.iter().enumerate() {
            // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
            assert_eq!(unsafe { payload.cast::<usize>().read() }, index ^ 0x1234);
        }
        eprintln!(
            "source_chunks={count} reserve_allocations={count} reserve_zeroed_bytes=0 stopped_storage_allocations=0"
        );
        // Production admission releases unused storage only after with_stw.
        assert!(state.survivor_reserve_active);
        super::release_survivor_reserve(&mut state);
        assert!(state.survivor_reserve.is_empty());
        assert_eq!(state.survivor_reserve_stats.available_bytes, 0);
        assert_eq!(
            state.survivor_reserve_stats.consumed_bytes,
            state.survivor_stats.survivor_space_reserved
        );
        assert!(!state.survivor_reserve_active);
        assert_eq!(
            state.tlab_reserved_bytes,
            state.tlab_chunks.iter().map(|c| c.capacity).sum::<usize>()
        );
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn survivor_storage_failure_preserves_reservation_accounting() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    let _payloads = fill_chunks(&tls, 2, 8, |_| 0, 0);
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let before = state.tlab_reserved_bytes;
    runtime().storage_allocator.set_failures(1);
    runtime().storage_allocator.set_attempts(0);
    super::prepare_survivor_reserve(&mut state);
    assert_eq!(runtime().storage_allocator.attempts(), 1);
    assert_eq!(runtime().storage_allocator.failures(), 0);
    assert!(state.survivor_reserve.is_empty());
    assert_eq!(state.survivor_reserve_stats.admitted_bytes, 0);
    assert_eq!(state.tlab_reserved_bytes, before);
    super::release_survivor_reserve(&mut state);
    assert_eq!(state.tlab_reserved_bytes, before);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn m4_empty_admission_fallback_preserves_graph_and_releases_reserve() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for hard_cap in [false, true] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let mut root = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 1) };
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe {
            *root.cast::<*mut u8>() = child;
            *child.cast::<u64>() = 43;
        }
        let original = root;
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_unindexed(&mut state);
        if hard_cap {
            state.memory_limit_bytes = Some(state.tlab_reserved_bytes);
        }
        // Empty admission also models refills racing a finite pre-stop reserve.
        state.survivor_reserve_active = true;
        let mut stop = Default::default();
        MinorCollector::new(
            crate::runtime::current(),
            &mut state,
            minor_registry_snapshot(),
            &mut stop,
        )
        .run(
            MinorRoots {
                slots: vec![&raw mut root],
                values: Vec::new(),
            },
            Default::default(),
        );
        assert_eq!(root, original);
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        assert_eq!(unsafe { **root.cast::<*mut u64>() }, 43);
        assert_eq!(
            state.survivor_stats.pin_reasons[PinSource::MemoryBudget as usize],
            2
        );
        assert_eq!(state.young_allocated_bytes, 0);
        super::release_survivor_reserve(&mut state);
        assert!(!state.survivor_reserve_active);
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn m4_refills_after_admission_admit_their_own_destinations() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut head = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 1) };
    let mut state = runtime().heap.lock().unwrap();
    super::prepare_survivor_reserve(&mut state);
    let admitted = state.survivor_reserve.len();
    drop(state);
    // Refills racing the stop: each slow allocation installs a new chunk.
    const REFILLS: usize = 8;
    for _ in 0..REFILLS {
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let node = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 1) };
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe { *node.cast::<*mut u8>() = head };
        head = node;
    }
    let mut state = runtime().heap.lock().unwrap();
    let sources = state
        .tlab_chunks
        .iter()
        .filter(|c| c.kind != RegionKind::Pinned)
        .count();
    assert!(sources >= admitted + REFILLS);
    assert_eq!(state.survivor_reserve.len(), sources);
    assert_eq!(
        state.survivor_reserve_stats.requested_bytes,
        (sources * GC_TLAB_CHUNK_SIZE) as u64
    );
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = Default::default();
    MinorCollector::new(
        crate::runtime::current(),
        &mut state,
        minor_registry_snapshot(),
        &mut stop,
    )
    .run(
        MinorRoots {
            slots: vec![&raw mut head],
            values: Vec::new(),
        },
        Default::default(),
    );
    assert_eq!(
        state.survivor_stats.pin_reasons[PinSource::MemoryBudget as usize],
        0
    );
    let mut length = 0;
    let mut node = head;
    while !node.is_null() {
        length += 1;
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        node = unsafe { *node.cast::<*mut u8>() };
    }
    assert_eq!(length, REFILLS + 1);
    super::release_survivor_reserve(&mut state);
    assert_eq!(
        state.tlab_reserved_bytes,
        state.tlab_chunks.iter().map(|c| c.capacity).sum::<usize>()
    );
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn m4_admission_guard_releases_unused_capacity_on_unwind() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    let before = runtime().heap.lock().unwrap().tlab_reserved_bytes;
    let result = std::panic::catch_unwind(|| {
        let _admission = super::SurvivorAdmission::new(crate::runtime::current());
        assert!(runtime().heap.lock().unwrap().tlab_reserved_bytes > before);
        panic!("admission unwind fixture");
    });
    assert!(result.is_err());
    let state = runtime().heap.lock().unwrap();
    assert_eq!(state.tlab_reserved_bytes, before);
    assert!(!state.survivor_reserve_active);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn m4_actual_stop_components_sum_to_complete_request_and_release() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size and
    // tracing metadata describe the object initialized here.
    let mut root = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
    // SAFETY: The registration and removal use the same initialized slot, whose storage spans
    // both operations.
    unsafe { willow_gc_add_runtime_root_slot(&raw mut root) };
    minor_collect_internal();
    let event = crate::gc_telemetry::stops::snapshot_stops().last_event;
    let stats = crate::gc_telemetry::pause::snapshot();
    assert_eq!(stats.last.sequence, event.sequence);
    assert_eq!(
        stats.last.ns.iter().sum::<u64>(),
        event.released_ns - event.requested_ns
    );
    assert_eq!(stats.last.generation, 1);
    assert!(stats.by_reason[2].iter().all(|h| h.count == 1));
    assert!(!stats.last.aborted);
    // SAFETY: The registration and removal use the same initialized slot, whose storage spans
    // both operations.
    unsafe { willow_gc_remove_runtime_root_slot(&raw mut root) };
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn address_root_initial_children_survive_transfer_to_old_parent() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for major_first in [false, true] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let parent = willow_alloc_typed(8, 1);
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_add_runtime_root(parent) };
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let child = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) };
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        unsafe { *child.cast::<u64>() = 91 };
        let owner = willow_alloc_typed(8, 1);
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe { *owner.cast::<*mut u8>() = child };
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_add_runtime_root(owner) };
        // SAFETY: The destination describes this reference update. Any asserted header
        // belongs to its live GC payload.
        unsafe {
            willow_gc_write_barrier(
                parent,
                std::ptr::null_mut(),
                owner,
                GcStoreDestination::ObjectField as i64,
            )
        };
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe { *parent.cast::<*mut u8>() = owner };
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(owner) };
        assert_eq!(runtime_root_count(), 1);
        assert_eq!(runtime().runtime_roots.pending_count(), 1);
        if major_first {
            willow_gc_collect();
            assert_eq!(
                runtime().runtime_roots.pending_count(),
                1,
                "live owner keeps its scan obligation across major sweep"
            );
        }
        with_stw(
            crate::gc_telemetry::stops::StopReason::Minor,
            |coord, work| super::collect_stopped(crate::runtime::current(), coord, false, work),
        )
        .unwrap();
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        let retained = unsafe { *owner.cast::<*mut u8>() };
        // Validate before dereferencing: the buggy path may have freed the nursery.
        assert!(
            super::super::barrier::payload_generation(&runtime().heap.lock().unwrap(), retained)
                .is_some(),
            "transferred owner's initial child was reclaimed"
        );
        // SAFETY: This GC allocation reserves an aligned word for the fixture's scalar value.
        assert_eq!(unsafe { *retained.cast::<u64>() }, 91);
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        assert_eq!(unsafe { *parent.cast::<*mut u8>() }, owner);
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(parent) };
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn pending_address_owner_reclamation_clears_obligations_in_both_major_sweeps() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for stopped in [false, true] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let pinned = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) };
        collect(vec![pinned]);
        assert_eq!(
            runtime().root_tlabs.generation(pinned as usize),
            Some(GC_GENERATION_OLD)
        );
        let old = willow_alloc_typed(8, 0);
        for owner in [old, pinned] {
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_add_runtime_root(owner) };
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_remove_runtime_root(owner) };
        }
        assert_eq!(
            runtime_root_count(),
            0,
            "pending work must not become a major root"
        );
        assert_eq!(runtime().runtime_roots.pending_count(), 2);
        // Exercise both reclaim implementations directly with every object
        // proven dead, independently of major-policy selection in test builds.
        for owner in [old, pinned] {
            HeapObject::from_payload(GcPayload::from_raw(owner).unwrap()).clear_mark();
        }
        if stopped {
            sweep::stopped(&mut Default::default());
        } else {
            let plan = sweep::prepare(&mut runtime().heap.lock().unwrap(), None);
            sweep::concurrent(plan);
        }
        assert_eq!(runtime().runtime_roots.pending_count(), 0);
        assert_eq!(willow_gc_allocated_bytes(), 0);
        // Fresh registrations still work after sweep removes pending entries;
        // allocator storage may be reused without inheriting an old obligation.
        let replacement = willow_alloc_typed(8, 0);
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_add_runtime_root(replacement) };
        assert_eq!(runtime().runtime_roots.pending_count(), 1);
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(replacement) };
        with_stw(
            crate::gc_telemetry::stops::StopReason::Minor,
            |coord, work| super::collect_stopped(crate::runtime::current(), coord, false, work),
        )
        .unwrap();
        assert_eq!(runtime().runtime_roots.pending_count(), 0);
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn unused_survivor_reserve_reuses_storage_and_metadata_with_bounded_retention() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    for count in [1, 4, 16, 64] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
        let tls = tlab_state_for_test();
        fill_chunks(&tls, count, 8, |_| 0, 0);
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_unindexed(&mut state);
        runtime().storage_allocator.set_attempts(0);
        super::prepare_survivor_reserve(&mut state);
        assert_eq!(runtime().storage_allocator.attempts(), count);
        let mut original: Vec<_> = state
            .survivor_reserve
            .iter()
            .map(|c| (c.base as usize, c.header_offsets.as_ptr() as usize))
            .collect();
        original.sort_unstable();
        super::release_survivor_reserve(&mut state);
        assert_eq!(
            state.region_cache.retained_bytes(),
            count * GC_TLAB_CHUNK_SIZE
        );
        runtime().storage_allocator.set_attempts(0);
        for _ in 0..8 {
            super::prepare_survivor_reserve(&mut state);
            let mut reused: Vec<_> = state
                .survivor_reserve
                .iter()
                .map(|c| (c.base as usize, c.header_offsets.as_ptr() as usize))
                .collect();
            reused.sort_unstable();
            assert_eq!(reused, original);
            assert_eq!(state.region_cache.retained_bytes(), 0);
            super::release_survivor_reserve(&mut state);
        }
        assert_eq!(runtime().storage_allocator.attempts(), 0);
        eprintln!("sources={count} cycles=8 warm_storage_allocations=0 metadata_reallocations=0");
        state.region_cache.shrink_to(GC_TLAB_CHUNK_SIZE);
        assert_eq!(state.region_cache.retained_bytes(), GC_TLAB_CHUNK_SIZE);
        for _ in 0..super::super::region_cache::GC_REGION_CACHE_IDLE_SWEEPS {
            drop(state.region_cache.begin_sweep());
            assert_eq!(state.region_cache.retained_bytes(), GC_TLAB_CHUNK_SIZE);
        }
        drop(state.region_cache.begin_sweep());
        assert_eq!(state.region_cache.retained_bytes(), 0);
        drop(state);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal() };
    }
}

#[test]
fn empty_chunk_cache_preserves_epoch_readers_and_zeroes_reused_payloads() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let mut state = runtime().heap.lock().unwrap();
    assert!(super::admit_survivor_chunk(&mut state));
    let starts = state.survivor_reserve[0].mark_bitmap.bits.clone();
    starts.set(0);
    super::release_survivor_reserve(&mut state);
    assert_eq!(state.region_cache.retained_bytes(), 0);
    assert!(
        starts.contains(0),
        "cache rejection must not clear epoch-visible bits"
    );
    drop(starts);
    assert!(super::admit_survivor_chunk(&mut state));
    let marks = state.survivor_reserve[0].concurrent_marks.clone();
    marks.set(0);
    super::release_survivor_reserve(&mut state);
    assert_eq!(state.region_cache.retained_bytes(), 0);
    assert!(marks.contains(0));
    drop(marks);
    for start_map in [true, false] {
        assert!(super::admit_survivor_chunk(&mut state));
        let chunk = &mut state.survivor_reserve[0];
        chunk.mark_bitmap.bits.set(0);
        chunk.concurrent_marks.set(0);
        chunk.used = GC_HEADER_SIZE;
        let weak = if start_map {
            Arc::downgrade(&chunk.mark_bitmap.bits)
        } else {
            Arc::downgrade(&chunk.concurrent_marks)
        };
        let chunk = state.survivor_reserve.pop().unwrap();
        // SAFETY: This unindexed reserve contains no live object or raw mutator access.
        let rejected = unsafe { state.region_cache.retain_survivor(chunk, usize::MAX) }.unwrap();
        assert!(rejected.mark_bitmap.bits.contains(0));
        assert!(rejected.concurrent_marks.contains(0));
        assert!(weak.upgrade().unwrap().contains(0));
        assert_eq!(state.region_cache.retained_bytes(), 0);
        state.survivor_reserve.push(rejected);
        drop(weak);
        super::release_survivor_reserve(&mut state);
        assert_eq!(state.region_cache.retained_bytes(), GC_TLAB_CHUNK_SIZE);
        let chunk = state.region_cache.take_survivor().unwrap();
        assert_eq!(chunk.mark_bitmap.bits.count(), 0);
        assert_eq!(chunk.concurrent_marks.count(), 0);
        drop(tlab::ChunkStorage::from_cached(chunk));
    }
    for reuse in [true, false] {
        assert!(super::admit_survivor_chunk(&mut state));
        let chunk = &mut state.survivor_reserve[0];
        chunk.mark_bitmap.bits.set(1);
        chunk.concurrent_marks.set(1);
        chunk.used = GC_HEADER_SIZE;
        super::release_survivor_reserve(&mut state);
        assert_eq!(state.region_cache.retained_bytes(), GC_TLAB_CHUNK_SIZE);
        if reuse {
            assert!(super::admit_survivor_chunk(&mut state));
            let chunk = &state.survivor_reserve[0];
            assert_eq!(chunk.used, 0);
            assert_eq!(chunk.mark_bitmap.bits.count(), 0);
            assert_eq!(chunk.concurrent_marks.count(), 0);
            super::release_survivor_reserve(&mut state);
        }
        state.region_cache.shrink_to(0);
        assert_eq!(state.region_cache.retained_bytes(), 0);
    }
    for zeroed in [false, true] {
        assert!(super::admit_survivor_chunk(&mut state));
        let base = state.survivor_reserve[0].base;
        // SAFETY: The fixture exclusively owns the complete unexposed reserve.
        unsafe { base.write_bytes(0xa5, GC_TLAB_CHUNK_SIZE) };
        super::release_survivor_reserve(&mut state);
        let chunk = state.region_cache.take_survivor().unwrap();
        assert_eq!(chunk.base, base);
        drop(state);
        let storage = if zeroed {
            tlab::ChunkStorage::from_cached(chunk)
        } else {
            tlab::ChunkStorage::from_cached_initialized::<false>(chunk)
        };
        // SAFETY: The cache extent was fully initialized by the fixture and remains owned.
        let bytes = unsafe { std::slice::from_raw_parts(base, GC_TLAB_CHUNK_SIZE) };
        assert!(
            bytes
                .iter()
                .all(|byte| *byte == if zeroed { 0 } else { 0xa5 })
        );
        drop(storage);
        state = runtime().heap.lock().unwrap();
    }
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn nursery_allocator_evidence_survives_refill_retirement_and_expires_after_minor() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let mut owners: Vec<_> = (0..8).map(|_| tlab_state_for_test()).collect();
    let mut state = runtime().heap.lock().unwrap();
    for owner in &mut owners {
        let address = owner.as_ptr() as usize;
        // SAFETY: The mutator owns this initialized block at a stable address through
        // retirement and removal from this runtime.
        unsafe { register_tlab_state(&mut state, address) };
        allocate_tlab_chunk(&mut state, address).unwrap();
        // No object was installed: a zero cursor retires an empty extent.
        retire_tlab_locked(&mut state, address);
    }
    retire_all_tlabs_unindexed(&mut state);
    assert_eq!(state.young_allocators, 8);
    state.young_allocators = 0;
    state.minor_collections += 1;
    retire_all_tlabs_unindexed(&mut state);
    assert_eq!(state.young_allocators, 0);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn cached_empty_chunks_yield_to_hard_and_soft_memory_limits() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    let _stress = GcStressTestScope::normal();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
    let mut state = runtime().heap.lock().unwrap();
    for _ in 0..4 {
        assert!(super::admit_survivor_chunk(&mut state));
    }
    super::release_survivor_reserve(&mut state);
    assert_eq!(state.region_cache.retained_bytes(), 4 * GC_TLAB_CHUNK_SIZE);
    state.memory_limit_bytes = Some(GC_TLAB_CHUNK_SIZE);
    assert!(can_reserve(&mut state, GC_TLAB_CHUNK_SIZE));
    assert_eq!(state.region_cache.retained_bytes(), 0);
    assert!(super::admit_survivor_chunk(&mut state));
    super::release_survivor_reserve(&mut state);
    assert_eq!(state.region_cache.retained_bytes(), GC_TLAB_CHUNK_SIZE);
    state.memory_limit_bytes = None;
    state.soft_memory.set_limit(1);
    evict_region_cache_for(&mut state, 0);
    assert_eq!(state.region_cache.retained_bytes(), 0);
    assert!(super::admit_survivor_chunk(&mut state));
    super::release_survivor_reserve(&mut state);
    assert_eq!(state.region_cache.retained_bytes(), 0);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn private_minor_collectors_release_only_their_own_reserve_on_unwind() {
    std::thread::scope(|scope| {
        for externally_admitted in [false, true] {
            scope.spawn(crate::runtime::serving(move || {
                let owner =
                    crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
                let mut state = owner.gc.heap.lock().unwrap();
                if externally_admitted {
                    super::prepare_survivor_reserve(&mut state);
                }
                for unwind in [false, true] {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut stop = Default::default();
                        let collector = MinorCollector::new(
                            &owner,
                            &mut state,
                            std::sync::Arc::new(crate::gc::MinorRegistrySnapshot::default()),
                            &mut stop,
                        );
                        assert!(collector.state.survivor_reserve_active);
                        assert_eq!(collector.release_reserve_on_drop, !externally_admitted);
                        if unwind {
                            panic!("exercise private collector reserve cleanup");
                        }
                        drop(collector);
                    }));
                    assert_eq!(result.is_err(), unwind);
                    assert_eq!(state.survivor_reserve_active, externally_admitted);
                    assert!(state.survivor_reserve.is_empty());
                }
                if externally_admitted {
                    super::release_survivor_reserve(&mut state);
                }
                assert!(!state.survivor_reserve_active);
            }));
        }
    });
}

#[test]
fn minor_observations_follow_private_heap_owners() {
    std::thread::scope(|scope| {
        for count in [8, 64] {
            scope.spawn(crate::runtime::serving(move || {
                let first = crate::gc::GcState::default();
                let second = crate::gc::GcState::default();
                for _ in 0..count {
                    super::MinorObservation::page_query(&first.minor_observation);
                }
                super::MinorObservation::snapshot_keys(&first.minor_observation, count);
                assert_eq!(first.minor_observation.page_queries.get(), count);
                assert_eq!(first.minor_observation.snapshot_dedup_keys.get(), count);
                assert_eq!(second.minor_observation.page_queries.get(), 0);
                assert_eq!(second.minor_observation.snapshot_dedup_keys.get(), 0);
            }));
        }
    });
}

#[test]
fn private_survivor_admission_cleanup_keeps_other_owner_active() {
    let first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let rendezvous = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(crate::runtime::serving(|| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _admission = super::SurvivorAdmission::new(&first);
                rendezvous.wait();
                panic!("private admission unwind");
            }));
            assert!(result.is_err());
            assert!(!first.gc.heap.lock().unwrap().survivor_reserve_active);
            assert!(second.gc.heap.lock().unwrap().survivor_reserve_active);
            rendezvous.wait();
        }));
        scope.spawn(crate::runtime::serving(|| {
            let admission = super::SurvivorAdmission::new(&second);
            rendezvous.wait();
            rendezvous.wait();
            assert!(second.gc.heap.lock().unwrap().survivor_reserve_active);
            drop(admission);
            assert!(!second.gc.heap.lock().unwrap().survivor_reserve_active);
        }));
    });
}

#[test]
fn private_survivor_admission_charges_selected_native_budget() {
    use crate::gc::GC_TLAB_CHUNK_SIZE;
    use std::sync::atomic::Ordering;
    let first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    first.gc.native_accounting.bytes.store(1, Ordering::Relaxed);
    for owner in [&first, &second] {
        let mut state = owner.gc.heap.lock().unwrap();
        state.memory_limit_bytes = Some(GC_TLAB_CHUNK_SIZE);
        assert_eq!(
            super::admit_survivor_chunk_in(owner, &mut state),
            std::ptr::eq(owner, &second)
        );
        assert_eq!(
            state.survivor_reserve.len(),
            usize::from(std::ptr::eq(owner, &second))
        );
        super::release_survivor_reserve(&mut state);
    }
    assert_eq!(first.gc.native_accounting.bytes.load(Ordering::Relaxed), 1);
    assert_eq!(second.gc.native_accounting.bytes.load(Ordering::Relaxed), 0);
}

#[test]
fn minor_small_payload_copies_preserve_boundaries_and_bytes() {
    let _guard = isolated_runtime();
    // SAFETY: this isolated fixture owns every mutator and allocation.
    unsafe { reset_internal() };
    let tls = tlab_state_for_test();
    let sizes = [1usize, 8, 15, 16, 17, 23, 24, 25, 31, 32, 33, 64, 257];
    let mut roots = Vec::with_capacity(sizes.len());
    for (ordinal, &size) in sizes.iter().enumerate() {
        // SAFETY: the payload is scalar and this stable TLS belongs to the fixture.
        let payload = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, size as i64, 0) };
        assert!(!payload.is_null());
        for byte in 0..size {
            // SAFETY: this byte lies inside the newly allocated payload.
            unsafe {
                *payload.add(byte) = (ordinal as u8).wrapping_mul(19).wrapping_add(byte as u8)
            };
        }
        roots.push(payload);
    }
    let original = roots.clone();
    let registry = minor_registry_snapshot();
    let mut state = runtime().heap.lock().unwrap();
    retire_all_tlabs_unindexed(&mut state);
    let mut stop = Default::default();
    let collector = MinorCollector::new(crate::runtime::current(), &mut state, registry, &mut stop);
    collector.run(
        MinorRoots {
            slots: roots.iter_mut().map(|root| root as *mut *mut u8).collect(),
            values: Vec::new(),
        },
        Default::default(),
    );
    for (ordinal, (&size, &payload)) in sizes.iter().zip(&roots).enumerate() {
        assert_ne!(payload, original[ordinal], "size={size}");
        for byte in 0..size {
            // SAFETY: the collector rewrote each root to its live payload.
            let actual = unsafe { *payload.add(byte) };
            assert_eq!(
                actual,
                (ordinal as u8).wrapping_mul(19).wrapping_add(byte as u8),
                "size={size} byte={byte}"
            );
        }
    }
    drop(state);
    // SAFETY: no fixture pointer is accessed after this isolated reset.
    unsafe { reset_internal() };
}
