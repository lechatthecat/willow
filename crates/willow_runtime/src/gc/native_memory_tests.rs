use super::*;

/// Run in a fresh process: RSS from unrelated tests/allocator caches must not
/// contaminate this bound. No forced collections occur inside the churn loop.
#[test]
fn short_lived_string_churn_bounds_reservations_and_rss() {
    const CHILD: &str = "WILLOW_TEST_STRING_CHURN";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "gc::native_memory_tests::short_lived_string_churn_bounds_reservations_and_rss",
                "--nocapture",
            ])
            .env(CHILD, "1");
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("WILLOW_GC_")
                || name.starts_with("MALLOC_")
                || name == "GLIBC_TUNABLES"
            {
                command.env_remove(key);
            }
        }
        let output = command.output().expect("run isolated string churn");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    let _guard = isolated_runtime();
    // Regular old regions, crossing the dedicated-region boundary, then only
    // dedicated regions. Increasing N keeps the live set fixed.
    for (size, n) in [
        (100_000, 1_000),
        (100_000, 10_000),
        (100_000, 40_000),
        (150_000, 40_000),
        (1_000_000, 4_000),
    ] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let source = vec![b'x'; size];
        // SAFETY: The source vector contains exactly size initialized bytes.
        let base = GcRootHandle::new(unsafe {
            crate::string::willow_string_alloc(source.as_ptr(), size as i64)
        });
        drop(source);
        let before = telemetry_heap_snapshot().0;
        let mut peak_reserved = 0;
        let mut peak_sample = crate::gc_telemetry::measurement::GcMemoryV3::default();
        let mut total = 0u64;
        for i in 0..n {
            // SAFETY: The base handle supplies the current live string.
            let rest = unsafe {
                crate::string::willow_string_substring(base.load(), i as i64, size as i64)
            };
            // SAFETY: The substring just returned a live result; no collection intervened.
            total += unsafe { crate::string::willow_string_len(rest) } as u64;
            // Sampling heap counters does not allocate managed objects or GC.
            let mut state = runtime().heap.lock().unwrap();
            sync_tlab_accounting(&mut state);
            let sample = heap_snapshot::accounting_from_state(&state);
            let reserved = sample
                .old_reserved_bytes
                .saturating_add(sample.young_reserved_bytes);
            if reserved >= peak_reserved {
                peak_reserved = reserved;
                peak_sample = sample;
            }
        }
        let expected = (n * size - n * (n - 1) / 2) as u64;
        assert_eq!(total, expected);
        let (after, _) = telemetry_heap_snapshot();
        assert_eq!(after.allocation_count - before.allocation_count, n as u64);
        assert_eq!(
            after.allocation_bytes - before.allocation_bytes,
            expected + (n * (GC_HEADER_SIZE + 9)) as u64
        );
        assert!(after.freed_objects > before.freed_objects);
        assert!(after.released_bytes > before.released_bytes);
        crate::gc_telemetry::failure_record::assert_sample_below(
            "reserved_memory_threshold",
            peak_sample,
            peak_reserved,
            16 * 1024 * 1024,
        );
        willow_gc_collect();
        let (counters, heap) = telemetry_heap_snapshot();
        assert_eq!(heap.occupied_bytes, (size + GC_HEADER_SIZE + 9) as u64);
        assert_eq!(counters.allocation_count - counters.freed_objects, 1);
        assert_eq!(
            // SAFETY: The base handle supplies the current live string.
            unsafe { crate::string::willow_string_len(base.load()) },
            size as i64
        );
        drop(base);
        willow_gc_collect();
        assert_eq!(telemetry_heap_snapshot().1.occupied_bytes, 0);
        println!(
            "string_churn size={size} n={n} allocations={n} payload_bytes={expected} peak_reserved={peak_reserved} released_bytes={}",
            after.released_bytes
        );
    }
    #[cfg(target_os = "linux")]
    {
        // `getrusage` maxrss also keeps the high-water mark of the image this
        // process replaced at exec; spawned from a busy test harness, that is
        // the parent's RSS. `VmHWM` belongs to this process's own address space.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let peak_kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .and_then(|value| value.trim().strip_suffix("kB"))
            .and_then(|value| value.trim().parse().ok())
            .expect("VmHWM in /proc/self/status");
        crate::gc_telemetry::failure_record::assert_sample_below(
            "rss_memory_threshold",
            heap_snapshot::accounting_from_state(&runtime().heap.lock().unwrap()),
            peak_kib.saturating_mul(1024),
            64 * 1024 * 1024,
        );
        println!("string_churn peak_rss_kib={peak_kib}");
    }
}

