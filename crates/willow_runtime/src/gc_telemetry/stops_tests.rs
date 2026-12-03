use super::*;

#[test]
fn poisoned_stop_telemetry_still_has_a_nonblocking_diagnostic() {
    let _runtime = crate::gc::isolated_runtime();
    assert!(
        std::panic::catch_unwind(|| {
            let _guard = default_owner().state.lock().unwrap();
            panic!("injected stop telemetry poison");
        })
        .is_err()
    );
    assert!(diagnostic_stop().is_some());
    let _held = default_owner()
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(diagnostic_stop().is_none());
}

fn complete(t: &mut StopTelemetry, reason: StopReason, start: u64, aborted: bool) {
    let mut e = t.request(reason, start);
    e.stopped_ns = start + 10;
    e.released_ns = start + 30;
    e.outcome = u32::from(aborted);
    e.work.metadata_objects = 7;
    e.work.metadata_bytes = 7 * crate::gc::GC_HEADER_SIZE as u64;
    t.complete(e);
}

#[test]
fn stop_reasons_separate_rendezvous_work_and_aborts() {
    let mut t = StopTelemetry::default();
    for reason in [
        StopReason::InitialMark,
        StopReason::Remark,
        StopReason::Minor,
        StopReason::Recovery,
    ] {
        complete(&mut t, reason, 100 * reason as u64, reason as u32 == 4);
    }
    assert_eq!(t.stats.last_sequence, 4);
    assert_eq!(t.stats.active_sequence, 0);
    assert_eq!(t.stats.flags, STOP_COUNTERS_VALID);
    for (i, totals) in t.stats.by_reason.iter().enumerate() {
        assert_eq!(totals.requests, 1);
        assert_eq!(totals.completed, 1);
        assert_eq!(totals.aborted, u64::from(i == 3));
        assert_eq!(totals.rendezvous.total_ns, 10);
        assert_eq!(totals.stopped.total_ns, 20);
        assert_eq!(totals.work.metadata_objects, 7);
    }
}

#[test]
fn pauses_span_request_to_release_across_every_cause_and_abort() {
    let mut t = StopTelemetry::default();
    for (start, reason, aborted) in [
        (100, StopReason::InitialMark, false),
        (200, StopReason::Remark, false),
        (300, StopReason::Minor, false),
        (400, StopReason::Recovery, true),
    ] {
        complete(&mut t, reason, start, aborted);
    }
    assert_eq!(t.pauses.count, 4);
    assert_eq!(t.pauses.total_ns, 4 * 30);
    assert_eq!(t.pauses.max_ns, 30);
}

#[test]
fn longest_pause_is_one_interval_not_the_sum_of_component_maxima() {
    let mut t = StopTelemetry::default();
    for (rendezvous, stopped) in [(90, 10), (10, 90)] {
        let mut e = t.request(StopReason::Minor, 1000);
        e.stopped_ns = 1000 + rendezvous;
        e.released_ns = e.stopped_ns + stopped;
        t.complete(e);
    }
    assert_eq!(t.pauses.max_ns, 100);
    assert_eq!(t.pauses.total_ns, 200);
}

#[test]
fn an_open_stop_is_not_a_pause_until_it_completes() {
    let mut t = StopTelemetry::default();
    let mut e = t.request(StopReason::Minor, 5);
    assert_eq!(t.pauses.count, 0);
    e.stopped_ns = 6;
    e.released_ns = 8;
    t.complete(e);
    assert_eq!(t.pauses.count, 1);
    assert_eq!(t.pauses.total_ns, 3);
}

#[test]
fn pause_totals_survive_event_history_overflow() {
    let mut t = StopTelemetry::default();
    let stops = EVENT_CAPACITY as u64 * 2;
    for i in 0..stops {
        complete(&mut t, StopReason::Minor, i * 40, false);
    }
    assert_eq!(t.pauses.count, stops);
    assert_eq!(t.pauses.total_ns, 30 * stops);
    assert_ne!(t.stats.flags & STOP_EVENTS_LOST, 0);
}

