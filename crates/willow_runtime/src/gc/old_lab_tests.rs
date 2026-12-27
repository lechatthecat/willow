//! Focused old-LAB invariants: unindexed lookups, flushing,
//! allocation across mark closure and a pending sweep, and pruning of buffers
//! owned by exited threads.
use super::*;
use std::time::Instant;

/// Enables buffers for one test and restores its prior policy even on panic.
struct LabsOn(bool);

impl LabsOn {
    fn new() -> Self {
        Self(runtime().old_lab_policy.swap(true, Ordering::AcqRel))
    }
}

impl Drop for LabsOn {
    fn drop(&mut self) {
        runtime().old_lab_policy.store(self.0, Ordering::Release);
    }
}

fn indexed(state: &GcState, payload: *mut u8) -> bool {
    let object = find_old_region_object(state, payload as usize, false).expect("live object");
    let address = object.as_ptr() as usize;
    state.old_regions.iter().any(|region| {
        region.contains(address) && region.allocations.contains_key(&(address - region.start()))
    })
}

#[test]
fn pending_objects_are_found_by_exact_and_interior_lookup_until_flushed() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    let objects: Vec<_> = [8i64, 40, 200]
        .iter()
        .map(|&size| willow_alloc(size))
        .collect();
    assert_eq!(local_pending_for_test(), objects.len());
    {
        let state = runtime().heap.lock().unwrap();
        for &payload in &objects {
            assert!(!indexed(&state, payload), "still buffered");
            let exact = find_old_region_object(&state, payload as usize, false).unwrap();
            assert_eq!(exact.payload().as_ptr(), payload);
        }
        // The last object lies past every indexed one: the interior lookup
        // must fall back to the start bits.
        let last = *objects.last().unwrap();
        let interior = find_old_region_object(&state, last as usize + 100, true).unwrap();
        assert_eq!(interior.payload().as_ptr(), last);
        let first = find_old_region_object(&state, objects[0] as usize + 4, true).unwrap();
        assert_eq!(first.payload().as_ptr(), objects[0]);
    }
    {
        let mut state = runtime().heap.lock().unwrap();
        old_lab::flush_all(&mut state);
        for &payload in &objects {
            assert!(indexed(&state, payload));
        }
        let region = state
            .old_regions
            .iter()
            .find(|region| region.contains(objects[0] as usize))
            .unwrap();
        assert_eq!(region.active_labs, 1, "flush keeps the buffer active");
    }
    assert_eq!(local_pending_for_test(), 0);
    let expected: usize = [8usize, 40, 200]
        .iter()
        .map(|size| size + GC_HEADER_SIZE)
        .sum();
    assert_eq!(willow_gc_allocated_bytes() as usize, expected);
    // A following allocation still bumps in the same buffer.
    let next = willow_alloc(8);
    assert_eq!(local_pending_for_test(), 1);
    let (_, last_span) = span_for(200).unwrap();
    assert_eq!(next as usize, objects[2] as usize + last_span);
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn buffer_allocations_survive_mark_closure_and_a_pending_sweep() {
    let _guard = isolated_runtime();
    for (mark_size, sweep_size) in [
        (24, 32),
        (6408, 8200),
        (
            MAX_OBJECT_SPAN - GC_HEADER_SIZE,
            MAX_OBJECT_SPAN - GC_HEADER_SIZE,
        ),
    ] {
        for paced in [false, true] {
            for limit_kind in [0, 1, 2] {
                // SAFETY: The test controls its isolated runtime at this reset boundary; no other
                // mutator or subsequent access relies on the discarded heap.
                unsafe { reset_internal_for_test() };
                let _labs = LabsOn::new();
                {
                    let mut state = runtime().heap.lock().unwrap();
                    state.pacer.set_enabled_for_test(paced);
                    state.soft_memory = memory_control::Controller::default();
                    state.memory_limit_bytes = None;
                    if limit_kind == 1 {
                        state.soft_memory.set_limit(64 * 1024 * 1024);
                    }
                    if limit_kind == 2 {
                        state.memory_limit_bytes = Some(64 * 1024 * 1024);
                    }
                }
                let mut rooted = willow_alloc(16);
                // SAFETY: The initialized slot stays at this address until its registration is
                // popped; collection may rewrite it there.
                unsafe { willow_push_root(&raw mut rooted) };
                let (_, cycle) = root_handshake::begin().expect("no foreign root owner");
                // Publish region flags while the old cached LAB flag is still clear.
                sweep::publish_regions_concurrently(&cycle);
                // Allocated black while marking, from the buffer carved before the cycle.
                let during_mark = willow_alloc(mark_size as i64);
                assert!(local_pending_for_test() > 0);
                let mut consumer = cycle.queue.register_assist();
                while cycle.drain_worker(64, &mut Vec::new(), &mut consumer).0 > 0 {}
                drop(consumer);
                crate::gc::deterministic_remark_clock_for_test();
                let (_, plan) =
                    mark_closure::finish(&cycle, Instant::now()).expect("closes concurrently");
                assert_eq!(local_pending_for_test(), 0, "closure retires every buffer");
                assert!(cycle.is_marked(during_mark as usize));
                // The sweep is pending: a refilled buffer copies `sweep_pending`, and the
                // region visit must index this unmarked, unrooted object before freeing.
                // Cross the current goal while collection is already active: the pending
                // sweep, rather than allocation accounting, must determine policy timing.
                {
                    let mut state = runtime().heap.lock().unwrap();
                    state.threshold_bytes = 1;
                }
                let sweep_goal = 1;
                let during_sweep = willow_alloc(sweep_size as i64);
                assert_eq!(local_pending_for_test(), 1);
                {
                    let state = runtime().heap.lock().unwrap();
                    assert!(state.sweeping.is_some());
                    assert!(!indexed(&state, during_sweep));
                }
                assert_eq!(runtime().heap.lock().unwrap().threshold_bytes, sweep_goal);
                sweep::concurrent(plan);
                assert_eq!(runtime().heap.lock().unwrap().threshold_bytes, sweep_goal);
                {
                    let state = runtime().heap.lock().unwrap();
                    for payload in [rooted, during_mark] {
                        assert!(indexed(&state, payload), "captured objects remain indexed");
                    }
                    assert!(
                        find_old_region_object(&state, during_sweep as usize, false).is_some(),
                        "new extent remains visible through its published start bit"
                    );
                    assert!(
                        state
                            .old_regions
                            .iter()
                            .filter(|region| region.sweep_state.epoch != 0)
                            .all(|region| region.active_labs == 0)
                    );
                }
                let expected = [16usize, mark_size, sweep_size]
                    .iter()
                    .map(|size| size + GC_HEADER_SIZE)
                    .sum::<usize>();
                assert_eq!(willow_gc_allocated_bytes() as usize, expected);
                // The next cycle frees the two unrooted objects without accounting drift.
                willow_gc_collect();
                assert_eq!(willow_gc_allocated_bytes() as usize, 16 + GC_HEADER_SIZE);
                // SAFETY: The removed shadow-stack entries belong to this operation and their
                // slot storage is still live.
                unsafe { willow_pop_root() };
                willow_gc_collect();
                assert_eq!(willow_gc_allocated_bytes(), 0);
                // SAFETY: The test controls its isolated runtime at this reset boundary; no other
                // mutator or subsequent access relies on the discarded heap.
                unsafe { reset_internal_for_test() };
            }
        }
    }
}