#[test]
fn native_bytes_participate_in_reservation_and_trigger_inputs() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut map = crate::map::willow_map_new(0, 0, 0);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut map) };
    for key in 0..1024 {
        // SAFETY: This live map was constructed with scalar key and value slots.
        unsafe { crate::map::willow_map_insert(map, key, 0, key, 0) };
    }
    let external = external_bytes();
    assert!(external > 0);
    {
        let mut state = runtime().heap.lock().unwrap();
        let managed = state.old_reserved_bytes + state.tlab_reserved_bytes;
        state.memory_limit_bytes = Some(managed + external);
        assert!(can_reserve(&mut state, 0));
        assert!(!can_reserve(&mut state, 1));
        let inputs = memory_inputs(&state);
        assert_eq!(inputs.pressure_bytes, (managed + external) as u64);
        assert_eq!(inputs.occupied, (state.allocated_bytes + external) as u64);
        assert_eq!(inputs.live, state.last_major_live_bytes + external as u64);
    }
    assert!(allocation_should_collect_with_sync_in(
        crate::runtime::current(),
        true
    ));
    runtime().heap.lock().unwrap().memory_limit_bytes = None;
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(external_bytes(), 0);
}

#[test]
fn native_growth_requests_collection_without_a_managed_allocation() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut map = crate::map::willow_map_new(0, 0, 0);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut map) };
    willow_gc_register_mutator();
    runtime().heap.lock().unwrap().threshold_bytes = 1;
    // A direct policy write must re-arm lock-free native charging.
    invalidate_runtime_policy_budgets();
    let allocations = runtime().heap.lock().unwrap().total_allocs;
    // SAFETY: This live map was constructed with scalar key and value slots.
    unsafe { crate::map::willow_map_insert(map, 42, 0, 7, 0) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while runtime().heap.lock().unwrap().major_collections == 0 {
        willow_gc_safepoint();
        assert!(
            std::time::Instant::now() < deadline,
            "native growth failed to schedule GC"
        );
        std::thread::yield_now();
    }
    coordinator::shutdown();
    assert_eq!(runtime().heap.lock().unwrap().total_allocs, allocations);
    // SAFETY: The handle is a live map from this fixture or its frozen copy.
    assert_eq!(unsafe { crate::map::willow_map_len(map) }, 1);
    assert!(external_bytes() > 0);
    willow_gc_unregister_mutator();
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
    assert_eq!(external_bytes(), 0);
}

#[test]
fn native_allocation_progress_reaches_soft_controller_without_managed_allocations() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let map = crate::map::willow_map_new(0, 0, 0);
    let before = {
        let state = runtime().heap.lock().unwrap();
        memory_inputs(&state).allocated_total
    };
    let managed = runtime().heap.lock().unwrap().total_allocated_bytes;
    for key in 0..128 {
        // SAFETY: This live map was constructed with scalar key and value slots.
        unsafe { crate::map::willow_map_insert(map, key, 0, key, 0) };
    }
    let state = runtime().heap.lock().unwrap();
    assert_eq!(state.total_allocated_bytes, managed);
    assert!(memory_inputs(&state).allocated_total > before);
    assert_eq!(
        memory_inputs(&state).allocated_total - before,
        external_bytes() as u64
    );
    drop(state);
    willow_gc_collect();
    assert_eq!(external_bytes(), 0);
}

#[test]
fn gc_owned_async_lock_finalizers_release_the_boxed_states() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for reset in [false, true] {
        // SAFETY: The initial word matches the constructor’s reference flag.
        unsafe { crate::async_mutex::willow_async_mutex_new(42, 0) };
        // SAFETY: The initial word matches the constructor’s reference flag.
        unsafe { crate::async_rwlock::willow_async_rwlock_new(42, 0) };
        assert!(external_bytes() > 0);
        if reset {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { willow_gc_init() };
        } else {
            willow_gc_collect();
        }
        assert_eq!(external_bytes(), 0);
    }
}

#[test]
fn managed_growth_crosses_pacer_trigger_with_constant_native_storage() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut map = crate::map::willow_map_new(0, 0, 0);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut map) };
    for key in 0..128 {
        // SAFETY: This live map was constructed with scalar key and value slots.
        unsafe { crate::map::willow_map_insert(map, key, 0, key, 0) };
    }
    let native = external_bytes();
    assert!(native > 256);
    {
        let mut state = runtime().heap.lock().unwrap();
        assert!(state.pacer.enabled());
        let total = memory_inputs(&state).allocated_total;
        state.pacer.allocation(0, total);
        state.pacer_trigger = (state.allocated_bytes + native + 128) as u64;
    }
    assert!(!allocation_should_collect_with_sync_in(
        crate::runtime::current(),
        true
    ));
    assert!(!willow_alloc(128).is_null());
    assert_eq!(external_bytes(), native, "native growth has stopped");
    {
        let state = runtime().heap.lock().unwrap();
        assert!((state.allocated_bytes as u64) < state.pacer_trigger);
        assert!((state.allocated_bytes + native) as u64 >= state.pacer_trigger);
        assert!(!state.soft_memory.decide(memory_inputs(&state)).collect);
    }
    assert!(
        allocation_should_collect_with_sync_in(crate::runtime::current(), true),
        "combined occupancy crossed the pacer trigger"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
}