#[test]
fn active_overlapping_and_malformed_intervals_cannot_look_complete() {
    let mut t = StopTelemetry::default();
    let first = t.request(StopReason::Minor, 5);
    assert_eq!(t.stats.active_sequence, first.sequence);
    assert_eq!(t.stats.by_reason[2].completed, 0);
    let second = t.request(StopReason::Remark, 6);
    assert_ne!(t.stats.flags & STOP_PROTOCOL_ERROR, 0);
    t.complete(first);
    assert_eq!(t.stats.active_sequence, second.sequence);
    t.complete(second);
    assert_ne!(t.stats.flags & STOP_PROTOCOL_ERROR, 0);
}

#[test]
fn event_storage_is_bounded_and_reports_every_lost_interval() {
    for n in [64, 256, 1024, 4096] {
        let mut t = StopTelemetry::default();
        for i in 0..n {
            complete(&mut t, StopReason::Minor, i as u64 * 40, false);
        }
        assert_eq!(t.pending.len(), EVENT_CAPACITY);
        assert_eq!(t.stats.events_dropped, (n - EVENT_CAPACITY) as u64);
        assert_eq!(t.stats.by_reason[2].requests, n as u64);
        assert_eq!(t.stats.by_reason[2].completed, n as u64);
        assert_eq!(t.stats.by_reason[2].work.metadata_objects, 7 * n as u64);
        assert_eq!(t.stats.flags & STOP_EVENTS_LOST != 0, n > EVENT_CAPACITY);
        println!(
            "requests={n} retained={} dropped={}",
            t.pending.len(),
            t.stats.events_dropped
        );
    }
}

#[test]
fn saturated_counters_are_explicitly_invalid_for_acceptance() {
    let mut t = StopTelemetry::default();
    t.stats.by_reason[2].requests = u64::MAX;
    t.stats.by_reason[2].stopped.total_ns = u64::MAX;
    complete(&mut t, StopReason::Minor, 0, false);
    assert_eq!(t.stats.by_reason[2].requests, u64::MAX);
    assert_eq!(t.stats.by_reason[2].stopped.total_ns, u64::MAX);
    assert_ne!(t.stats.flags & STOP_COUNTERS_SATURATED, 0);
}

#[test]
fn v2_negotiation_preserves_v1_and_guards_unaligned_output() {
    use crate::gc_telemetry::*;
    let _guard = crate::gc::isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { crate::gc::reset_internal_for_test() };
    assert_eq!(std::mem::size_of::<WillowGcStatsV1>(), 2112);
    assert_eq!(std::mem::offset_of!(WillowGcStatsV2, baseline), 16);
    assert_eq!(std::mem::offset_of!(WillowGcStatsV2, stops), 2128);
    assert_eq!(std::mem::size_of::<StopEventV2>(), 80);
    assert_eq!(std::mem::size_of::<StopTotalsV2>(), 1144);
    assert_eq!(std::mem::size_of::<StopStatsV2>(), 4704);
    assert_eq!(std::mem::offset_of!(WillowGcStatsV2, workers), 6832);
    assert_eq!(std::mem::size_of::<WillowGcStatsV2>(), 6920);
    let size = willow_gc_stats_size(2) as usize;
    let mut buffer = vec![0xa5; size + 2];
    // SAFETY: The negotiated size covers the selected record. Unaligned record access supports
    // byte-aligned caller storage.
    let out = unsafe { buffer.as_mut_ptr().add(1) };
    assert_eq!(
        // SAFETY: The backing buffer covers the selected record on success; rejected requests
        // write nothing.
        unsafe { willow_gc_stats_snapshot(2, out, size as i64 - 1) },
        0
    );
    assert!(buffer.iter().all(|&byte| byte == 0xa5));
    assert_eq!(
        // SAFETY: The snapshot API accepts null and returns before writing.
        unsafe { willow_gc_stats_snapshot(2, std::ptr::null_mut(), size as i64) },
        -1
    );
    assert_eq!(
        // SAFETY: The backing buffer covers the selected record on success; rejected requests
        // write nothing.
        unsafe { willow_gc_stats_snapshot(2, out, size as i64) },
        size as i64
    );
    // SAFETY: The negotiated size covers the selected record. Unaligned record access supports
    // byte-aligned caller storage.
    let snapshot = unsafe { out.cast::<WillowGcStatsV2>().read_unaligned() };
    assert_eq!(snapshot.version, 2);
    assert_eq!(snapshot.struct_size as usize, size);
    assert_eq!(snapshot.baseline.version, 1);
    assert_eq!(snapshot.stops.flags, STOP_COUNTERS_VALID);
    assert_eq!(buffer[0], 0xa5);
    assert_eq!(buffer[size + 1], 0xa5);
}