#[test]
fn exited_thread_buffers_are_indexed_and_pruned() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    let mine = willow_alloc(8);
    let theirs = std::thread::spawn(crate::runtime::serving(|| willow_alloc(48) as usize))
        .join()
        .unwrap() as *mut u8;
    {
        let mut state = runtime().heap.lock().unwrap();
        assert_eq!(state.old_labs.len(), 2);
        assert!(!indexed(&state, theirs));
        let active: usize = state.old_regions.iter().map(|r| r.active_labs).sum();
        assert_eq!(active, 2);
        old_lab::flush_all(&mut state);
        assert_eq!(state.old_labs.len(), 1, "exited owner's record is dropped");
        assert!(indexed(&state, theirs));
        assert!(indexed(&state, mine));
        let active: usize = state.old_regions.iter().map(|r| r.active_labs).sum();
        assert_eq!(active, 1, "only the live owner's buffer stays active");
    }
    assert_eq!(
        willow_gc_allocated_bytes() as usize,
        8 + 48 + 2 * GC_HEADER_SIZE
    );
    willow_gc_collect();
    assert_eq!(willow_gc_allocated_bytes(), 0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

/// Clear environment overrides in a child without mutating process-wide env
/// while Rust tests may be running concurrently.
fn default_budgets_child() -> bool {
    const NAME: &str = "gc::old_lab::tests::default_budgets_complete_small_allocations_and_cap_full_buffer_recovery";
    if std::env::var("WILLOW_LAB_DEFAULT_CHILD").as_deref() == Ok("1") {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture"])
        .env("WILLOW_LAB_DEFAULT_CHILD", "1")
        .env_remove("WILLOW_GC_REMARK_MAX_SLOTS")
        .env_remove("WILLOW_GC_REMARK_MAX_BYTES")
        .env_remove("WILLOW_GC_REMARK_MAX_WORK_NS")
        .output()
        .unwrap();
    print!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn default_budgets_complete_small_allocations_and_cap_full_buffer_recovery() {
    if !default_budgets_child() {
        return;
    }
    let _guard = isolated_runtime();
    for count in [1, 128, 4096, OLD_LAB_BYTES / GC_HEADER_SIZE] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let _labs = LabsOn::new();
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let payload = if count == OLD_LAB_BYTES / GC_HEADER_SIZE {
            0
        } else {
            8
        };
        let mut root = std::ptr::null_mut();
        for index in 0..count {
            if payload == 0 {
                let object = willow_alloc(0);
                if index == 0 {
                    root = object;
                }
            } else {
                let object = willow_alloc_typed(payload, 1);
                // SAFETY: The live object's trace layout reserves these aligned pointer slots.
                unsafe {
                    store_gc_reference(object.cast(), root);
                }
                root = object;
            }
        }
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut root) };
        assert_eq!(local_pending_for_test(), count);
        willow_gc_collect();
        let stops = crate::gc_telemetry::stops::snapshot_stops();
        assert_eq!(stops.by_reason[0].work.metadata_objects, 0);
        let remark_indexed = stops.by_reason[1].work.metadata_objects;
        if count <= 128 {
            // The slot and byte budgets cover small buffers; only the 1 ms
            // work budget can end remark early, on a slow or preempted host.
            assert!(remark_indexed <= count as u64);
        } else {
            assert!(remark_indexed < count as u64);
        }
        assert_eq!(stops.by_reason[1].work.swept_objects, 0);
        if remark_indexed < count as u64 {
            // Overflowing (or time-cut) buffers continue in classified bounded
            // Recovery slices; each slice stays within the fixed recovery
            // reserve. Each remaining entry costs two slots, so full slices
            // need ceil(2 * remaining / RECOVERY_SLOTS) stops. The 1 ms work
            // budget can end slices early on slow hosts, so allow a constant
            // factor, which still rejects per-object Recovery stops.
            let remaining = count as u64 - remark_indexed;
            let slices = (2 * remaining).div_ceil(mark_closure::RECOVERY_SLOTS);
            let recovery_cap = 4 * slices + 4;
            assert!(
                (1..=recovery_cap).contains(&stops.by_reason[3].requests),
                "overflowing buffers use bounded Recovery slices: {} > {recovery_cap}",
                stops.by_reason[3].requests
            );
            assert!(
                stops.by_reason[1].requests + stops.by_reason[3].requests
                    <= (mark_closure::MAX_REMARK_ROUNDS - 1) as u64 + recovery_cap
            );
            for sample in runtime()
                .wait_observation
                .recovery_samples
                .lock()
                .unwrap()
                .iter()
            {
                assert!(sample[0] <= mark_closure::RECOVERY_SLOTS);
                assert!(sample[1] <= mark_closure::RECOVERY_BYTES);
            }
        } else {
            assert_eq!(
                stops.by_reason[3].requests, 0,
                "small buffers complete normally"
            );
        }
        assert_eq!(local_pending_for_test(), 0);
        let expected_live = if payload == 0 {
            GC_HEADER_SIZE as i64
        } else {
            count as i64 * (GC_HEADER_SIZE as i64 + payload)
        };
        assert_eq!(willow_gc_allocated_bytes(), expected_live);
        assert!(stops.by_reason[1].requests <= (mark_closure::MAX_REMARK_ROUNDS - 1) as u64);
        println!(
            "default_lab pending_entries={count} root_count=1 initial_metadata_objects=0 remark_metadata_objects={} remark_metadata_bytes={} remark_stops={} recovery_stops={} normal_stopped_sweep=0 max_slots=4096 max_bytes=1048576 max_work_ns=1000000",
            stops.by_reason[1].work.metadata_objects,
            stops.by_reason[1].work.metadata_bytes,
            stops.by_reason[1].requests,
            stops.by_reason[3].requests
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
        willow_gc_collect(); // Includes empty retired owner records.
        assert_eq!(willow_gc_allocated_bytes(), 0);
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn bounded_retirement_fake_clock_keeps_prefix_and_indexes_each_entry_once() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
    let objects: Vec<_> = [1, 8, 17, 40, 200]
        .into_iter()
        .map(|size| willow_alloc(size))
        .collect();
    let total: usize = objects
        .iter()
        .map(|&value| HeapObject::from_payload(GcPayload::from_raw(value).unwrap()).size())
        .sum();
    let mut state = runtime().heap.lock().unwrap();
    let mut work = crate::gc_telemetry::stops::StopWorkV2::default();
    let now = std::cell::Cell::new(0);
    let mut budget = old_cycle::RemarkBudget::new(100, 10000, 4, 0);
    assert!(!retire_bounded_with_clock(
        runtime(),
        &mut state,
        &mut budget,
        &mut work,
        || {
            let time = now.get();
            now.set(time + 1);
            time
        }
    ));
    assert_eq!(work.metadata_objects, 2);
    assert!(indexed(&state, objects[0]) && indexed(&state, objects[1]));
    assert!(!indexed(&state, objects[2]));
    assert_eq!(
        state
            .old_regions
            .iter()
            .map(|r| r.active_labs)
            .sum::<usize>(),
        0
    );
    LOCAL.with(|lab| assert_eq!(lab.inner.lock().unwrap().pending_index, 2));
    for completed in 3..=5 {
        let mut budget = old_cycle::RemarkBudget::new(3, 1000, 100, 0);
        let finished =
            retire_bounded_with_clock(runtime(), &mut state, &mut budget, &mut work, || 0);
        assert_eq!(finished, completed == 5);
        assert_eq!(work.metadata_objects, completed);
        assert_eq!(
            state
                .old_regions
                .iter()
                .map(|r| r.allocations.len())
                .sum::<usize>(),
            completed as usize
        );
    }
    assert_eq!(
        state
            .old_regions
            .iter()
            .map(|r| r.live_bytes)
            .sum::<usize>(),
        total
    );
    assert_eq!(state.allocated_bytes, total);
    assert_eq!(state.total_allocs, 5);
    let mut budget = old_cycle::RemarkBudget::new(1, 1, 1, 0);
    assert!(
        retire_bounded_with_clock(runtime(), &mut state, &mut budget, &mut work, || 0),
        "empty retired record has no carve charge"
    );
    assert_eq!(work.metadata_objects, 5);
    println!(
        "partial_retirement entries=5 fake_time_yield_after=2 slot_chunk_entries=1 indexed_visits=5 prefix_moves=0 duplicates=0"
    );
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn partial_retirement_refill_flushes_only_remaining_suffix_without_double_accounting() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
    let objects: Vec<_> = [1, 8, 17, 40, 200]
        .into_iter()
        .map(|size| willow_alloc(size))
        .collect();
    let mut state = runtime().heap.lock().unwrap();
    let mut work = crate::gc_telemetry::stops::StopWorkV2::default();
    let mut budget = old_cycle::RemarkBudget::new(3, 1000, 100, 0);
    assert!(!retire_bounded_with_clock(
        runtime(),
        &mut state,
        &mut budget,
        &mut work,
        || 0
    ));
    assert_eq!(work.metadata_objects, 1);
    let first_live = state
        .old_regions
        .iter()
        .map(|r| r.live_bytes)
        .sum::<usize>();
    assert_eq!(first_live, GC_HEADER_SIZE + 1);
    drop(state);
    let next = willow_alloc(8); // Forces suffix flush and a fresh carve.
    let mut state = runtime().heap.lock().unwrap();
    flush_all(&mut state);
    for object in objects.iter().copied().chain([next]) {
        assert!(indexed(&state, object));
    }
    assert_eq!(state.total_allocs, 6);
    let expected = GC_HEADER_SIZE
        + 8
        + [1usize, 8, 17, 40, 200]
            .iter()
            .map(|n| GC_HEADER_SIZE + n)
            .sum::<usize>();
    assert_eq!(state.allocated_bytes, expected);
    assert_eq!(
        state
            .old_regions
            .iter()
            .map(|r| r.live_bytes)
            .sum::<usize>(),
        expected
    );
    assert_eq!(
        state
            .old_regions
            .iter()
            .map(|r| r.allocations.len())
            .sum::<usize>(),
        6
    );
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn threshold_policy_old_lab_pressure_matrix() {
    let _guard = isolated_runtime();
    for paced in [false, true] {
        for limit_kind in [0, 1, 2] {
            for count in [1usize, 128, 4096] {
                // SAFETY: The test controls its isolated runtime at this reset boundary; no
                // other mutator or subsequent access relies on the discarded heap.
                unsafe { reset_internal_for_test() };
                let _labs = LabsOn::new();
                {
                    let mut state = runtime().heap.lock().unwrap();
                    state.pacer.set_enabled_for_test(paced);
                    state.threshold_bytes = usize::MAX;
                    state.pacer_trigger = usize::MAX as u64;
                    state.soft_memory = memory_control::Controller::default();
                    state.memory_limit_bytes = None;
                }
                for _ in 0..count {
                    assert!(!willow_alloc(8).is_null());
                }
                let goal = {
                    let mut state = runtime().heap.lock().unwrap();
                    // Merge real pending LAB counters after setting a crossed
                    // goal: neither bytes-only nor full publication may grow it.
                    state.threshold_bytes = 1;
                    state.pacer_trigger = 1;
                    if limit_kind == 1 {
                        state.soft_memory.set_limit(1);
                    } else if limit_kind == 2 {
                        state.memory_limit_bytes = Some(1);
                    }
                    sync_bytes_in(runtime(), &mut state);
                    assert_eq!(state.threshold_bytes, 1);
                    flush_all(&mut state);
                    assert_eq!(state.threshold_bytes, 1);
                    assert_eq!(state.total_allocs, count as u64);
                    assert_eq!(state.allocated_bytes, count * (GC_HEADER_SIZE + 8));
                    state.threshold_bytes
                };
                assert!(
                    allocation_should_collect_with_sync_in(crate::runtime::current(), true),
                    "paced={paced} limit={limit_kind} count={count}"
                );
                assert_eq!(runtime().heap.lock().unwrap().threshold_bytes, goal);
                println!(
                    "threshold_matrix paced={paced} limit={limit_kind} objects={count} goal_writes_during_publication=0"
                );
            }
        }
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn foreign_owner_progress_sampling_does_not_index_pending_objects() {
    let _guard = isolated_runtime();
    for count in [1, 16, 256] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let _labs = LabsOn::new();
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        for _ in 0..count {
            willow_alloc(8);
        }
        let pending = local_pending_for_test();
        let first = gc_progress();
        for _ in 0..16 {
            assert_eq!(
                gc_progress().allocation_bytes_since_success,
                first.allocation_bytes_since_success
            );
            assert_eq!(local_pending_for_test(), pending);
        }
        assert_eq!(
            first.allocation_bytes_since_success,
            count * (GC_HEADER_SIZE as u64 + 8)
        );
        println!(
            "objects={count} snapshots=17 additional_indexed_objects=0 allocation_bytes={}",
            first.allocation_bytes_since_success
        );
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }
}

#[test]
fn cumulative_allocation_bytes_merge_old_lab_without_indexing() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    for count in [1, 8, 64, 512] {
        let before = willow_gc_total_allocated_bytes();
        for _ in 0..count {
            willow_alloc(8);
        }
        let pending = local_pending_for_test();
        let expected = before + count * (GC_HEADER_SIZE + 8) as i64;
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
        assert_eq!(
            local_pending_for_test(),
            pending,
            "bytes reader must not index objects"
        );
        assert_eq!(
            crate::gc_telemetry::snapshot().counters.allocation_bytes,
            expected as u64
        );
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0);
        assert_eq!(willow_gc_total_allocated_bytes(), expected);
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn bounded_retirement_registry_resume_scales_without_prefix_visits() {
    let _guard = isolated_runtime();
    let _labs = LabsOn::new();
    for count in [1, 16, 257] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let owners: Vec<_> = (0..count)
            .map(|_| {
                std::thread::spawn(crate::runtime::serving(|| {
                    let object = willow_alloc(8) as usize;
                    (object, LOCAL.with(Arc::clone))
                }))
                .join()
                .unwrap()
            })
            .collect();
        let mut state = runtime().heap.lock().unwrap();
        let mut work = crate::gc_telemetry::stops::StopWorkV2::default();
        let checks = std::cell::Cell::new(0);
        let mut rounds = 0;
        loop {
            rounds += 1;
            assert!(rounds <= count + 1);
            let before = work.metadata_objects;
            let done = retire_bounded_with_clock(
                runtime(),
                &mut state,
                &mut old_cycle::RemarkBudget::new(3, 1024, 10, 0),
                &mut work,
                || {
                    checks.set(checks.get() + 1);
                    0
                },
            );
            assert!(work.metadata_objects - before <= 1);
            if done {
                break;
            }
        }
        assert_eq!(work.metadata_objects, count as u64);
        assert!(checks.get() <= 4 * count + 1);
        for &(object, _) in &owners {
            assert!(indexed(&state, object as *mut u8));
        }
        println!(
            "old_lab_registry owners={count} rounds={rounds} metadata_objects={} budget_checks={}",
            work.metadata_objects,
            checks.get()
        );
        drop(state);
        drop(owners);
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn bounded_retirement_fifo_keeps_refilled_prefix_behind_pending_owner() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
    let first = willow_alloc(8);
    let (second, owner) = std::thread::spawn(crate::runtime::serving(|| {
        (willow_alloc(8) as usize, LOCAL.with(Arc::clone))
    }))
    .join()
    .unwrap();
    let mut work = crate::gc_telemetry::stops::StopWorkV2::default();
    {
        let mut state = runtime().heap.lock().unwrap();
        assert!(!retire_bounded_with_clock(
            runtime(),
            &mut state,
            &mut old_cycle::RemarkBudget::new(3, 1024, 10, 0),
            &mut work,
            || 0
        ));
        assert!(indexed(&state, first));
        assert!(!indexed(&state, second as *mut u8));
    }
    let third = willow_alloc(8); // Reactivates record zero, behind record one.
    let mut state = runtime().heap.lock().unwrap();
    assert!(!retire_bounded_with_clock(
        runtime(),
        &mut state,
        &mut old_cycle::RemarkBudget::new(3, 1024, 10, 0),
        &mut work,
        || 0
    ));
    assert!(indexed(&state, second as *mut u8));
    assert!(!indexed(&state, third));
    drop(owner);
    // Prune the completed peer while another owner remains pending.
    prune(&mut state);
    assert!(retire_bounded_with_clock(
        runtime(),
        &mut state,
        &mut old_cycle::RemarkBudget::new(3, 1024, 10, 0),
        &mut work,
        || 0
    ));
    assert!(indexed(&state, third));
    assert_eq!(work.metadata_objects, 3);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn bounded_retirement_pending_key_follows_pruned_record_swap() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
    let owner = std::thread::spawn(crate::runtime::serving(|| {
        willow_alloc(8);
        LOCAL.with(Arc::clone)
    }))
    .join()
    .unwrap();
    let local = willow_alloc(8);
    let mut state = runtime().heap.lock().unwrap();
    let mut work = crate::gc_telemetry::stops::StopWorkV2::default();
    assert!(!retire_bounded_with_clock(
        runtime(),
        &mut state,
        &mut old_cycle::RemarkBudget::new(3, 1024, 10, 0),
        &mut work,
        || 0
    ));
    assert_eq!(state.old_lab_pending.front(), Some(1));
    drop(owner);
    prune(&mut state);
    assert_eq!(state.old_labs.len(), 1);
    assert_eq!(state.old_lab_pending.front(), Some(0));
    assert!(retire_bounded_with_clock(
        runtime(),
        &mut state,
        &mut old_cycle::RemarkBudget::new(3, 1024, 10, 0),
        &mut work,
        || 0
    ));
    assert!(indexed(&state, local));
    assert_eq!(work.metadata_objects, 2);
    drop(state);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn old_lab_policy_is_owned_and_constant_policy_skips_lookup() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    assert!(!RuntimeAllocationPolicy::enabled(|| &first.old_lab_policy));
    assert!(!RuntimeAllocationPolicy::enabled(|| &second.old_lab_policy));
    first.old_lab_policy.store(true, Ordering::Release);
    assert!(RuntimeAllocationPolicy::enabled(|| &first.old_lab_policy));
    assert!(!RuntimeAllocationPolicy::enabled(|| &second.old_lab_policy));
    assert!(<()>::enabled(|| panic!(
        "constant policy must not resolve the GC owner"
    )));
}

#[test]
fn old_lab_scoped_override_restores_nested_and_unwound_policy() {
    let _guard = isolated_runtime();
    assert!(!enabled());
    let outer = LabsOn::new();
    assert!(enabled());
    let unwound = std::panic::catch_unwind(|| {
        let _inner = LabsOn::new();
        assert!(enabled());
        panic!("unwind scoped old-LAB policy");
    });
    assert!(unwound.is_err());
    assert!(enabled());
    drop(outer);
    assert!(!enabled());
}

#[test]
fn private_old_lab_accounting_consumes_only_owner_headroom() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    first.headroom.policy.store(100, Ordering::Release);
    second.headroom.policy.store(200, Ordering::Release);
    let mut state = first.heap.lock().unwrap();
    add_counts(&first, &mut state, 32, 2);
    assert_eq!(first.headroom.policy.load(Ordering::Acquire), 68);
    assert_eq!(second.headroom.policy.load(Ordering::Acquire), 200);
    assert_eq!(state.total_allocated_bytes, 32);
    assert_eq!(state.total_allocs, 2);
    assert_eq!(state.old_region_allocations, 2);
}

#[test]
fn private_old_lab_flush_and_prune_account_once() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    first.headroom.policy.store(100, Ordering::Release);
    second.headroom.policy.store(200, Ordering::Release);
    let lab = Arc::new(OldLab {
        inner: Mutex::new(Inner {
            descriptors: layouts::DescriptorCache::default(),
            active: false,
            region: 0,
            base: 0,
            cursor: 0,
            limit: 0,
            reused: false,
            sweep_pending: false,
            starts: None,
            marks: None,
            pending: Vec::new(),
            pending_index: 0,
            pending_live: 0,
        }),
        bytes: AtomicU64::new(32),
        objects: AtomicU64::new(2),
    });
    let mut state = first.heap.lock().unwrap();
    state.old_labs.push(OldLabRecord {
        lab: Arc::clone(&lab),
        observed_bytes: 0,
        observed_objects: 0,
    });
    flush_all_in(&first, &mut state);
    assert_eq!(state.old_labs.len(), 1);
    assert_eq!(state.total_allocated_bytes, 32);
    assert_eq!(state.total_allocs, 2);
    assert_eq!(first.headroom.policy.load(Ordering::Acquire), 68);
    lab.bytes.store(48, Ordering::Release);
    lab.objects.store(3, Ordering::Release);
    drop(lab);
    flush_all_in(&first, &mut state);
    assert!(state.old_labs.is_empty());
    flush_all_in(&first, &mut state);
    assert_eq!(state.total_allocated_bytes, 48);
    assert_eq!(state.total_allocs, 3);
    assert_eq!(first.headroom.policy.load(Ordering::Acquire), 52);
    assert_eq!(second.headroom.policy.load(Ordering::Acquire), 200);
}

#[test]
fn cold_frame_samples_buy_runway_without_changing_single_main_or_array_budgets() {
    let _guard = isolated_runtime();
    for frames in [false, true] {
        for count in [1usize, 1024, 8192] {
            // SAFETY: Each iteration drops every root before resetting its private runtime.
            unsafe { reset_internal_for_test() };
            let _labs = LabsOn::new();
            let mut roots = Vec::with_capacity(count);
            for _ in 0..count {
                let kind = if frames {
                    GcObjectKind::AsyncFrame
                } else {
                    GcObjectKind::ArrayBuffer
                };
                // SAFETY: The zeroed 128-byte payload contains no references or native fields.
                let object = unsafe { willow_alloc_with_layout(kind, 0, 128, 0) };
                assert!(!object.is_null());
                roots.push(crate::gc::GcRootHandle::new(object));
            }
            let stats = crate::gc_telemetry::snapshot();
            if frames && count == 8192 {
                assert_eq!(stats.major_cycles, 0);
                assert!(stats.heap.major_trigger_bytes >= 16 * 1024 * 1024);
            } else if count == 1 {
                assert!(stats.heap.major_trigger_bytes <= 1024 * 1024);
            } else if !frames && count == 8192 {
                assert!(stats.major_cycles >= 1);
            }
            assert_eq!(stats.minor_cycles, 0);
            assert_eq!(
                stats.heap.minor_trigger_bytes,
                nursery::initial_budget() as u64
            );
            println!(
                "cold_sample frames={frames} count={count} allocated={} major={} minor={}",
                stats.counters.allocation_bytes, stats.major_cycles, stats.minor_cycles
            );
            drop(roots);
        }
    }
    // SAFETY: Every root and fixture allocation is dead before the final reset.
    unsafe { reset_internal_for_test() };
}

#[test]
fn cold_frame_runway_follows_actual_peer_allocation_and_stays_bounded() {
    let _guard = isolated_runtime();
    for peers in [1usize, 4, 16] {
        // SAFETY: Previous worker joins and root drops leave this runtime exclusively owned.
        unsafe { reset_internal_for_test() };
        let _labs = LabsOn::new();
        let main_frame = crate::async_frame::willow_async_frame_alloc(1, 0).cast::<u8>();
        let main_root = GcRootHandle::new(main_frame);
        assert!(crate::gc_telemetry::snapshot().heap.major_trigger_bytes <= 1024 * 1024);
        for _ in 0..peers {
            std::thread::spawn(crate::runtime::serving(|| {
                let roots: Vec<_> = (0..16384)
                    .map(|_| {
                        let frame = crate::async_frame::willow_async_frame_alloc(1, 0).cast::<u8>();
                        GcRootHandle::new(frame)
                    })
                    .collect();
                let stats = crate::gc_telemetry::snapshot();
                assert_eq!(stats.major_cycles, 0);
                assert_eq!(stats.minor_cycles, 0);
                assert!(stats.heap.major_trigger_bytes >= 16 * 1024 * 1024);
                drop(roots);
            }))
            .join()
            .unwrap();
        }
        assert_eq!(
            runtime().heap.lock().unwrap().threshold_bytes,
            32 * 1024 * 1024
        );
        drop(main_root);
    }
    // SAFETY: All peer threads joined and all roots were removed.
    unsafe { reset_internal_for_test() };
}

#[test]
fn medium_buffer_array_copies_preserve_scalar_reference_and_pair_storage() {
    let _guard = isolated_runtime();
    for mode in 0..7 {
        for count in [0, 1, 800, 1600] {
            // SAFETY: The previous iteration released its roots and no pointers escape.
            unsafe { reset_internal_for_test() };
            let _labs = LabsOn::new();
            let flags = if mode < 4 {
                willow_abi::array_layout::storage_flags([1, 2, 4, 8][mode], false)
            } else {
                1
            };
            // SAFETY: Flags select scalar packed storage or full-width references.
            let source = GcRootHandle::new(unsafe { crate::array::willow_array_new(0, flags) });
            for value in 0..count {
                let scalar = (value % 127) as i64;
                let element = if mode < 4 {
                    scalar
                } else {
                    let pair = willow_alloc_typed(16, 0);
                    // SAFETY: Fresh 16-byte scalar payload has two aligned words.
                    unsafe {
                        pair.cast::<i64>().write(scalar);
                        pair.cast::<i64>().add(1).write(-scalar);
                    }
                    pair as i64
                };
                poison_unused_lab_tail();
                // SAFETY: Source is rooted and each element matches its selected layout.
                // Pair variants receive fresh, exclusive two-word boxes.
                unsafe {
                    match mode {
                        5 => crate::array::willow_array_push_scalar_pairs(source.load(), element),
                        6 => crate::array::willow_array_push_owned_pair(source.load(), element),
                        _ => crate::array::willow_array_push(source.load(), element),
                    }
                }
            }
            poison_unused_lab_tail();
            // SAFETY: Rooted source contains the scalar/reference or pair representation.
            let copy = GcRootHandle::new(unsafe {
                if mode >= 5 {
                    crate::array::willow_array_copy_scalar_pairs(source.load())
                } else {
                    crate::array::willow_array_copy(source.load())
                }
            });
            drop(source);
            willow_gc_collect();
            for value in 0..count {
                // SAFETY: Copy remains rooted; index is within its original length.
                let actual = unsafe { crate::array::willow_array_get(copy.load(), value as i64) };
                let expected = (value % 127) as i64;
                if mode < 4 {
                    assert_eq!(actual, expected);
                } else {
                    // SAFETY: Reference storage retains the initialized two-word box.
                    unsafe {
                        assert_eq!((actual as *const i64).read(), expected);
                        assert_eq!((actual as *const i64).add(1).read(), -expected);
                    }
                }
            }
            drop(copy);
            willow_gc_collect();
            assert_eq!(willow_gc_allocated_bytes(), 0, "mode={mode} count={count}");
        }
    }
}

#[test]
fn medium_buffer_graph_depth_fanout_and_retained_metadata_are_bounded() {
    let _guard = isolated_runtime();
    for depth in [1, 4, 16] {
        for fanout in [1, 4, 16] {
            // SAFETY: No pointer escapes its iteration; previous roots were dropped.
            unsafe { reset_internal_for_test() };
            let _labs = LabsOn::new();
            {
                let mut state = runtime().heap.lock().unwrap();
                state.threshold_bytes = usize::MAX;
                state.pacer_trigger = u64::MAX;
            }
            let mut previous = Vec::<*mut u8>::new();
            let mut nodes = Vec::new();
            for _ in 0..depth {
                let mut next = Vec::new();
                for _ in 0..fanout {
                    let object = willow_alloc_typed(8192, (1 << fanout) - 1);
                    for (slot, &child) in previous.iter().enumerate() {
                        // SAFETY: The first fanout aligned words match the tracing mask.
                        unsafe { object.cast::<*mut u8>().add(slot).write(child) };
                    }
                    next.push(object);
                    nodes.push(object);
                }
                previous = next;
            }
            let top = willow_alloc_typed(8192, (1 << fanout) - 1);
            for (slot, &child) in previous.iter().enumerate() {
                // SAFETY: Top reserves and traces these initialized pointer slots.
                unsafe { top.cast::<*mut u8>().add(slot).write(child) };
            }
            let root = GcRootHandle::new(top);
            let span = span_for(8192).unwrap().1;
            LOCAL.with(|lab| {
                let inner = lab.inner.lock().unwrap();
                assert!(inner.pending.len() <= OLD_LAB_BYTES / span);
                assert!(inner.pending.capacity() <= (OLD_LAB_BYTES / span).next_power_of_two());
            });
            let expected = (depth * fanout + 1) * (8192 + GC_HEADER_SIZE);
            assert_eq!(willow_gc_allocated_bytes() as usize, expected);
            willow_gc_collect();
            assert_eq!(willow_gc_allocated_bytes() as usize, expected);
            {
                let state = runtime().heap.lock().unwrap();
                assert_eq!(
                    state
                        .old_regions
                        .iter()
                        .map(|r| r.allocations.len())
                        .sum::<usize>(),
                    nodes.len() + 1
                );
                for node in nodes {
                    assert!(find_old_region_object(&state, node as usize, false).is_some());
                }
            }
            drop(root);
            willow_gc_collect();
            assert_eq!(willow_gc_allocated_bytes(), 0);
            eprintln!(
                "depth={depth} fanout={fanout} objects={} retained_bytes={expected} after_release=0",
                depth * fanout + 1
            );
        }
    }
}

#[test]
fn medium_pending_interior_lookup_covers_the_entire_payload() {
    let _guard = isolated_runtime();
    for size in [4096usize, 6408, MAX_OBJECT_SPAN - GC_HEADER_SIZE] {
        // SAFETY: isolated fixture owns all heap state, no retained pointers.
        unsafe { reset_internal_for_test() };
        let _labs = LabsOn::new();
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        // SAFETY: both objects contain only scalar bytes and have no hooks.
        let prefix = unsafe { allocate_old_in(crate::runtime::current(), 0, 0, 8, 0) };
        assert!(!prefix.is_null());
        // SAFETY: scalar payload, valid bounded allocation size.
        let payload = unsafe { allocate_old_in(crate::runtime::current(), 0, 0, size as i64, 0) };
        assert!(!payload.is_null());
        for flushed in [false, true] {
            let mut state = runtime().heap.lock().unwrap();
            if flushed {
                flush_all(&mut state);
            }
            assert_eq!(indexed(&state, payload), flushed);
            for offset in [0, 1, size / 2, size - 1] {
                let object = find_old_region_object(&state, payload as usize + offset, true)
                    .expect("every interior byte resolves before and after publication");
                assert_eq!(object.payload().as_ptr(), payload);
            }
            assert!(find_old_region_object(&state, payload as usize + size, true).is_none());
            assert!(find_old_region_object(&state, payload as usize - 1, true).is_none());
        }
    }
    // SAFETY: no fixture pointers remain in use.
    unsafe { reset_internal_for_test() };
}

#[test]
fn pending_index_batches_preserve_existing_entries_and_reject_collisions() {
    for count in [0usize, 1, 4, 40, 128, 1024] {
        for existing in [false, true] {
            let mut target = BTreeMap::new();
            if existing {
                for i in 0..count {
                    target.insert(i * 32 + 16, 16);
                }
            }
            let batch: Vec<_> = (0..count).map(|i| (i * 32, 16)).collect();
            index_pending(&mut target, &batch);
            assert_eq!(target.len(), count * if existing { 2 } else { 1 });
            for (offset, span) in &batch {
                assert_eq!(target.get(offset), Some(span));
            }
        }
    }
    for batch in [
        vec![(8, 8), (8, 16)],
        vec![(16, 8), (8, 8)],
        vec![(0, 8), (24, 99)],
        vec![(24, 99)],
    ] {
        let mut target = BTreeMap::from([(24, 8)]);
        let original = target.clone();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| index_pending(
                &mut target,
                &batch
            )))
            .is_err()
        );
        assert_eq!(target, original);
    }
}