#[test]
fn native_growth_is_included_in_allocation_path_pacer_sample() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut map = crate::map::willow_map_new(0, 0, 0);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut map) };
    {
        let mut state = runtime().heap.lock().unwrap();
        let total = memory_inputs(&state).allocated_total;
        state.pacer.allocation(0, total);
    }
    // Grow by native table bytes alone past one 64 KiB sampling step; the
    // per-entry size depends on the map layout, so do not fix a key count.
    let mut key = 0;
    while external_bytes() < 65536 {
        // SAFETY: This live map was constructed with scalar key and value slots.
        unsafe { crate::map::willow_map_insert(map, key, 0, key, 0) };
        key += 1;
        assert!(key < 1 << 20, "map growth was not accounted");
    }
    let total = {
        let state = runtime().heap.lock().unwrap();
        let total = memory_inputs(&state).allocated_total;
        assert!(state.pacer.sample_due(total));
        assert!(!state.pacer.sample_due(state.total_allocated_bytes));
        total
    };
    allocation_should_collect_with_sync_in(crate::runtime::current(), true);
    {
        let state = runtime().heap.lock().unwrap();
        assert!(
            !state.pacer.sample_due(total + 65535),
            "sample must include native growth"
        );
        assert!(state.pacer.sample_due(total + 65536));
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
}

#[test]
fn cycle_completion_pacer_sample_keeps_cumulative_native_growth_after_drop() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let map = crate::map::willow_map_new(0, 0, 0);
    for key in 0..128 {
        // SAFETY: This live map was constructed with scalar key and value slots.
        unsafe { crate::map::willow_map_insert(map, key, 0, key, 0) };
    }
    assert!(external_bytes() > 0);
    let total = {
        let state = runtime().heap.lock().unwrap();
        memory_inputs(&state).allocated_total
    };
    willow_gc_collect();
    assert_eq!(external_bytes(), 0);
    let state = runtime().heap.lock().unwrap();
    assert_eq!(memory_inputs(&state).allocated_total, total);
    assert!(
        !state.pacer.sample_due(total + 65535),
        "cycle sample must retain native allocation history"
    );
    assert!(state.pacer.sample_due(total + 65536));
}

#[test]
fn unchanged_high_reservations_do_not_collect_per_managed_allocation() {
    let _guard = isolated_runtime();
    for count in [16, 128, 1024] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        runtime().heap.lock().unwrap().memory_limit_bytes = Some(300 * 1024);
        let mut roots = vec![std::ptr::null_mut(); count];
        for root in &mut roots {
            *root = willow_alloc(8);
            // SAFETY: The slot storage stays live and stationary through the matching pop,
            // including during collection.
            unsafe { willow_push_root(root) };
        }
        let mut state = runtime().heap.lock().unwrap();
        assert_eq!(state.old_reserved_bytes, 256 * 1024);
        assert_eq!(state.tlab_reserved_bytes, 0);
        let sample = heap_snapshot::accounting_from_state(&state);
        crate::gc_telemetry::failure_record::assert_sample_below(
            "managed_memory_threshold",
            sample,
            sample.managed_bytes,
            225 * 1024,
        );
        assert_eq!(
            state.major_collections, 1,
            "unchanged reservations caused repeated full collections"
        );
        assert!(can_reserve(&mut state, 44 * 1024));
        assert!(!can_reserve(&mut state, 44 * 1024 + 1));
        println!(
            "reservation pressure objects={count} reserved={} occupied={} major_collections={}",
            state.old_reserved_bytes, state.allocated_bytes, state.major_collections
        );
        drop(state);
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(count as i32) };
        willow_gc_collect();
    }
}

#[test]
fn reservation_pressure_hysteresis_rearms_after_reclamation_and_reset() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut state = GcState {
        memory_limit_bytes: Some(400),
        ..GcState::default()
    };
    for reserved in [0, 299] {
        state.old_reserved_bytes = reserved;
        assert!(!hard_reservation_pressure(&mut state));
    }
    state.old_reserved_bytes = 300;
    assert!(hard_reservation_pressure(&mut state));
    for reserved in [300, 301, 399, 299, 201, 300] {
        state.old_reserved_bytes = reserved;
        assert!(
            !hard_reservation_pressure(&mut state),
            "must remain latched at {reserved}"
        );
    }
    state.old_reserved_bytes = 200;
    assert!(!hard_reservation_pressure(&mut state));
    state.old_reserved_bytes = 300;
    assert!(hard_reservation_pressure(&mut state));
    state.memory_limit_bytes = None;
    assert!(!hard_reservation_pressure(&mut state));
    assert!(!state.hard_pressure_triggered);

    for _ in 0..2 {
        runtime().heap.lock().unwrap().memory_limit_bytes = Some(300 * 1024);
        let mut root = willow_alloc(8);
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut root) };
        assert!(allocation_should_collect_with_sync_in(
            crate::runtime::current(),
            true
        ));
        assert!(!allocation_should_collect_with_sync_in(
            crate::runtime::current(),
            true
        ));
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_root() };
        willow_gc_collect();
        let state = runtime().heap.lock().unwrap();
        assert_eq!(state.old_reserved_bytes, 0);
        assert!(
            !state.hard_pressure_triggered,
            "full reclamation must rearm pressure"
        );
    }
    runtime().heap.lock().unwrap().hard_pressure_triggered = true;
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    assert!(!runtime().heap.lock().unwrap().hard_pressure_triggered);
}

