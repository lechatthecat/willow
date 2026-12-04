//! Collector-owned heap accounting and snapshots consumed by `gc_telemetry`.
//! Heap locking and access to private collector state stay in this module.

use super::*;

#[cfg(test)]
pub(crate) fn telemetry_wait_is_mutator() -> bool {
    current_thread_is_registered()
}

#[cfg(test)]
pub(crate) fn diagnostic_locked_panic_for_test() {
    let _heap = runtime().heap.lock().unwrap();
    panic!("injected panic while heap is locked");
}

/// Return the total bytes currently on the GC heap (header + payload).
pub(crate) fn telemetry_heap_snapshot() -> (
    crate::gc_telemetry::GcCountersV1,
    crate::gc_telemetry::GcHeapV1,
) {
    use crate::gc_telemetry::{GcCountersV1, GcHeapV1};
    // This thread's logged edges are visible now; other mutators' logs apply
    // at the next stop.
    mutator_log::flush_current_in(crate::runtime::current());
    let mut state = runtime().heap.lock().unwrap_or_else(|p| p.into_inner());
    sync_tlab_accounting(&mut state);
    let old_reserved = state.old_reserved_bytes as u64;
    let reserved = old_reserved.saturating_add(state.tlab_reserved_bytes as u64);
    (
        GcCountersV1 {
            allocation_count: state.total_allocs,
            allocation_bytes: state.total_allocated_bytes,
            freed_objects: state.total_frees,
            released_bytes: state.released_bytes,
            tlab_fast_allocations: state.tlab_fast_allocations,
            tlab_slow_allocations: state.tlab_slow_allocations,
            tlab_refills: state.tlab_refills,
            promoted_objects: state.promoted_objects,
            promoted_bytes: state.promoted_bytes,
            moved_objects: state.moved_objects,
            barrier_calls: runtime().write_barrier_calls.load(Ordering::Relaxed),
            barrier_hits: state.write_barrier_hits,
        },
        GcHeapV1 {
            occupied_bytes: state.allocated_bytes as u64,
            young_occupied_bytes: state.young_allocated_bytes as u64,
            reserved_bytes: reserved,
            committed_bytes: reserved,
            old_reserved_bytes: old_reserved,
            nursery_reserved_bytes: state.tlab_reserved_bytes as u64,
            old_regions: state.old_regions.len() as u64,
            remembered_objects: state.remembered_set.len() as u64,
            dirty_cards: state.dirty_cards.len() as u64,
            major_trigger_bytes: major_trigger(&state) as u64,
            minor_trigger_bytes: state.nursery_threshold_bytes as u64,
        },
    )
}

pub(crate) fn survivor_snapshot() -> crate::gc_telemetry::GcSurvivorStats {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sync_tlab_bytes(&mut state);
    let mut stats = state.survivor_stats;
    stats.minor_deferral_age_bytes = minor_deferral_age(&state);
    stats.minor_retry_target_bytes = state.minor_retry_bytes;
    stats
}

pub(super) fn accounting_from_state(
    state: &GcState,
) -> crate::gc_telemetry::measurement::GcMemoryV3 {
    accounting_from_state_in(runtime(), state)
}

pub(super) fn accounting_from_state_in(
    owner: &GcRuntime,
    state: &GcState,
) -> crate::gc_telemetry::measurement::GcMemoryV3 {
    use crate::gc_telemetry::measurement::GcMemoryV3;
    GcMemoryV3 {
        managed_bytes: state.allocated_bytes as u64,
        external_bytes: owner.native_accounting.bytes.load(Ordering::Relaxed) as u64,
        old_reserved_bytes: state.old_reserved_bytes as u64,
        young_reserved_bytes: state.tlab_reserved_bytes as u64,
        last_major_retained_bytes: state.last_major_live_bytes,
        ..Default::default()
    }
}

fn memory_from_state(state: &GcState) -> crate::gc_telemetry::measurement::GcMemoryV3 {
    let mut m = accounting_from_state(state);
    for region in &state.old_regions {
        let free = region.free_spans.bytes() as u64;
        m.fragmentation_bytes = m
            .fragmentation_bytes
            .saturating_add(region.fragmentation_bytes() as u64);
        if region.sweep_pending {
            m.pending_sweep_bytes = m
                .pending_sweep_bytes
                .saturating_add(region.live_bytes as u64);
        }
        if region.sweep_quarantined {
            m.quarantined_bytes = m
                .quarantined_bytes
                .saturating_add(free)
                .saturating_add((region.capacity - region.used) as u64);
        } else if !region.sweep_pending && region.kind == RegionKind::Old {
            m.reusable_bytes = m
                .reusable_bytes
                .saturating_add(free)
                .saturating_add((region.capacity - region.used) as u64);
        }
    }
    for (index, chunk) in state.tlab_chunks.iter().enumerate() {
        if chunk.kind == RegionKind::Pinned {
            m.pinned_bytes = m.pinned_bytes.saturating_add(chunk.live_bytes as u64);
        }
        m.fragmentation_bytes = m
            .fragmentation_bytes
            .saturating_add(chunk.used.saturating_sub(chunk.live_bytes) as u64);
        if state.pending_sweep_chunks.contains(&index) && chunk.owner_state.is_none() {
            m.pending_sweep_bytes = m
                .pending_sweep_bytes
                .saturating_add(chunk.live_bytes as u64);
        }
    }
    m
}