// Poison only exclusively reserved, unpublished capacity; no existing object is touched.
fn poison_unused_lab_tail() {
    LOCAL.with(|lab| {
        let inner = lab.inner.lock().unwrap();
        if inner.active {
            // SAFETY: The lab owns this unpublished interval exclusively under its mutex.
            unsafe {
                std::ptr::write_bytes(
                    (inner.base + inner.cursor) as *mut u8,
                    0xa5,
                    inner.limit - inner.cursor,
                )
            };
        }
    });
}

#[test]
fn initialized_prefix_preserves_zero_contract_and_untouched_capacity() {
    let _guard = isolated_runtime();
    // SAFETY: Isolated test has no live managed pointers at reset.
    unsafe { reset_internal_for_test() };
    let _labs = LabsOn::new();
    for size in [64, 6408, MAX_OBJECT_SPAN - GC_HEADER_SIZE] {
        for prefix in [0, 1, 8, size] {
            // Refill first so poisoning necessarily covers the next allocation.
            let first = willow_alloc(8);
            assert!(!first.is_null());
            {
                let mut state = runtime().heap.lock().unwrap();
                old_lab::retire_all_in(runtime(), &mut state);
            }
            assert!(!willow_alloc(8).is_null());
            poison_unused_lab_tail();
            // SAFETY: Scalar mask-zero payload has no hooks or traced references. Test reads
            // only the required prefix and the tail that this fixture explicitly initialized.
            let ptr = unsafe {
                alloc_with_zeroed_prefix(GcObjectKind::ArrayBuffer, 0, size as i64, 0, prefix)
            };
            assert!(!ptr.is_null());
            // SAFETY: The test poisoned the complete carve before this allocation.
            let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
            assert!(bytes[..prefix].iter().all(|&b| b == 0));
            assert!(bytes[prefix..].iter().all(|&b| b == 0xa5));
            eprintln!(
                "prefix initialization capacity={size} zeroed={prefix} untouched={}",
                size - prefix
            );
        }
    }
    poison_unused_lab_tail();
    let ordinary = willow_alloc(6408);
    assert!(
        // SAFETY: The ordinary allocator promises complete zero initialization.
        unsafe { std::slice::from_raw_parts(ordinary, 6408) }
            .iter()
            .all(|&b| b == 0)
    );
    for size in [MAX_OBJECT_SPAN - GC_HEADER_SIZE + 1, MAX_OBJECT_SPAN * 2] {
        // SAFETY: Mask-zero scalar payload; conservative direct fallback fully initializes it.
        let ptr =
            unsafe { alloc_with_zeroed_prefix(GcObjectKind::ArrayBuffer, 0, size as i64, 0, 8) };
        assert!(
            // SAFETY: The direct allocation fallback retains full clearing.
            unsafe { std::slice::from_raw_parts(ptr, size) }
                .iter()
                .all(|&b| b == 0)
        );
    }
    let allocated = willow_gc_allocated_bytes();
    assert!(
        std::panic::catch_unwind(|| {
            // SAFETY: Invalid extent is rejected before allocating or exposing any pointer.
            unsafe { alloc_with_zeroed_prefix(GcObjectKind::ArrayBuffer, 0, 8, 0, 9) };
        })
        .is_err()
    );
    assert_eq!(willow_gc_allocated_bytes(), allocated);
    // SAFETY: No pointer from this test is used after reset.
    unsafe { reset_internal_for_test() };
}