#[test]
fn reservation_latch_does_not_suppress_occupied_pacer_pressure() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut root = willow_alloc(8);
    // SAFETY: The initialized slot stays at this address until its registration is popped;
    // collection may rewrite it there.
    unsafe { willow_push_root(&raw mut root) };
    let mut state = runtime().heap.lock().unwrap();
    state.memory_limit_bytes = Some(300 * 1024);
    assert!(hard_reservation_pressure(&mut state));
    assert!(!hard_reservation_pressure(&mut state));
    let total = policy_allocated_total(&state);
    state.pacer.allocation(0, total);
    state.pacer_trigger = state.allocated_bytes as u64;
    drop(state);
    assert!(
        allocation_should_collect_with_sync_in(crate::runtime::current(), true),
        "occupancy must still trigger while reservation pressure is latched"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_root() };
    willow_gc_collect();
}

#[test]
fn managed_growth_consumes_lock_free_native_headroom_before_pacer_crossing() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    willow_gc_register_mutator();
    let room = 4096u64;
    {
        let mut state = runtime().heap.lock().unwrap();
        assert!(state.pacer.enabled());
        state.threshold_bytes = usize::MAX / 2;
        // Young bytes within the nursery budget belong to minor collections;
        // pin the budget so the managed growth below counts toward the major
        // policy.
        state.nursery_threshold_bytes = state.young_allocated_bytes;
        state.pacer_trigger = memory_inputs(&state).occupied + room;
    }
    invalidate_runtime_policy_budgets();
    // A locked charge publishes headroom just below the trigger.
    charge_external(1);
    let published = runtime().headroom.external.load(Ordering::Acquire) as u64;
    assert_eq!(published, room - 2);
    // Managed growth (a TLAB sync) uses most of that room without a charge.
    let managed = room - 100;
    {
        let mut state = runtime().heap.lock().unwrap();
        tlab::add_tlab_accounting(&mut state, 1, managed);
        assert!(memory_inputs(&state).occupied < state.pacer_trigger);
    }
    assert_eq!(
        runtime().headroom.external.load(Ordering::Acquire) as u64,
        published - managed
    );
    // This native charge crosses the trigger: it must take the locked path
    // and request a collection instead of consuming stale headroom.
    let majors = runtime().heap.lock().unwrap().major_collections;
    charge_external(200);
    {
        let state = runtime().heap.lock().unwrap();
        assert!(memory_inputs(&state).occupied >= state.pacer_trigger);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while runtime().heap.lock().unwrap().major_collections == majors {
        willow_gc_safepoint();
        assert!(
            std::time::Instant::now() < deadline,
            "mixed managed+native crossing failed to schedule GC"
        );
        std::thread::yield_now();
    }
    coordinator::shutdown();
    release_external(201);
    willow_gc_unregister_mutator();
    willow_gc_collect();
}

#[test]
fn native_charges_far_below_a_hard_cap_skip_the_heap_lock() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let cap = 1usize << 40;
    {
        let mut state = runtime().heap.lock().unwrap();
        state.memory_limit_bytes = Some(cap);
        state.threshold_bytes = usize::MAX / 2;
        state.pacer_trigger = u64::MAX / 2;
    }
    invalidate_runtime_policy_budgets();
    // A locked charge publishes headroom bounded by the cap watermark.
    charge_external(1);
    let room = runtime().headroom.external.load(Ordering::Acquire);
    assert!(room > 4096, "far below the cap: headroom {room}");
    let heap = runtime().heap.lock().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let charger = std::thread::spawn(crate::runtime::serving(move || {
        charge_external(4096);
        sender.send(()).unwrap();
    }));
    let lock_free = receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .is_ok();
    drop(heap);
    charger.join().unwrap();
    assert!(
        lock_free,
        "charge far below the cap waited for the heap lock"
    );
    assert_eq!(
        runtime().headroom.external.load(Ordering::Acquire),
        room - 4096
    );
    {
        // Near the cap (past the 3/4 watermark) every charge is exact.
        let mut state = runtime().heap.lock().unwrap();
        let committed = memory_inputs(&state).pressure_bytes as usize;
        state.memory_limit_bytes = Some(committed + committed / 4);
        assert_eq!(external_headroom_in(runtime(), &state), 0);
        // Exactly one byte below the watermark leaves no room either.
        let watermark_limit = (committed + 1).div_ceil(3) * 4;
        state.memory_limit_bytes = Some(watermark_limit);
        let watermark = (watermark_limit / 4) * 3;
        assert_eq!(
            external_headroom_in(runtime(), &state),
            watermark.saturating_sub(committed).saturating_sub(1)
        );
        // A reservation check stops lock-free charging until republished.
        assert!(can_reserve(&mut state, 0));
        assert_eq!(runtime().headroom.external.load(Ordering::Acquire), 0);
        state.memory_limit_bytes = None;
    }
    release_external(1 + 4096);
    willow_gc_collect();
}