#[test]
fn actual_baseline_stops_are_visible_even_for_empty_heaps() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    willow_gc_collect();
    crate::gc::minor_collect_internal();
    let stats = snapshot_stops();
    assert_eq!(stats.flags, STOP_COUNTERS_VALID);
    assert_eq!(stats.active_sequence, 0);
    assert_eq!(stats.events_pending, 0);
    assert_eq!(stats.by_reason[0].requests, 1);
    assert_eq!(stats.by_reason[2].requests, 1);
    assert_old_cycle_closure_stops(&stats, 1);
    let sequence = stats.last_sequence;
    let generation = stats.reset_generation;
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
    let reset = snapshot_stops();
    assert_eq!(reset.last_sequence, sequence);
    assert_eq!(reset.reset_generation, generation + 1);
    assert_eq!(reset.by_reason.map(|t| t.requests), [0; 4]);
}

#[test]
fn normal_old_cycles_do_not_scan_headers_or_sweep_under_stops() {
    use crate::gc::*;
    let _guard = isolated_runtime();
    for n in [16, 64, 256, 1024] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        for _ in 0..n {
            willow_alloc(8);
        }
        willow_gc_collect();
        let stats = snapshot_stops();
        // Root handshakes are recorded even with no roots; their stopped
        // work must remain independent of the heap object count.
        assert_eq!(stats.by_reason[0].requests, 1);
        assert_eq!(stats.by_reason[2].requests, 0);
        assert_old_cycle_closure_stops(&stats, 1);
        assert_eq!(stats.by_reason[0].work.root_values, 0);
        assert_eq!(stats.by_reason[0].work.metadata_objects, 0);
        assert_eq!(stats.by_reason[1].work.metadata_objects, 0);
        assert_eq!(stats.by_reason[1].work.swept_objects, 0);
        assert_eq!(willow_gc_allocated_bytes(), 0);
        println!("heap_objects={n} roots=0 initial_headers=0 remark_headers=0 stopped_sweep=0");
    }
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { reset_internal_for_test() };
}

#[test]
fn unfinished_measurement_records_failure_instead_of_zero_stops() {
    let _guard = crate::gc::isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { crate::gc::reset_internal_for_test() };
    let result = std::panic::catch_unwind(|| {
        let _stop = StopMeasurement::begin(StopReason::Recovery);
        panic!("injected measurement unwind");
    });
    assert!(result.is_err());
    let stats = snapshot_stops();
    assert_ne!(stats.flags & STOP_PROTOCOL_ERROR, 0);
    assert_eq!(stats.by_reason[3].requests, 1);
    assert_eq!(stats.by_reason[3].aborted, 1);
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other mutator
    // or subsequent access relies on the discarded heap.
    unsafe { crate::gc::reset_internal_for_test() };
}

#[test]
fn configured_stop_history_is_bounded_and_invalid_is_not_silent() {
    assert_eq!(configured_capacity(None), Some(EVENT_CAPACITY));
    for value in [
        "0",
        "-1",
        "garbage",
        "",
        &(MAX_EVENT_CAPACITY + 1).to_string(),
    ] {
        assert_eq!(configured_capacity(Some(value)), None);
        let t = StopTelemetry::with_capacity(configured_capacity(Some(value)));
        assert_eq!(t.capacity, EVENT_CAPACITY);
        assert_eq!(t.stats.flags, STOP_COUNTERS_VALID | STOP_CONFIG_INVALID);
    }
    for capacity in [1, EVENT_CAPACITY, 1024, MAX_EVENT_CAPACITY] {
        assert_eq!(
            configured_capacity(Some(&capacity.to_string())),
            Some(capacity)
        );
        let mut t = StopTelemetry::with_capacity(Some(capacity));
        assert_eq!(t.stats.flags, STOP_COUNTERS_VALID);
        for i in 0..capacity + 3 {
            complete(&mut t, StopReason::Minor, i as u64 * 40, false);
        }
        assert_eq!(t.pending.len(), capacity);
        assert_eq!(t.stats.events_dropped, 3);
        assert_ne!(t.stats.flags & STOP_EVENTS_LOST, 0);
    }
}