pub(crate) fn telemetry_memory_snapshot() -> (
    crate::gc_telemetry::measurement::GcMemoryV3,
    crate::gc_telemetry::GcSurvivorStats,
) {
    let state = runtime().heap.lock().unwrap_or_else(|p| p.into_inner());
    let mut survivors = state.survivor_stats;
    survivors.minor_deferral_age_bytes = minor_deferral_age(&state);
    survivors.minor_retry_target_bytes = state.minor_retry_bytes;
    (memory_from_state(&state), survivors)
}

/// A threshold decision and its category record must use the same sample.
pub(crate) fn telemetry_memory_threshold_snapshot() -> crate::gc_telemetry::measurement::GcMemoryV3
{
    let mut state = runtime().heap.lock().unwrap_or_else(|p| p.into_inner());
    sync_tlab_accounting(&mut state);
    accounting_from_state(&state)
}

/// Failure path never merges LABs, follows native locks, or waits for heap.
/// None explicitly marks an unavailable sample, never fabricated zero bytes.
pub(crate) fn diagnostic_memory_snapshot() -> Option<crate::gc_telemetry::measurement::GcMemoryV3> {
    if !crate::runtime::current()
        .diagnostic_ready
        .load(Ordering::Acquire)
    {
        return None;
    }
    diagnostic_memory_snapshot_in(runtime())
}

pub(crate) fn diagnostic_memory_snapshot_in(
    owner: &GcRuntime,
) -> Option<crate::gc_telemetry::measurement::GcMemoryV3> {
    let state = match owner.heap.try_lock() {
        Ok(s) => s,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    // A bounded record must also have bounded sampling work: no region walk.
    Some(accounting_from_state_in(owner, &state))
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_survivor_copies() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .survivor_copies as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_survivor_bytes() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .survivor_bytes as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tenured_objects() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .tenured_objects as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tenured_bytes() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .tenured_bytes as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_pinned_promotions() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .pinned_promotions as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_survivor_space_reserved() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .survivor_space_reserved as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_survivor_space_live() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .survivor_stats
        .survivor_space_live as i64
}

/// Cumulative GC allocation bytes (headers and payloads), including fast paths.
/// Collection never subtracts from this counter. Clamp at the public i64 limit.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_total_allocated_bytes() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sync_tlab_bytes(&mut state);
    state.total_allocated_bytes.min(i64::MAX as u64) as i64
}

/// Currently occupied GC bytes (headers and payloads); decreases on collection.
/// Includes unreachable objects until they are reclaimed, not cumulative traffic.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_allocated_bytes() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sync_tlab_bytes(&mut state);
    state.allocated_bytes as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tlab_fast_allocations() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sync_tlab_accounting(&mut state);
    state.tlab_fast_allocations as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tlab_slow_allocations() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    old_lab::flush_all(&mut state);
    state.tlab_slow_allocations as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tlab_refills() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tlab_refills as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tlab_large_allocations() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tlab_large_allocations as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_tlab_reserved_bytes() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tlab_reserved_bytes as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_minor_collections() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .minor_collections as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_promoted_objects() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .promoted_objects as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_moved_objects() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .moved_objects as i64
}

/// Completed global stops, including aborted ones: the world stopped either way.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_pause_count() -> i64 {
    saturating_i64(crate::gc_telemetry::stops::snapshot_pauses().count)
}

/// Cumulative request-to-release time of every completed global stop.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_pause_total_ns() -> i64 {
    saturating_i64(crate::gc_telemetry::stops::snapshot_pauses().total_ns)
}