#[test]
fn prefix_array_bulk_initialization_and_zero_construction_survive_poison() {
    let _guard = isolated_runtime();
    for mode in 0..6 {
        for count in [1, 800, 1600] {
            // SAFETY: No pointer escapes an iteration.
            unsafe { reset_internal_for_test() };
            let _labs = LabsOn::new();
            let flags = if mode < 4 {
                willow_abi::array_layout::storage_flags([1, 2, 4, 8][mode], false)
            } else {
                1
            };
            assert!(!willow_alloc(8).is_null());
            poison_unused_lab_tail();
            let zeros = GcRootHandle::new(crate::array::new_old_array(count, flags));
            for i in 0..count {
                assert_eq!(
                    // SAFETY: The rooted constructor exposes exactly count initialized zero slots.
                    unsafe { crate::array::willow_array_get(zeros.load(), i) },
                    0
                );
            }
            let value = GcRootHandle::new(willow_alloc(16));
            // SAFETY: Fresh scalar box has two initialized aligned words.
            unsafe {
                value.load().cast::<i64>().write(7);
                value.load().cast::<i64>().add(1).write(13);
            }
            // SAFETY: The selected storage flags are valid.
            let array = GcRootHandle::new(unsafe { crate::array::willow_array_new(0, flags) });
            poison_unused_lab_tail();
            // SAFETY: Empty array and scalar or rooted two-word reference match selected flags.
            unsafe {
                crate::array::willow_array_init(
                    array.load(),
                    count,
                    if mode < 4 { 37 } else { value.load() as i64 },
                    i64::from(mode == 5),
                )
            };
            willow_gc_collect();
            for i in 0..count {
                // SAFETY: Bulk initialization published every element of the rooted array.
                let actual = unsafe { crate::array::willow_array_get(array.load(), i) };
                if mode < 4 {
                    assert_eq!(actual, 37);
                } else {
                    // SAFETY: Reference elements hold the live scalar two-word fixture or its copy.
                    unsafe {
                        assert_eq!((actual as *const i64).read(), 7);
                        assert_eq!((actual as *const i64).add(1).read(), 13);
                    }
                    if mode == 5 {
                        assert_ne!(actual as *mut u8, value.load());
                    }
                }
            }
        }
    }
    // SAFETY: Iteration roots have been dropped and pointers are no longer used.
    unsafe { reset_internal_for_test() };
}