#[test]
fn native_pressure_is_estimated_separately_from_managed_telemetry() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let map = crate::map::willow_map_new(0, 0, 0);
    let root = GcRootHandle::new(map);
    let before = telemetry_heap_snapshot();
    for key in 0..1024 {
        // SAFETY: This live map was constructed with scalar key and value slots.
        unsafe { crate::map::willow_map_insert(root.load(), key, 0, key, 0) };
    }
    let native = crate::gc_telemetry::native_memory_snapshot();
    assert!(native.requested_bytes > 0);
    assert!(!native.requested_is_exact);
    assert_eq!(native.committed_bytes, None);
    assert!(!native.process_limit_coverage_complete);
    let after = telemetry_heap_snapshot();
    assert_eq!(before.0.allocation_bytes, after.0.allocation_bytes);
    assert_eq!(before.1.occupied_bytes, after.1.occupied_bytes);
    assert_eq!(before.1.committed_bytes, after.1.committed_bytes);
    assert_eq!(before.1.reserved_bytes, after.1.reserved_bytes);
    {
        let mut state = runtime().heap.lock().unwrap();
        let limit = after.1.reserved_bytes + native.requested_bytes / 2;
        state.soft_memory.set_limit(limit);
        let input = memory_inputs(&state);
        assert_eq!(input.non_heap_commit, None);
        assert_eq!(
            input.pressure_bytes,
            after.1.reserved_bytes + native.requested_bytes
        );
        let decision = state.soft_memory.decide(input);
        assert!(decision.collect);
        assert_eq!(
            decision.overshoot,
            native.requested_bytes - native.requested_bytes / 2
        );
        assert_eq!(decision.reason, memory_control::Reason::StoragePressure);
        state.soft_memory.set_limit(0);
    }
    drop(root);
    willow_gc_collect();
    let native = crate::gc_telemetry::native_memory_snapshot();
    assert_eq!(native.requested_bytes, 0);
    assert_eq!(native.committed_bytes, None);
    assert!(!native.process_limit_coverage_complete);
}

#[test]
fn native_accounting_underflow_does_not_wrap_or_change_the_gauge() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let before = external_bytes();
    assert!(std::panic::catch_unwind(|| release_external(before + 1)).is_err());
    assert_eq!(external_bytes(), before);
}

#[test]
fn m0_threshold_locked_sample_reports_actual_limit_and_categories() {
    const CHILD: &str = "WILLOW_TEST_CAPTURED_THRESHOLD";
    if std::env::var_os(CHILD).is_some() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        std::panic::set_hook(Box::new(|_| {}));
        willow_alloc(8);
        charge_external(123);
        let state = runtime().heap.lock().unwrap();
        let sample = heap_snapshot::accounting_from_state(&state);
        // Equality must fail: the original bound is strict, not inclusive.
        crate::gc_telemetry::failure_record::assert_sample_below(
            "managed_memory_threshold",
            sample,
            sample.managed_bytes,
            sample.managed_bytes,
        );
        unreachable!();
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "gc::native_memory_tests::m0_threshold_locked_sample_reports_actual_limit_and_categories", "--nocapture"])
        .env(CHILD, "1").output().unwrap();
    assert!(!child.status.success());
    let stderr = String::from_utf8(child.stderr).unwrap();
    let records: Vec<_> = stderr.lines().filter(|s| s.starts_with('{')).collect();
    assert_eq!(records.len(), 1, "{stderr}");
    let record = records[0];
    assert!(record.len() < crate::gc_telemetry::failure_record::FAILURE_RECORD_LIMIT);
    for field in ["actual_bytes", "limit_bytes", "managed_bytes"] {
        assert!(
            record.contains(&format!("\"{field}\":{}", GC_HEADER_SIZE + 8)),
            "{record}"
        );
    }
    assert!(record.contains("\"external_bytes\":123"), "{record}");
    assert!(record.contains("\"old_reserved_bytes\":262144"), "{record}");
    assert!(record.contains("\"young_reserved_bytes\":0"), "{record}");
    assert!(record.contains("\"kind\":\"managed_memory_threshold\""));
    println!("{record}");
}