/// Longest single global stop since process start. Unlike the count and total
/// this cannot be turned into a per-phase figure by subtracting two reads.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_pause_max_ns() -> i64 {
    saturating_i64(crate::gc_telemetry::stops::snapshot_pauses().max_ns)
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_remembered_set_size() -> i64 {
    mutator_log::flush_current_in(crate::runtime::current());
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remembered_set
        .len() as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_dirty_card_count() -> i64 {
    mutator_log::flush_current_in(crate::runtime::current());
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .dirty_cards
        .len() as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_write_barrier_hits() -> i64 {
    mutator_log::flush_current_in(crate::runtime::current());
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .write_barrier_hits as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_region_count() -> i64 {
    let state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let pinned = state
        .tlab_chunks
        .iter()
        .filter(|chunk| chunk.kind == RegionKind::Pinned)
        .count();
    (state.old_regions.len() + pinned) as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_region_reserved_bytes() -> i64 {
    let state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let regular: usize = state.old_regions.iter().map(|region| region.capacity).sum();
    let pinned: usize = state
        .tlab_chunks
        .iter()
        .filter(|chunk| chunk.kind == RegionKind::Pinned)
        .map(|chunk| chunk.capacity)
        .sum();
    regular.saturating_add(pinned) as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_region_live_bytes() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    old_lab::flush_all(&mut state);
    let regular: usize = state
        .old_regions
        .iter()
        .map(|region| region.live_bytes)
        .sum();
    let pinned: usize = state
        .tlab_chunks
        .iter()
        .filter(|chunk| chunk.kind == RegionKind::Pinned)
        .map(|chunk| chunk.live_bytes)
        .sum();
    regular.saturating_add(pinned) as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_region_fragmentation_bytes() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    old_lab::flush_all(&mut state);
    let regular: usize = state
        .old_regions
        .iter()
        .map(OldRegion::fragmentation_bytes)
        .sum();
    let pinned: usize = state
        .tlab_chunks
        .iter()
        .filter(|chunk| chunk.kind == RegionKind::Pinned)
        .map(|chunk| chunk.used.saturating_sub(chunk.live_bytes))
        .sum();
    regular.saturating_add(pinned) as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_large_object_region_count() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .old_regions
        .iter()
        .filter(|region| region.kind == RegionKind::LargeObject)
        .count() as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_pinned_region_count() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tlab_chunks
        .iter()
        .filter(|chunk| chunk.kind == RegionKind::Pinned)
        .count() as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_region_allocations() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    old_lab::flush_all(&mut state);
    state.old_region_allocations as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_region_reuses() -> i64 {
    let mut state = runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    old_lab::flush_all(&mut state);
    state.old_region_reuses as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_old_regions_released() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .old_regions_released as i64
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_major_collections() -> i64 {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .major_collections as i64
}

/// Number of collections skipped because a foreign thread owned the root stack
/// Lets a GC-stress test assert it is actually collecting rather
/// than silently skipping most of the time.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_gc_skipped_collections() -> i64 {
    runtime()
        .skipped_foreign_owner_collections
        .load(std::sync::atomic::Ordering::Relaxed) as i64
}

/// Test-only: number of currently registered GC mutators.
#[cfg(test)]
pub(crate) fn registered_mutator_count() -> usize {
    let (lock, _) = &runtime().coord;
    lock.lock().unwrap().mutators.len()
}

pub(crate) fn pin_snapshot() -> Vec<crate::gc_telemetry::GcPinRecord> {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pin_records
        .values()
        .cloned()
        .collect()
}

/// Failure-only scalar samples: try-locks never wait or traverse root storage.
pub(crate) fn diagnostic_coordination() -> Option<(u64, u64, u64)> {
    if !crate::runtime::current()
        .diagnostic_ready
        .load(Ordering::Acquire)
    {
        return None;
    }
    let coord = match runtime().coord.0.try_lock() {
        Ok(coord) => coord,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    Some((
        coord.mutators.len() as u64,
        coord.parked.len() as u64,
        coord.stw_pending.len() as u64,
    ))
}
pub(crate) fn diagnostic_survivors() -> Option<crate::gc_telemetry::GcSurvivorStats> {
    if !crate::runtime::current()
        .diagnostic_ready
        .load(Ordering::Acquire)
    {
        return None;
    }
    let state = match runtime().heap.try_lock() {
        Ok(state) => state,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    let mut stats = state.survivor_stats;
    stats.minor_deferral_age_bytes = minor_deferral_age(&state);
    Some(stats)
}

#[cfg(all(test, debug_assertions))]
pub(crate) fn diagnostic_invalid_pointer_for_test() {
    checked_payload_to_header(
        crate::runtime::current(),
        8usize as *mut u8,
        "diagnostic regression",
    );
}

/// Separately coherent survivor admission counters; region reservation bytes
/// include the reserve from admission until transfer or release.
pub fn survivor_reserve_snapshot() -> crate::gc_telemetry::SurvivorReserveStats {
    runtime()
        .heap
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .survivor_reserve_stats
}

#[cfg(test)]
mod poison_tests {
    use super::*;

    #[test]
    fn poisoned_heap_and_coordination_keep_diagnostics_and_collection_available() {
        let _runtime = isolated_runtime();
        // SAFETY: This fresh isolated runtime has no live allocations or mutators.
        unsafe { willow_gc_init() };
        let root = GcRootHandle::new(willow_alloc(8));
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = runtime().heap.lock().unwrap();
                panic!("injected heap poison");
            })
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = runtime().coord.0.lock().unwrap();
                panic!("injected coordination poison");
            })
            .is_err()
        );
        assert!(diagnostic_memory_snapshot().is_some());
        assert!(diagnostic_coordination().is_some());
        assert!(diagnostic_survivors().is_some());
        let heap = runtime()
            .heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(diagnostic_memory_snapshot().is_none());
        assert!(diagnostic_survivors().is_none());
        drop(heap);
        let coord = runtime()
            .coord
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(diagnostic_coordination().is_none());
        drop(coord);
        willow_gc_collect();
        assert!(!root.load().is_null());
        assert!(diagnostic_memory_snapshot().is_some());
    }
}
