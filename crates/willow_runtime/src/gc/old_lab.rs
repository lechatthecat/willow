//! Per-thread old-generation allocation buffers for runtime-side objects. A thread carves a
//! span of up to `OLD_LAB_BYTES` from an
//! old region under the heap mutex, then bump-allocates small objects in it
//! holding only its own uncontended buffer mutex. Each object is published
//! exactly as `OldRegion::allocate_object` publishes one: initialized prefix (normally the full zeroed span),
//! initialized OLD header, black concurrent mark while marking, start bit, and
//! `begin_trace` while its region awaits a sweep visit. Region object indexing
//! (`allocations`, `live_bytes`) is deferred to a batched flush under the heap
//! mutex; until then lookups find the object through its start bit.
//!
//! Lock order is heap mutex, then buffer mutex. The owner never holds its
//! buffer mutex while acquiring the heap mutex.
//!
//! Invariants:
//! - A buffer owns a stable region base. Incremental sweep may swap vector
//!   positions; flush/retirement resolve that base through old_addresses before
//!   using the cached region index. New buffers survive unrelated releases.
//! - While marking is active, concurrent region publication may precede a
//!   buffer's cached sweep flag: allocation still sets the concurrent mark bit.
//!   Final mark closure retires these buffers before phase 0. Outside marking,
//!   the copy equals its region's flag; sweep retires buffers before visiting.
//! - Mark closure retires every buffer before clearing `GC_MARK_PHASE`, so no
//!   buffer allocation observes phase 0 while its region still awaits a
//!   pending sweep without `sweep_pending`.
//! - Every pending object is flushed into its region before a walk of
//!   `allocations` (sweep, baseline stopped marking, validation, reset).
//!   Concurrent epoch capture uses immutable headers/start maps and counter
//!   merging; it must not eagerly build per-object indexes under initial STW.
use super::*;

/// A buffer can occupy at most one backing old region, independently of the
/// generated TLAB geometry. An idle buffer pins at most this many bytes.
pub(super) const OLD_LAB_BYTES: usize = GC_OLD_REGION_SIZE;
/// Keep ordinary rollover at least half utilized, independently of the young ABI.
pub(super) const MAX_OBJECT_SPAN: usize = OLD_LAB_BYTES / 2;

/// Publish only this owner's debt before a refill budget check. Other owners
/// retain at most one carve of unobserved bytes each.
pub(super) fn sync_local_in(owner: &crate::runtime::Runtime, state: &mut GcState) {
    with_local_in(&owner.gc, |lab| {
        let key = Arc::as_ptr(lab) as usize;
        if let Some(index) = state.old_lab_indices.get(&key).copied() {
            sync_record_in(&owner.gc, state, index);
        }
    });
}
/// Smallest carve preferred from an existing region. Smaller holes stay for
/// exact-fit promotion and large runtime allocations.
const OLD_LAB_MIN_BYTES: usize = 1024;

/// Selects buffer allocation without a test-only process setting. Production
/// uses the constant policy and does not evaluate the owner lookup.
pub(super) trait AllocationPolicy {
    fn enabled<'a>(_owner: impl FnOnce() -> &'a Self) -> bool
    where
        Self: 'a,
    {
        true
    }
}
impl AllocationPolicy for () {}
#[cfg(not(test))]
pub(super) type RuntimeAllocationPolicy = ();
#[cfg(test)]
pub(super) type RuntimeAllocationPolicy = std::sync::atomic::AtomicBool;
#[cfg(test)]
impl AllocationPolicy for RuntimeAllocationPolicy {
    fn enabled<'a>(owner: impl FnOnce() -> &'a Self) -> bool {
        owner().load(Ordering::Acquire)
    }
}

#[cfg(test)]
pub(super) fn enabled() -> bool {
    enabled_in(crate::runtime::current())
}

pub(super) fn enabled_in(owner: &crate::runtime::Runtime) -> bool {
    RuntimeAllocationPolicy::enabled(|| &owner.gc.old_lab_policy)
}

pub(super) struct OldLab {
    inner: Mutex<Inner>,
    /// Monotonic logical bytes/objects; written only under `inner`, read
    /// without it by the allocation-policy byte merge.
    bytes: AtomicU64,
    objects: AtomicU64,
}