#[test]
fn stop_history_owners_keep_equal_sequences_totals_and_reset_independent() {
    let first = Stops::new();
    let second = Stops::new();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let handles: Vec<_> = [(&first, StopReason::Minor), (&second, StopReason::Remark)]
            .into_iter()
            .map(|(owner, reason)| {
                let barrier = &barrier;
                scope.spawn(crate::runtime::serving(move || {
                    for round in 1..=32 {
                        complete(&mut owner.state.lock().unwrap(), reason, round * 100, false);
                        barrier.wait();
                        assert_eq!(owner.snapshot_stops().last_sequence, round);
                        assert_eq!(
                            owner.snapshot_stops().by_reason[reason as usize - 1].completed,
                            round
                        );
                        barrier.wait();
                    }
                }))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
    let second_before = second.snapshot_stops();
    first.reset_for_test();
    assert_eq!(first.snapshot_stops().last_sequence, 32);
    assert_eq!(
        first.snapshot_stops().by_reason.map(|r| r.completed),
        [0; 4]
    );
    assert_eq!(
        second.snapshot_stops().by_reason.map(|r| r.completed),
        second_before.by_reason.map(|r| r.completed)
    );
    assert_eq!(second.take_events().len(), 32);
    assert_eq!(second.snapshot_stops().events_pending, 0);
    assert!(first.take_events().is_empty());
    complete(
        &mut first.state.lock().unwrap(),
        StopReason::Recovery,
        4000,
        true,
    );
    assert_eq!(first.snapshot_stops().last_sequence, 33);
    assert_eq!(second.snapshot_stops().last_sequence, 32);
    first.discard_events();
    assert_eq!(first.snapshot_stops().events_pending, 0);
}

#[test]
fn private_stop_history_configuration_survives_reset_and_peer_teardown() {
    let first = Stops {
        state: LazyLock::new(|| Mutex::new(StopTelemetry::with_capacity(Some(3)))),
    };
    let second = Stops {
        state: LazyLock::new(|| Mutex::new(StopTelemetry::with_capacity(None))),
    };
    std::thread::scope(|scope| {
        for (owner, configured) in [(&first, Some(3)), (&second, None)] {
            scope.spawn(crate::runtime::serving(move || {
                for _ in 0..4 {
                    for round in 0..9 {
                        complete(
                            &mut owner.state.lock().unwrap(),
                            StopReason::Minor,
                            round * 100,
                            false,
                        );
                    }
                    assert_eq!(
                        owner.transport_capacity(),
                        configured.unwrap_or(EVENT_CAPACITY)
                    );
                    owner.reset_for_test();
                    let stats = owner.snapshot_stops();
                    assert_eq!(stats.events_pending, 0);
                    assert_eq!(stats.flags & STOP_CONFIG_INVALID != 0, configured.is_none());
                    assert_eq!(
                        owner.transport_capacity(),
                        configured.unwrap_or(EVENT_CAPACITY)
                    );
                }
            }));
        }
    });
    drop(first);
    second.reset_for_test();
    assert_eq!(second.transport_capacity(), EVENT_CAPACITY);
    assert_ne!(second.snapshot_stops().flags & STOP_CONFIG_INVALID, 0);
}

/// Closure stops of `cycles` completed old cycles. The remark stop yields to
/// bounded recovery once it exceeds its wall-clock work budget
/// (`WILLOW_GC_REMARK_MAX_WORK_NS`), so the split between remark and recovery
/// stops is time-dependent and only bounded: each cycle runs one or more
/// remark stops (at most `MAX_REMARK_ROUNDS - 1`), at most one recovery stop, and
/// at least two closure stops in total.
fn assert_old_cycle_closure_stops(stats: &StopStatsV2, cycles: u64) {
    let max_remarks = (crate::gc::MAX_REMARK_ROUNDS - 1) as u64;
    let remark = stats.by_reason[1].requests;
    let recovery = stats.by_reason[3].requests;
    assert!(
        (cycles..=cycles * max_remarks).contains(&remark),
        "remark stops {remark} for {cycles} cycles"
    );
    assert!(
        recovery <= cycles,
        "recovery stops {recovery} for {cycles} cycles"
    );
    assert!(
        remark + recovery >= 2 * cycles,
        "closure stops {remark}+{recovery} for {cycles} cycles"
    );
    assert_eq!(
        stats.by_reason.map(|t| t.completed),
        stats.by_reason.map(|t| t.requests)
    );
}