#[test]
fn old_buffer_admission_matches_backing_capacity_and_falls_back_above_it() {
    let _guard = isolated_runtime();
    let _labs = LabsOn::new();
    for span in [
        GC_OLD_REGION_SIZE / 2 - 8,
        GC_OLD_REGION_SIZE / 2,
        GC_OLD_REGION_SIZE / 2 + 8,
        GC_OLD_REGION_SIZE,
        GC_OLD_REGION_SIZE + 8,
        GC_OLD_REGION_SIZE * 2,
    ] {
        // SAFETY: The isolated fixture retains no pointer across resets.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let size = span - GC_HEADER_SIZE;
        let payload = willow_alloc(size as i64);
        assert!(!payload.is_null());
        let buffered = span <= GC_OLD_REGION_SIZE / 2;
        assert_eq!(local_pending_for_test(), usize::from(buffered));
        {
            let state = runtime().heap.lock().unwrap();
            assert_eq!(indexed(&state, payload), !buffered);
            for offset in [0, 1, size / 2, size - 1] {
                assert_eq!(
                    find_old_region_object(&state, payload as usize + offset, true)
                        .unwrap()
                        .payload()
                        .as_ptr(),
                    payload
                );
            }
        }
        assert_eq!(willow_gc_allocated_bytes(), span as i64);
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0);
    }
    // SAFETY: No pointer from this fixture remains in use.
    unsafe { reset_internal_for_test() };
}