struct Inner {
    descriptors: layouts::DescriptorCache,
    active: bool,
    region: usize,
    base: usize,
    cursor: usize,
    limit: usize,
    reused: bool,
    sweep_pending: bool,
    starts: Option<Arc<concurrent_bitmap::ConcurrentMarkBits>>,
    marks: Option<Arc<concurrent_bitmap::ConcurrentMarkBits>>,
    /// Published `(offset, span)` entries of the current carve, ascending;
    /// `pending_index` separates the indexed prefix from the pending suffix.
    pending: Vec<(usize, usize)>,
    /// Already-indexed prefix retained in place across bounded remark retries.
    /// No prefix removal/copy and no repeated region insertion.
    pending_index: usize,
    pending_live: usize,
}

/// Heap-mutex-owned bookkeeping for one registered buffer.
pub(super) struct OldLabRecord {
    lab: Arc<OldLab>,
    observed_bytes: u64,
    observed_objects: u64,
}

impl OldLab {
    fn new() -> Self {
        Self {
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
            bytes: AtomicU64::new(0),
            objects: AtomicU64::new(0),
        }
    }
}

thread_local! {
    static LOCAL: Arc<OldLab> = Arc::new(OldLab::new());
    // `LOCAL` belongs to the runtime this thread serves; collectors this
    // thread only calls into explicitly keep separate labs by identity.
    static PRIVATE: std::cell::RefCell<IdMap<u64, Arc<OldLab>>> =
        std::cell::RefCell::new(IdMap::default());
}

fn with_local_in<R>(gc: &GcRuntime, f: impl FnOnce(&Arc<OldLab>) -> R) -> Option<R> {
    if gc.serves_current_thread() {
        return LOCAL.try_with(f).ok();
    }
    PRIVATE
        .try_with(|local| {
            let mut labs = local.borrow_mut();
            let lab = labs
                .entry(gc.policy_identity)
                .or_insert_with(|| Arc::new(OldLab::new()));
            f(lab)
        })
        .ok()
}

pub(super) fn span_for(payload_size: usize) -> Option<(usize, usize)> {
    let total = GC_HEADER_SIZE.checked_add(payload_size)?;
    Some((
        total,
        total.checked_next_multiple_of(GC_REGION_MARK_GRANULE)?,
    ))
}

impl OldLab {
    /// # Safety
    /// The aligned span must cover the header and payload without overflow. The type, payload
    /// extent and tracing mask must agree, including any required bitmap descriptor or native
    /// hooks. Initialize native fields before the object can be traced or finalized.
    unsafe fn bump<I: Initialization>(
        &self,
        inner: &mut Inner,
        phase: &std::sync::atomic::AtomicU8,
        metadata: raw_heap::TraceMetadata,
        span: usize,
        initialization: I,
    ) -> Option<HeapObject> {
        let raw_heap::TraceMetadata {
            type_id,
            layout_id,
            gc_ref_mask,
            payload_size,
        } = metadata;
        let total = GC_HEADER_SIZE + payload_size;
        if !inner.active || inner.limit - inner.cursor < span {
            return None;
        }
        let offset = inner.cursor;
        inner.cursor += span;
        let raw = (inner.base + offset) as *mut u8;
        // SAFETY: [offset, offset + span) lies in this buffer's exclusively
        // carved, unpublished part of a live region.
        unsafe { std::ptr::write_bytes(raw, 0, initialization.zeroed_bytes(span)) };
        // SAFETY: The checked bump reserved the complete aligned span and cleared its required prefix for this
        // metadata; the cursor has exclusive access.
        let descriptor = inner.descriptors.acquire(willow_abi::GcLayoutDescriptor {
            type_id: u64::from(type_id),
            layout_id,
            gc_ref_mask,
            size: total as u64,
        });
        // SAFETY: The carve owns the initialized span and transfers its descriptor reference.
        let object =
            unsafe { HeapObject::initialize_with_descriptor(raw, descriptor, GC_GENERATION_OLD) };
        let granule = offset / GC_REGION_MARK_GRANULE;
        // Same publication order as `OldRegion::allocate_object`.
        if phase.load(Ordering::Acquire) != 0 {
            inner.marks.as_ref().expect("active buffer").set(granule);
        }
        inner.starts.as_ref().expect("active buffer").set(granule);
        if inner.sweep_pending {
            object.begin_trace();
        }
        inner.pending.push((offset, span));
        inner.pending_live += total;
        self.bytes.fetch_add(total as u64, Ordering::Release);
        self.objects.fetch_add(1, Ordering::Release);
        Some(object)
    }
}