/// storage parked by a sweep shares the cap with native bytes,
/// so lock-free charges after the release cannot push reserved + native +
/// retained past the hard-pressure watermark.
#[test]
fn lock_free_native_headroom_counts_retained_region_storage() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    {
        let mut state = runtime().heap.lock().unwrap();
        state.memory_limit_bytes = Some(1 << 30);
        state.threshold_bytes = usize::MAX / 2;
        state.pacer_trigger = u64::MAX / 2;
    }
    invalidate_runtime_policy_budgets();
    while willow_gc_old_region_count() < 4 {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    willow_gc_collect();
    let retained = runtime().heap.lock().unwrap().region_cache.retained_bytes();
    assert!(
        retained >= 3 * GC_OLD_REGION_SIZE,
        "release filled the cache"
    );

    // Watermark headroom fits the retained storage plus a small native room.
    let set_watermark = |headroom: usize| {
        let mut state = runtime().heap.lock().unwrap();
        let pressure = memory_inputs(&state).pressure_bytes as usize;
        state.memory_limit_bytes = Some((pressure + headroom).div_ceil(3) * 4);
        invalidate_external_headroom();
        (hard_pressure_watermark(&state).unwrap() as usize, pressure)
    };
    let (watermark, pressure) = set_watermark(retained + 4096);
    assert!(watermark - pressure >= retained + 4096);
    charge_external(1);
    let room = runtime().headroom.external.load(Ordering::Acquire);
    {
        let state = runtime().heap.lock().unwrap();
        assert_eq!(
            state.region_cache.retained_bytes(),
            retained,
            "nothing to evict"
        );
        assert_eq!(room, watermark - (pressure + 1) - retained - 1);
    }
    assert!(!charge_external_lock_free_in(runtime(), room + 1));
    assert!(charge_external_lock_free_in(runtime(), room));
    let footprint = {
        let state = runtime().heap.lock().unwrap();
        memory_inputs(&state).pressure_bytes as usize + state.region_cache.retained_bytes()
    };
    assert!(footprint < watermark, "{footprint} >= {watermark}");
    release_external(1 + room);

    // A cache larger than the room left is evicted by the next locked
    // charge instead of closing the lock-free path or overshooting the cap.
    let (watermark, _) = set_watermark(retained / 2);
    charge_external(1);
    let room = runtime().headroom.external.load(Ordering::Acquire);
    assert!(charge_external_lock_free_in(runtime(), room));
    {
        let state = runtime().heap.lock().unwrap();
        let retained_now = state.region_cache.retained_bytes();
        assert!(retained_now <= retained / 2, "evicted to the watermark");
        let footprint = memory_inputs(&state).pressure_bytes as usize + retained_now;
        assert!(footprint < watermark, "{footprint} >= {watermark}");
    }
    release_external(1 + room);
    runtime().heap.lock().unwrap().memory_limit_bytes = None;
    willow_gc_collect();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

/// a soft limit bounds retained region storage. A collection
/// cannot reclaim it, so it is evicted instead of counted as soft pressure.
#[test]
fn soft_limit_bounds_retained_region_storage() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    runtime().heap.lock().unwrap().threshold_bytes = usize::MAX / 2;
    invalidate_runtime_policy_budgets();
    let fill_cache = || {
        while willow_gc_old_region_count() < 4 {
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            unsafe { willow_alloc_object(1, 8) };
        }
        willow_gc_collect();
    };
    let footprint = || {
        let state = runtime().heap.lock().unwrap();
        (
            memory_inputs(&state).pressure_bytes as usize,
            state.region_cache.retained_bytes(),
        )
    };
    fill_cache();
    let (pressure, retained) = footprint();
    assert!(
        retained >= 3 * GC_OLD_REGION_SIZE,
        "release filled the cache"
    );

    // Lowering the soft limit evicts down to its headroom, oldest first.
    let limit = pressure + retained / 2;
    willow_gc_set_memory_limit(limit as u64);
    let (pressure, kept) = footprint();
    assert!(
        kept > 0 && kept <= retained / 2,
        "kept {kept} of {retained}"
    );
    assert!(pressure + kept <= limit);
    {
        let state = runtime().heap.lock().unwrap();
        let input = memory_inputs(&state);
        assert_eq!(input.pressure_bytes as usize, pressure);
        assert_eq!(
            state.soft_memory.decide(input).overshoot,
            input
                .process_resident
                .unwrap_or(0)
                .saturating_sub(limit as u64),
            "heap pressure stays below the limit; independent RSS may exceed it"
        );
    }

    // Native growth into the headroom evicts instead of overshooting.
    charge_external(kept);
    let (pressure, now) = footprint();
    assert!(
        now < kept && pressure + now <= limit,
        "{pressure} + {now} > {limit}"
    );
    release_external(kept);

    // Release under a soft limit retains only up to its headroom.
    willow_gc_set_memory_limit(0);
    fill_cache();
    let (pressure, _) = footprint();
    let limit = pressure + GC_OLD_REGION_SIZE + GC_OLD_REGION_SIZE / 2;
    willow_gc_set_memory_limit(limit as u64);
    // Soft pressure may collect during this loop; each release is bounded.
    for _ in 0..4 * GC_OLD_REGION_SIZE / (GC_HEADER_SIZE + 8) {
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        unsafe { willow_alloc_object(1, 8) };
    }
    willow_gc_collect();
    let (pressure, retained) = footprint();
    assert!(retained > 0, "the soft headroom still admits one region");
    assert!(
        pressure + retained <= limit,
        "{pressure} + {retained} > {limit}"
    );
    willow_gc_set_memory_limit(0);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal() };
}