/// Whether this thread can still use its buffer; false during TLS teardown,
/// where allocation falls back to the per-object locked path.
pub(super) fn available() -> bool {
    LOCAL.try_with(|_| ()).is_ok()
}

pub(super) fn available_in(owner: &crate::runtime::Runtime) -> bool {
    if std::ptr::eq(owner, crate::runtime::current()) {
        available()
    } else {
        PRIVATE.try_with(|_| ()).is_ok()
    }
}

/// Allocation from this thread's active buffer without the heap mutex.
///
/// # Safety
/// The type, tracing metadata and payload size must satisfy the allocation contract of
/// willow_gc_alloc_layout, including reserved bitmap descriptors and native initialization.
/// The allocation span must cover the complete aligned header and payload.
pub(super) unsafe fn try_allocate<I: Initialization>(
    metadata: raw_heap::TraceMetadata,
    span: usize,
    initialization: I,
) -> Option<HeapObject> {
    LOCAL
        .try_with(|lab| {
            let mut inner = willow_abi::sync::recover_lock(lab.inner.lock());
            // SAFETY: The checked span covers the header plus this payload, rounded to the
            // region granule. The caller provides the matching trace metadata.
            unsafe {
                lab.bump(
                    &mut inner,
                    crate::runtime::current().mark_phase(),
                    metadata,
                    span,
                    initialization,
                )
            }
        })
        .ok()
        .flatten()
}

/// # Safety
/// The type, tracing metadata and payload size must satisfy the allocation contract of
/// willow_gc_alloc_layout, including reserved bitmap descriptors and native initialization.
/// The allocation span must cover the complete aligned header and payload.
pub(super) unsafe fn try_allocate_in<I: Initialization>(
    runtime: &crate::runtime::Runtime,
    metadata: raw_heap::TraceMetadata,
    span: usize,
    initialization: I,
) -> Option<HeapObject> {
    if std::ptr::eq(runtime, crate::runtime::current()) {
        // SAFETY: The allocation path forwards the validated payload extent, type and tracing
        // layout; its caller initializes native fields before collection.
        return unsafe { try_allocate(metadata, span, initialization) };
    }
    let owner = &*runtime.gc;
    with_local_in(owner, |lab| {
        let mut inner = willow_abi::sync::recover_lock(lab.inner.lock());
        // SAFETY: The checked span covers the header plus this payload, rounded to the region
        // granule. The caller provides the matching trace metadata.
        unsafe {
            lab.bump(
                &mut inner,
                owner.mark_phase(),
                metadata,
                span,
                initialization,
            )
        }
    })
    .flatten()
}

/// # Safety
/// The type, tracing metadata and payload size must satisfy the allocation contract of
/// willow_gc_alloc_layout, including reserved bitmap descriptors and native initialization.
/// The allocation span must cover the complete aligned header and payload.
pub(super) unsafe fn refill_and_allocate_in<I: Initialization>(
    owner: &crate::runtime::Runtime,
    state: &mut GcState,
    metadata: raw_heap::TraceMetadata,
    span: usize,
    initialization: I,
) -> Option<HeapObject> {
    with_local_in(&owner.gc, |lab| {
        RuntimePathObservation::old_lab_lookup(|| &owner.gc.path_observation);
        let key = Arc::as_ptr(lab) as usize;
        let index = match state.old_lab_indices.get(&key).copied() {
            Some(index) => {
                flush_in(&owner.gc, state, index, true);
                index
            }
            None => {
                state.old_lab_indices.insert(key, state.old_labs.len());
                state.old_labs.push(OldLabRecord {
                    lab: lab.clone(),
                    observed_bytes: lab.bytes.load(Ordering::Acquire),
                    observed_objects: lab.objects.load(Ordering::Acquire),
                });
                state.old_labs.len() - 1
            }
        };
        let LabCarve {
            region,
            offset,
            len,
            reused,
        } = carve_in(owner, state, span)?;
        let region_ref = &mut state.old_regions[region];
        region_ref.active_labs += 1;
        let mut inner = willow_abi::sync::recover_lock(lab.inner.lock());
        *inner = Inner {
            descriptors: std::mem::take(&mut inner.descriptors),
            active: true,
            region,
            base: region_ref.start(),
            cursor: offset,
            limit: offset + len,
            reused,
            sweep_pending: region_ref.sweep_pending,
            starts: Some(region_ref.mark_bitmap.bits.clone()),
            marks: Some(region_ref.concurrent_marks.clone()),
            pending: std::mem::take(&mut inner.pending),
            pending_index: 0,
            pending_live: 0,
        };
        // SAFETY: The checked span covers the header plus this payload, rounded to the region
        // granule. The caller provides the matching trace metadata.
        let object = unsafe {
            lab.bump(
                &mut inner,
                owner.gc.mark_phase(),
                metadata,
                span,
                initialization,
            )
        };
        drop(inner);
        state.old_lab_pending.insert(index);
        sync_record_in(&owner.gc, state, index);
        object
    })
    .flatten()
}

struct LabCarve {
    region: usize,
    offset: usize,
    len: usize,
    reused: bool,
}

/// Reserve a carve of at least `span` bytes. Prefers a span of at least
/// `OLD_LAB_MIN_BYTES` from the largest-available region, takes what the
/// largest region still offers for `span`, and otherwise reserves a region.
fn carve_in(owner: &crate::runtime::Runtime, state: &mut GcState, span: usize) -> Option<LabCarve> {
    while state
        .old_region_candidates
        .last()
        .is_some_and(|&(_, index)| state.old_regions[index].sweep_quarantined)
    {
        // Each stale candidate is discarded at most once during the sweep.
        state.old_region_candidates.pop_last();
    }
    if let Some(&(available, index)) = state.old_region_candidates.last()
        && available >= span
    {
        let minimum = OLD_LAB_MIN_BYTES.max(span).min(available);
        let (offset, len, reused) = state.old_regions[index]
            .carve(minimum, OLD_LAB_BYTES)
            .expect("candidate offers its indexed available span");
        let available = state.old_regions[index].available_span();
        state.old_region_candidates.pop_last();
        if available >= GC_HEADER_SIZE {
            state.old_region_candidates.insert((available, index));
        }
        return Some(LabCarve {
            region: index,
            offset,
            len,
            reused,
        });
    }
    let mut region = reserve_old_region_in(&owner.gc, state, RegionKind::Old, GC_OLD_REGION_SIZE)?;
    let (offset, len, reused) = region.carve(span, OLD_LAB_BYTES)?;
    let index = state.old_regions.len();
    state.old_addresses.insert(region.base as usize, index);
    state.old_regions.push(region);
    state.old_reserved_bytes += GC_OLD_REGION_SIZE;
    note_reservation_growth_in(owner, state);
    index_old_region(state, index);
    Some(LabCarve {
        region: index,
        offset,
        len,
        reused,
    })
}

/// Private registration retirement releases its TLS cache while the runtime
/// still owns the heap. Other runtimes' buffers on this thread stay untouched.
pub(super) fn retire_private_current_in(owner: &crate::runtime::Runtime) {
    if std::ptr::eq(owner, crate::runtime::current()) {
        return;
    }
    let local = PRIVATE
        .try_with(|labs| labs.borrow_mut().remove(&owner.gc.policy_identity))
        .ok()
        .flatten();
    let Some(lab) = local else {
        return;
    };
    let mut state = willow_abi::sync::recover_lock(owner.gc.heap.lock());
    if let Some(index) = state
        .old_lab_indices
        .get(&(Arc::as_ptr(&lab) as usize))
        .copied()
    {
        flush_in(&owner.gc, &mut state, index, true);
        remove_record(&mut state, index);
    }
}

/// `LOCAL` belongs to the runtime this thread serves. Before the thread
/// starts serving another runtime, retire the buffer from `previous` so it can
/// neither keep carving `previous`'s regions on behalf of the next runtime nor
/// be flushed by `previous`'s collector while the next runtime uses it.
pub(crate) fn retire_served_in(previous: &crate::runtime::Runtime) {
    let Ok(lab) = LOCAL.try_with(Arc::clone) else {
        return;
    };
    // Heap records retain their buffer; only `LOCAL` and this clone remain
    // for a buffer that was never registered, so skip `previous`'s heap.
    if Arc::strong_count(&lab) == 2 {
        return;
    }
    let mut state = willow_abi::sync::recover_lock(previous.gc.heap.lock());
    if let Some(index) = state
        .old_lab_indices
        .get(&(Arc::as_ptr(&lab) as usize))
        .copied()
    {
        flush_in(&previous.gc, &mut state, index, true);
        remove_record(&mut state, index);
    }
}