#[test]
fn private_native_charge_paths_keep_gauges_and_allowances_independent() {
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let handles: Vec<_> = [32usize, 128]
            .into_iter()
            .map(|stride| {
                let barrier = &barrier;
                scope.spawn(crate::runtime::serving(move || {
                    let owner = GcRuntime::default();
                    owner.headroom.external.store(stride * 4, Ordering::Release);
                    owner
                        .headroom
                        .policy
                        .store((stride * 4) as u64, Ordering::Release);
                    for round in 1..=4 {
                        assert!(charge_external_lock_free_in(&owner, stride));
                        barrier.wait();
                        assert_eq!(
                            owner.native_accounting.bytes.load(Ordering::Relaxed),
                            stride * round
                        );
                        assert_eq!(
                            owner
                                .native_accounting
                                .allocated_bytes
                                .load(Ordering::Relaxed),
                            (stride * round) as u64
                        );
                        assert_eq!(owner.native_accounting.in_flight.load(Ordering::SeqCst), 0);
                        assert_eq!(
                            owner.headroom.external.load(Ordering::Acquire),
                            stride * (4 - round)
                        );
                        barrier.wait();
                    }
                    assert!(!charge_external_lock_free_in(&owner, 1));
                    assert_eq!(
                        owner.native_accounting.bytes.load(Ordering::Relaxed),
                        stride * 4
                    );
                    assert_eq!(owner.native_accounting.in_flight.load(Ordering::SeqCst), 0);
                }))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

#[test]
fn private_native_quiescence_and_release_use_only_the_supplied_owner() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    first.headroom.external.store(64, Ordering::SeqCst);
    second.headroom.external.store(128, Ordering::SeqCst);
    assert!(charge_external_lock_free_in(&first, 32));
    assert!(charge_external_lock_free_in(&second, 64));
    // A foreign charge must not prevent the first owner from quiescing.
    second
        .native_accounting
        .in_flight
        .store(1, Ordering::SeqCst);
    quiesce_external_charges_in(&first);
    assert_eq!(first.headroom.external.load(Ordering::SeqCst), 0);
    assert_eq!(second.headroom.external.load(Ordering::SeqCst), 64);
    assert_eq!(second.native_accounting.in_flight.load(Ordering::SeqCst), 1);
    release_external_in(&first, 32);
    assert_eq!(first.native_accounting.bytes.load(Ordering::Relaxed), 0);
    assert_eq!(second.native_accounting.bytes.load(Ordering::Relaxed), 64);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| release_external_in(
            &first, 1
        )))
        .is_err()
    );
    assert_eq!(first.native_accounting.bytes.load(Ordering::Relaxed), 0);
    second
        .native_accounting
        .in_flight
        .store(0, Ordering::SeqCst);
    quiesce_external_charges_in(&second);
    release_external_in(&second, 64);
    assert_eq!(second.native_accounting.bytes.load(Ordering::Relaxed), 0);
}