/// Visit each still-unindexed object without indexing it (diagnostics at a
/// stop). O(pending objects).
pub(super) fn for_each_unindexed(
    state: &GcState,
    mut visit: impl FnMut(HeapObject) -> Result<(), String>,
) -> Result<(), String> {
    for record in &state.old_labs {
        let inner = willow_abi::sync::recover_lock(record.lab.inner.lock());
        for &(offset, _) in &inner.pending[inner.pending_index..] {
            visit(
                HeapObject::from_raw((inner.base + offset) as *mut GcHeader)
                    .expect("pending buffer object has an initialized header"),
            )?;
        }
    }
    Ok(())
}

/// Runtime destruction needs payload finalization, not a new region index.
/// Visit each still-unindexed object once and invalidate every cached buffer
/// before the runtime releases its regions.
pub(super) fn finalize_unindexed(state: &GcState, mut finalize: impl FnMut(HeapObject)) {
    for record in &state.old_labs {
        let mut inner = willow_abi::sync::recover_lock(record.lab.inner.lock());
        inner.descriptors = Default::default();
        for &(offset, _) in &inner.pending[inner.pending_index..] {
            let object = HeapObject::from_raw((inner.base + offset) as *mut GcHeader)
                .expect("pending buffer object has an initialized header");
            finalize(object);
        }
        inner.active = false;
        inner.pending.clear();
        inner.pending_index = 0;
        inner.pending_live = 0;
    }
}

pub(super) fn forget_private_owner(identity: u64) {
    let _ = PRIVATE.try_with(|labs| labs.borrow_mut().remove(&identity));
}

fn sync_record_in(owner: &GcRuntime, state: &mut GcState, index: usize) {
    let record = &mut state.old_labs[index];
    let bytes = record.lab.bytes.load(Ordering::Acquire);
    let objects = record.lab.objects.load(Ordering::Acquire);
    let byte_delta = bytes.saturating_sub(record.observed_bytes);
    let object_delta = objects.saturating_sub(record.observed_objects);
    record.observed_bytes = bytes;
    record.observed_objects = objects;
    add_counts(owner, state, byte_delta, object_delta);
}

fn add_counts(owner: &GcRuntime, state: &mut GcState, bytes: u64, objects: u64) {
    owner.headroom.consume(bytes as usize);
    state.allocated_bytes = state.allocated_bytes.saturating_add(bytes as usize);
    state.total_allocated_bytes = state.total_allocated_bytes.saturating_add(bytes);
    state.total_allocs = state.total_allocs.saturating_add(objects);
    state.tlab_slow_allocations = state.tlab_slow_allocations.saturating_add(objects);
    state.old_region_allocations = state.old_region_allocations.saturating_add(objects);
}

/// Bytes-only merge for allocation-policy checks: one atomic load per buffer,
/// never a buffer lock, so policy sampling cannot stall an allocating owner.
pub(super) fn sync_bytes_in(owner: &GcRuntime, state: &mut GcState) {
    let mut bytes = 0u64;
    for record in &mut state.old_labs {
        let total = record.lab.bytes.load(Ordering::Acquire);
        bytes = bytes.saturating_add(total.saturating_sub(record.observed_bytes));
        record.observed_bytes = total;
    }
    owner.headroom.consume(bytes as usize);
    state.allocated_bytes = state.allocated_bytes.saturating_add(bytes as usize);
    state.total_allocated_bytes = state.total_allocated_bytes.saturating_add(bytes);
}

/// Insert a sorted pending suffix without rebuilding an existing index.
fn index_pending(target: &mut BTreeMap<usize, usize>, pending: &[(usize, usize)]) {
    if let [(offset, span)] = pending {
        match target.entry(*offset) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(*span);
            }
            std::collections::btree_map::Entry::Occupied(_) => panic!("buffer indexed twice"),
        }
        return;
    }
    assert!(
        pending.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "pending index must be sorted and unique"
    );
    if target.is_empty() {
        *target = pending.iter().copied().collect();
    } else {
        assert!(
            pending
                .iter()
                .all(|(offset, _)| !target.contains_key(offset)),
            "buffer indexed twice"
        );
        target.extend(pending.iter().copied());
    }
}

/// Index one buffer's pending objects into its region, keeping it active.
/// O(k log A) for k pending objects in a region of A indexed objects.
fn flush_in(owner: &GcRuntime, state: &mut GcState, index: usize, deactivate: bool) {
    {
        let GcState {
            old_labs,
            old_regions,
            old_addresses,
            old_region_reuses,
            ..
        } = &mut *state;
        let mut inner = willow_abi::sync::recover_lock(old_labs[index].lab.inner.lock());
        if inner.active || inner.pending_index < inner.pending.len() {
            inner.region = old_addresses.exact(inner.base).expect("live buffer region");
        }
        if inner.pending_index < inner.pending.len() {
            let region = &mut old_regions[inner.region];
            if inner.reused {
                *old_region_reuses = old_region_reuses
                    .saturating_add((inner.pending.len() - inner.pending_index) as u64);
            }
            index_pending(
                &mut region.allocations,
                &inner.pending[inner.pending_index..],
            );
            region.live_bytes = region.live_bytes.saturating_add(inner.pending_live);
            inner.pending.clear();
            inner.pending_index = 0;
            inner.pending_live = 0;
        }
        if deactivate && inner.active {
            // The unused tail [cursor, limit) stays a gap below `used` until
            // the region's next sweep rebuilds its free spans.
            inner.active = false;
            inner.starts = None;
            inner.marks = None;
            old_regions[inner.region].active_labs -= 1;
        }
    }
    // Objects counted after sweep could otherwise be freed before their bytes
    // were added, underflowing `allocated_bytes`.
    sync_record_in(owner, state, index);
    if deactivate {
        state.old_lab_pending.remove(index);
    }
}

fn retire(state: &mut GcState, index: usize) {
    flush_in(runtime(), state, index, true);
}

/// Index every pending object, keeping buffers active. Records of exited
/// threads are retired and dropped. O(T + pending objects).
pub(super) fn flush_all(state: &mut GcState) {
    flush_all_in(runtime(), state);
}

pub(super) fn flush_all_in(owner: &GcRuntime, state: &mut GcState) {
    for index in 0..state.old_labs.len() {
        flush_in(owner, state, index, false);
    }
    prune_in(owner, state);
}

/// Retire every buffer; the next allocation of each owner refills under the
/// heap mutex. O(T + pending objects).
pub(super) fn retire_all(state: &mut GcState) {
    retire_all_in(runtime(), state);
}

pub(super) fn retire_all_in(owner: &GcRuntime, state: &mut GcState) {
    for index in 0..state.old_labs.len() {
        flush_in(owner, state, index, true);
    }
    prune_in(owner, state);
}

pub(super) fn retire_bounded_in(
    owner: &GcRuntime,
    state: &mut GcState,
    budget: &mut old_cycle::RemarkBudget,
    work: &mut crate::gc_telemetry::stops::StopWorkV2,
) -> bool {
    retire_bounded_with_clock(
        owner,
        state,
        budget,
        work,
        crate::gc_telemetry::timestamp_ns,
    )
}

fn retire_bounded_with_clock(
    owner: &GcRuntime,
    state: &mut GcState,
    budget: &mut old_cycle::RemarkBudget,
    work: &mut crate::gc_telemetry::stops::StopWorkV2,
    mut now: impl FnMut() -> u64,
) -> bool {
    while let Some(index) = state.old_lab_pending.front() {
        if !budget.reserve(1, 0, now()) {
            return false;
        }
        let complete = {
            let GcState {
                old_labs,
                old_regions,
                old_addresses,
                old_region_reuses,
                ..
            } = &mut *state;
            let mut inner = willow_abi::sync::recover_lock(old_labs[index].lab.inner.lock());
            if !inner.active && inner.pending_index == inner.pending.len() {
                drop(inner);
                state.old_lab_pending.remove(index);
                continue;
            }
            if !budget.reserve(0, std::mem::size_of::<(usize, usize)>() as u64, now()) {
                return false;
            }
            inner.region = old_addresses.exact(inner.base).expect("live buffer region");
            let region = &mut old_regions[inner.region];
            if inner.active {
                // Revocation precedes indexing: a resumed owner must refill,
                // which also flushes this suffix before replacing the carve.
                inner.active = false;
                inner.starts = None;
                inner.marks = None;
                region.active_labs -= 1;
            }
            while inner.pending_index < inner.pending.len() {
                // One tuple and immutable header, never the carved payload.
                if !budget.reserve(
                    2,
                    (std::mem::size_of::<(usize, usize)>() + GC_HEADER_SIZE) as u64,
                    now(),
                ) {
                    break;
                }
                let (offset, span) = inner.pending[inner.pending_index];
                let object = HeapObject::from_raw((inner.base + offset) as *mut GcHeader)
                    .expect("pending allocation has a valid header");
                let logical_bytes = object.size();
                index_pending(&mut region.allocations, &[(offset, span)]);
                region.live_bytes = region.live_bytes.saturating_add(logical_bytes);
                inner.pending_live -= logical_bytes;
                if inner.reused {
                    *old_region_reuses = old_region_reuses.saturating_add(1);
                }
                inner.pending_index += 1;
                work.metadata_objects += 1;
                work.metadata_bytes +=
                    (std::mem::size_of::<(usize, usize)>() + GC_HEADER_SIZE) as u64;
            }
            let complete = inner.pending_index == inner.pending.len();
            if complete {
                assert_eq!(inner.pending_live, 0);
                inner.pending.clear();
                inner.pending_index = 0;
            }
            complete
        };
        sync_record_in(owner, state, index);
        if !complete {
            return false;
        }
        state.old_lab_pending.remove(index);
    }
    // Exited empty records are pruned by the existing post-resume sweep owner,
    // not an extra unchunked registry walk inside bounded normal remark.
    budget.reserve(0, 0, now())
}