#[test]
fn private_native_reconciliation_observers_are_independent() {
    use crate::native_memory::ObserveReconciliation;
    std::thread::scope(|scope| {
        let handles: Vec<_> = [8usize, 64]
            .into_iter()
            .map(|count| {
                scope.spawn(crate::runtime::serving(move || {
                    let owner = GcRuntime::default();
                    for _ in 0..count {
                        owner.native_accounting._reconciliation.record();
                    }
                    assert_eq!(
                        owner
                            .native_accounting
                            ._reconciliation
                            .load(Ordering::Relaxed),
                        count
                    );
                }))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

#[test]
fn private_reservation_admission_uses_owner_native_pressure() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    first.native_accounting.bytes.store(80, Ordering::Relaxed);
    second.native_accounting.bytes.store(20, Ordering::Relaxed);
    second.headroom.external.store(12, Ordering::SeqCst);
    let mut first_heap = first.heap.lock().unwrap();
    let mut second_heap = second.heap.lock().unwrap();
    first_heap.memory_limit_bytes = Some(100);
    second_heap.memory_limit_bytes = Some(100);
    assert_eq!(region_cache_budget_in(&first, &first_heap), 20);
    assert_eq!(region_cache_budget_in(&second, &second_heap), 80);
    assert!(!can_reserve_in(&first, &mut first_heap, 21));
    assert_eq!(second.headroom.external.load(Ordering::SeqCst), 12);
    assert!(can_reserve_in(&second, &mut second_heap, 21));
    assert!(can_reserve_in(&first, &mut first_heap, 20));
    assert!(!can_reserve_in(&second, &mut second_heap, usize::MAX));
}

#[test]
fn private_memory_policy_inputs_keep_native_domains_separate() {
    for (bytes, allocated) in [(17usize, 41u64), (83, 197)] {
        let owner = GcRuntime::default();
        owner
            .native_accounting
            .bytes
            .store(bytes, Ordering::Relaxed);
        owner
            .native_accounting
            .allocated_bytes
            .store(allocated, Ordering::Relaxed);
        let state = owner.heap.lock().unwrap();
        let inputs = memory_inputs_in(&owner, &state);
        assert_eq!(inputs.occupied, bytes as u64);
        assert_eq!(inputs.pressure_bytes, bytes as u64);
        assert_eq!(inputs.allocated_total, allocated);
        assert_eq!(policy_allocated_total_in(&owner, &state), allocated);
    }
}

#[test]
fn private_slow_native_charges_publish_only_owner_gauges() {
    for bytes in [16usize, 128] {
        let owner = GcRuntime::default();
        assert!(!charge_external_in(&owner, bytes));
        assert_eq!(owner.native_accounting.bytes.load(Ordering::Relaxed), bytes);
        assert_eq!(
            owner
                .native_accounting
                .allocated_bytes
                .load(Ordering::Relaxed),
            bytes as u64
        );
        assert!(owner.headroom.external.load(Ordering::Acquire) > 0);
        assert!(!charge_external_in(&owner, bytes));
        release_external_in(&owner, bytes * 2);
        assert_eq!(owner.native_accounting.bytes.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn private_failure_accounting_uses_the_supplied_native_owner() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    first.native_accounting.bytes.store(13, Ordering::Relaxed);
    second.native_accounting.bytes.store(97, Ordering::Relaxed);
    let state = first.heap.lock().unwrap();
    assert_eq!(
        heap_snapshot::accounting_from_state_in(&first, &state).external_bytes,
        13
    );
    assert_eq!(
        heap_snapshot::accounting_from_state_in(&second, &state).external_bytes,
        97
    );
}

#[test]
fn private_headroom_calculation_uses_owner_occupancy_and_cap() {
    for bytes in [16usize, 128] {
        let owner = GcRuntime::default();
        owner
            .native_accounting
            .bytes
            .store(bytes, Ordering::Relaxed);
        let mut state = owner.heap.lock().unwrap();
        state.threshold_bytes = 1024;
        state.memory_limit_bytes = None;
        assert_eq!(policy_headroom_in(&owner, &state), (1024 - bytes) as u64);
        assert_eq!(external_headroom_in(&owner, &state), 1023 - bytes);
        state.memory_limit_bytes = Some(1024);
        assert_eq!(policy_headroom_in(&owner, &state), 0);
        assert_eq!(external_headroom_in(&owner, &state), 767 - bytes);
    }
}

#[test]
fn private_collection_busy_publication_preserves_other_owner_gate() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    first.collection_busy.store(true, Ordering::Release);
    second.collection_busy.store(true, Ordering::Release);
    publish_collection_busy_in(&first, &first.heap.lock().unwrap());
    assert!(!first.collection_busy.load(Ordering::Acquire));
    assert!(second.collection_busy.load(Ordering::Acquire));
    publish_collection_busy_in(&second, &second.heap.lock().unwrap());
    assert!(!second.collection_busy.load(Ordering::Acquire));
}

#[test]
fn private_pressure_latches_follow_owner_native_reclamation() {
    let first = GcRuntime::default();
    let second = GcRuntime::default();
    let mut first_state = first.heap.lock().unwrap();
    let mut second_state = second.heap.lock().unwrap();
    first_state.memory_limit_bytes = Some(100);
    second_state.memory_limit_bytes = Some(100);
    first.native_accounting.bytes.store(75, Ordering::Relaxed);
    second.native_accounting.bytes.store(49, Ordering::Relaxed);
    assert!(hard_reservation_pressure_in(&first, &mut first_state));
    assert!(!hard_reservation_pressure_in(&first, &mut first_state));
    assert!(!hard_reservation_pressure_in(&second, &mut second_state));
    second.native_accounting.bytes.store(75, Ordering::Relaxed);
    assert!(hard_reservation_pressure_in(&second, &mut second_state));
    first.native_accounting.bytes.store(50, Ordering::Relaxed);
    assert!(!hard_reservation_pressure_in(&first, &mut first_state));
    assert!(!first_state.hard_pressure_triggered);
    assert!(second_state.hard_pressure_triggered);
    first.native_accounting.bytes.store(75, Ordering::Relaxed);
    assert!(hard_reservation_pressure_in(&first, &mut first_state));
}

#[test]
fn private_allocation_policy_publishes_only_owner_headroom() {
    let first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    second.gc.headroom.policy.store(77, Ordering::Release);
    let mut state = first.gc.heap.lock().unwrap();
    assert!(!allocation_policy_due_in(&first, &mut state, true, false));
    assert!(first.gc.headroom.policy.load(Ordering::Acquire) > 0);
    assert_eq!(second.gc.headroom.policy.load(Ordering::Acquire), 77);
    assert!(allocation_policy_due_in(&first, &mut state, true, true));
    assert_eq!(second.gc.headroom.policy.load(Ordering::Acquire), 77);
}

#[test]
fn private_allocation_gate_uses_owner_stress_and_busy_state() {
    let first = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    let second = crate::runtime::Runtime::new(crate::scheduler::environment_worker_config);
    *first.diagnostics.stress_override.lock().unwrap() = Some(parse_gc_stress_modes("alloc"));
    *second.diagnostics.stress_override.lock().unwrap() = Some(StressModes::default());
    first.gc.collection_busy.store(true, Ordering::Release);
    second.gc.collection_busy.store(true, Ordering::Release);
    assert!(allocation_should_collect_with_sync_in(&first, false));
    assert!(!allocation_should_collect_with_sync_in(&second, false));
}