/// Merge logical counters without enumerating pending objects. Initial mark
/// uses start-bit views and needs accounting, not per-object region indexes.
pub(super) fn sync_records_in(owner: &GcRuntime, state: &mut GcState) {
    for index in 0..state.old_labs.len() {
        sync_record_in(owner, state, index);
    }
}

#[cfg(test)]
/// Retire buffers carved from one region before its sweep visit. The region's
/// count skips the registry scan for the usual region with no buffer.
pub(super) fn retire_region(owner: &GcRuntime, state: &mut GcState, region: usize) {
    if state.old_regions[region].active_labs == 0 {
        return;
    }
    for index in 0..state.old_labs.len() {
        let in_region = {
            let inner = state.old_labs[index].lab.inner.lock().unwrap();
            inner.active && inner.base == state.old_regions[region].start()
        };
        if in_region {
            flush_in(owner, state, index, true);
        }
    }
}

#[cfg(test)]
/// Drop records of exited threads: only the registry still owns their
/// buffer. Retiring first indexes their objects and releases the region count.
fn prune(state: &mut GcState) {
    prune_in(runtime(), state);
}

fn prune_in(owner: &GcRuntime, state: &mut GcState) {
    let mut index = 0;
    while index < state.old_labs.len() {
        if Arc::strong_count(&state.old_labs[index].lab) == 1 {
            flush_in(owner, state, index, true);
            remove_record(state, index);
        } else {
            index += 1;
        }
    }
}

// The caller has indexed and deactivated this record under the heap lock.
// Repair the moved record's index and pending bit in constant expected time.
fn remove_record(state: &mut GcState, index: usize) {
    // A surviving TLS lab must not pin descriptors beyond its runtime registration.
    willow_abi::sync::recover_lock(state.old_labs[index].lab.inner.lock()).descriptors =
        Default::default();

    let last = state.old_labs.len() - 1;
    let moved_pending = state.old_lab_pending.remove(last);
    let removed = state.old_labs.swap_remove(index);
    state
        .old_lab_indices
        .remove(&(Arc::as_ptr(&removed.lab) as usize));
    if index != last {
        state
            .old_lab_indices
            .insert(Arc::as_ptr(&state.old_labs[index].lab) as usize, index);
    }
    if index != last && moved_pending {
        state.old_lab_pending.insert(index);
    }
}

/// Reset owns all region storage: retire buffers before region objects are
/// finalized, then forget every registration.
pub(super) fn reset(state: &mut GcState) {
    for index in 0..state.old_labs.len() {
        retire(state, index);
        willow_abi::sync::recover_lock(state.old_labs[index].lab.inner.lock()).descriptors =
            Default::default();
    }
    state.old_labs.clear();
    state.old_lab_indices.clear();
    state.old_lab_pending = Default::default();
}

#[cfg(test)]
pub(super) fn local_pending_for_test() -> usize {
    LOCAL.with(|lab| {
        let inner = lab.inner.lock().unwrap();
        inner.pending.len() - inner.pending_index
    })
}

#[cfg(test)]
#[path = "old_lab_tests.rs"]
mod tests;
