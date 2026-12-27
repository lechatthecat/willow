use super::*;

// ---------------------------------------------------------------------------
// TLAB state and chunk management
// ---------------------------------------------------------------------------

/// # Safety
/// The registered address must still identify its owner's initialized, aligned block.
/// Limit the borrow to the interval during which registration protects its storage.
pub(super) unsafe fn tlab_state_at<'a>(address: usize) -> &'a GcTlabState {
    // SAFETY: generated code passes the address of its aligned, zero-initialized
    // TLS block whose layout is locked by the compiler/runtime ABI tests.
    unsafe { &*(address as *const GcTlabState) }
}

pub(super) trait AccountingObservation {
    fn visited(&mut self) {}
}
#[cfg(not(test))]
#[derive(Default)]
pub(super) struct NoAccountingObservation {
    _disabled: (),
}
#[cfg(not(test))]
impl AccountingObservation for NoAccountingObservation {}
#[cfg(not(test))]
pub(super) type RuntimeAccountingObservation = NoAccountingObservation;
#[cfg(test)]
pub(super) type RuntimeAccountingObservation = usize;
#[cfg(test)]
impl AccountingObservation for usize {
    fn visited(&mut self) {
        *self += 1;
    }
}

/// Fast-path bytes this TLAB has allocated so far: retired chunks plus the
/// active chunk's bump distance past its slow-path first object. O(1).
pub(super) fn fast_bytes_total(record: &TlabStateRecord) -> u64 {
    let active = if record.current_chunk.is_some() {
        // SAFETY: records are removed before their owner's generated TLS expires.
        let cursor = unsafe { tlab_state_at(record.address) }
            .cursor
            .load(Ordering::Acquire);
        cursor.saturating_sub(record.chunk_fast_start) as u64
    } else {
        0
    };
    record.retired_fast_bytes.saturating_add(active)
}

/// Fast-path objects this TLAB has allocated so far. Materialize newly
/// initialized headers before counting starts, excluding the first slow object.
/// Across queries each header is visited once, plus O(chunk words) per query.
fn fast_allocations_total(
    record: &TlabStateRecord,
    chunks: &[BumpChunk],
    addresses: &address_index::AddressIndex,
) -> u64 {
    let active = record
        .current_chunk
        .and_then(|base| addresses.exact(base))
        .map_or(0, |index| {
            let chunk = &chunks[index];
            chunk
                .starts
                .sync(chunk.base as usize, &chunk.mark_bitmap.bits);
            (chunk.mark_bitmap.bits.count() as u64).saturating_sub(1)
        });
    record.retired_fast_allocations.saturating_add(active)
}

/// Bytes-only delta for allocation-path pacing; never scans start words.
fn read_tlab_bytes_delta(
    record: &mut TlabStateRecord,
    observation: &mut RuntimeAccountingObservation,
) -> u64 {
    observation.visited();
    let bytes = fast_bytes_total(record);
    let delta = bytes.saturating_sub(record.observed_fast_allocated_bytes);
    record.observed_fast_allocated_bytes = bytes;
    delta
}

fn read_tlab_allocations_delta(
    record: &mut TlabStateRecord,
    chunks: &[BumpChunk],
    addresses: &address_index::AddressIndex,
) -> u64 {
    let allocations = fast_allocations_total(record, chunks, addresses);
    let delta = allocations.saturating_sub(record.observed_fast_allocations);
    record.observed_fast_allocations = allocations;
    delta
}

#[cfg(test)]
pub(super) fn add_tlab_accounting(state: &mut GcState, allocations: u64, bytes: u64) {
    add_tlab_accounting_in(runtime(), state, allocations, bytes);
}

fn add_tlab_accounting_in(owner: &GcRuntime, state: &mut GcState, allocations: u64, bytes: u64) {
    state.total_allocs = state.total_allocs.saturating_add(allocations);
    state.total_allocated_bytes = state.total_allocated_bytes.saturating_add(bytes);
    state.young_allocation_clock = state.young_allocation_clock.saturating_add(bytes);
    state.tlab_fast_allocations = state.tlab_fast_allocations.saturating_add(allocations);
    state.tlab_fast_allocated_bytes = state.tlab_fast_allocated_bytes.saturating_add(bytes);
    owner.headroom.consume(bytes as usize);
    state.allocated_bytes = state.allocated_bytes.saturating_add(bytes as usize);
    state.young_allocated_bytes = state.young_allocated_bytes.saturating_add(bytes as usize);
}

#[cfg(test)]
/// Publish only the refilling owner's bytes: O(1) expected lookup and one
/// cursor read. Every refill publishes before replacing its chunk, so missing
/// bytes are bounded by one active chunk per TLAB, independent of refill count.
/// Old buffers likewise publish at refill/retirement and have one carve of lag.
/// Exact telemetry and collection snapshots still merge all records.
pub(super) fn sync_tlab_record_bytes(state: &mut GcState, address: usize) {
    sync_tlab_record_bytes_in(runtime(), state, address);
}
pub(super) fn sync_tlab_record_bytes_in(owner: &GcRuntime, state: &mut GcState, address: usize) {
    let record = state
        .tlab_states
        .get_mut(&address)
        .expect("registered TLAB");
    let bytes = read_tlab_bytes_delta(record, &mut state.tlab_accounting_observation);
    add_tlab_accounting_in(owner, state, 0, bytes);
}

/// Merge fast-path bytes for pacing and nursery triggers: O(TLABs), one cursor
/// load each. Object counts lag until [`sync_tlab_accounting`] or retirement.
pub(super) fn sync_tlab_bytes(state: &mut GcState) {
    sync_tlab_bytes_in(runtime(), state);
}

pub(super) fn sync_tlab_bytes_in(owner: &GcRuntime, state: &mut GcState) {
    let mut bytes = 0u64;
    for record in state.tlab_states.values_mut() {
        bytes = bytes.saturating_add(read_tlab_bytes_delta(
            record,
            &mut state.tlab_accounting_observation,
        ));
    }
    add_tlab_accounting_in(owner, state, 0, bytes);
    old_lab::sync_bytes_in(owner, state);
}

/// Merge fast-path bytes and object counts, for telemetry readers.
pub(super) fn sync_tlab_accounting(state: &mut GcState) {
    sync_tlab_accounting_in(runtime(), state);
}

pub(super) fn sync_tlab_accounting_in(owner: &GcRuntime, state: &mut GcState) {
    sync_tlab_counters(owner, state);
    // Index consumers retain the baseline full flush.
    old_lab::flush_all_in(owner, state);
}

pub(super) fn sync_tlab_accounting_unindexed_in(owner: &GcRuntime, state: &mut GcState) {
    sync_tlab_counters(owner, state);
    old_lab::sync_records_in(owner, state);
}

fn sync_tlab_counters(owner: &GcRuntime, state: &mut GcState) {
    let (mut allocations, mut bytes) = (0u64, 0u64);
    let GcState {
        tlab_states,
        tlab_chunks,
        tlab_addresses,
        tlab_accounting_observation,
        ..
    } = state;
    for record in tlab_states.values_mut() {
        bytes = bytes.saturating_add(read_tlab_bytes_delta(record, tlab_accounting_observation));
        allocations = allocations.saturating_add(read_tlab_allocations_delta(
            record,
            tlab_chunks,
            tlab_addresses,
        ));
    }
    add_tlab_accounting_in(owner, state, allocations, bytes);
}

thread_local! {
    // Marker workers normally own no generated TLAB. Their unregister path
    // must not rescan every mutator's allocation counters/records each cycle.
    pub(super) static HAS_REGISTERED_TLAB: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// # Safety
/// A non-null TLAB must be the initialized, naturally aligned allocation block of this mutator
/// in the selected runtime (initially zeroed). Keep its address and storage valid until
/// retirement AND removal from the registry, including during stops and teardown; only the
/// owning mutator may bump it, following the collector stop protocol.
#[cfg(test)]
pub(super) unsafe fn register_tlab_state(state: &mut GcState, address: usize) {
    // SAFETY: The mutator owns this initialized block at a stable address through retirement
    // and removal from this runtime.
    unsafe { register_tlab_state_in(runtime(), state, address) };
}

/// # Safety
/// A non-null TLAB must be the initialized, naturally aligned allocation block of this mutator
/// in the selected runtime (initially zeroed). Keep its address and storage valid until
/// retirement AND removal from the registry, including during stops and teardown; only the
/// owning mutator may bump it, following the collector stop protocol.
pub(super) unsafe fn register_tlab_state_in(gc: &GcRuntime, state: &mut GcState, address: usize) {
    if gc.serves_current_thread() {
        HAS_REGISTERED_TLAB.set(true);
    }
    state.tlab_states.entry(address).or_insert_with(|| {
        state
            .tlab_owners
            .entry(std::thread::current().id())
            .or_default()
            .insert(address);
        TlabStateRecord {
            last_allocation_minor: None,
            address,
            owner: std::thread::current().id(),
            current_chunk: None,
            chunk_fast_start: 0,
            retired_fast_allocations: 0,
            retired_fast_bytes: 0,
            assist_observed_fast_bytes: 0,
            observed_fast_allocations: 0,
            observed_fast_allocated_bytes: 0,
        }
    });
}

#[cfg(test)]
pub(super) fn retire_tlab_locked(state: &mut GcState, address: usize) {
    retire_tlab_locked_in(
        &crate::runtime::current().telemetry.footprint,
        state,
        address,
    );
}

pub(super) fn retire_tlab_locked_in(
    footprint: &crate::gc_telemetry::footprint::Counters,
    state: &mut GcState,
    address: usize,
) {
    let Some(record) = state.tlab_states.get_mut(&address) else {
        return;
    };
    if let Some(base) = record.current_chunk
        && let Some(index) = state.tlab_addresses.exact(base)
    {
        let chunk = &state.tlab_chunks[index];
        chunk.starts.seal(base, &chunk.mark_bitmap.bits);
    }
    // Fold the active chunk into the retired totals so the derived counts stay
    // continuous across retirement.
    record.retired_fast_bytes = fast_bytes_total(record);
    // SAFETY: the record owns this generated TLS state until unregister/reset.
    let tls = unsafe { tlab_state_at(record.address) };
    let cursor = tls.cursor.swap(0, Ordering::AcqRel);
    tls.limit.store(0, Ordering::Release);
    tls.start_bits.store(0, Ordering::Release);
    let current_chunk = record.current_chunk.take();
    if let Some(base) = current_chunk
        && let Some(index) = state.tlab_addresses.exact(base)
    {
        let chunk = &mut state.tlab_chunks[index];
        let start = chunk.base as usize;
        let end = start.saturating_add(chunk.capacity);
        chunk.used = cursor.clamp(start, end).saturating_sub(start);
        footprint.retired_tail((chunk.capacity - chunk.used) as u64);
        chunk.owner_state = None;
        assert!(
            chunk.header_offsets.is_empty(),
            "TLAB indexed more than once"
        );
        // Header indexing is deferred to the first walk that needs it
        // (`index_retired_chunk`), so a nursery chunk that dies entirely in
        // the next minor collection is never walked. Every
        // start bit but the slow-path first object came from the fast path.
        record.retired_fast_allocations = record
            .retired_fast_allocations
            .saturating_add((chunk.mark_bitmap.bits.count() as u64).saturating_sub(1));
    }
}

/// Build and validate the header index of a retired chunk that has none yet.
/// Returns the number of headers indexed: 0 for an indexed or empty chunk.
/// O(objects in the chunk), at most once per chunk.
///
/// The owner is stopped or retired; generated headers are immutable except
/// for collector liveness/generation fields. Header addresses come from the
/// published start bits rather than from chasing `offset += size`: each header
/// load is then independent of the previous one, and the size chain is only
/// compared, never used as an address. An unpublished header
/// shows up as a gap and an extra bit as an overlap.
pub(super) fn index_retired_chunk(chunk: &mut BumpChunk) -> usize {
    if !chunk.needs_index() {
        return 0;
    }
    let used = chunk.used;
    let mut expected = 0;
    let mut offsets = std::mem::take(&mut chunk.header_offsets);
    chunk.mark_bitmap.bits.for_each_set(|index| {
        let offset = index * GC_REGION_MARK_GRANULE;
        assert!(
            offset == expected && offset < used,
            "generated TLAB header was not published"
        );
        // SAFETY: `offset` is inside the retired prefix and equals the
        // end of the previous validated object, so it names a header.
        let object = HeapObject::from_raw(unsafe { chunk.base.add(offset) }.cast())
            .expect("retired TLAB start bit names a non-null header");
        let size = object.size();
        assert!(
            size >= GC_HEADER_SIZE
                && size <= used - offset
                && size.is_multiple_of(GC_REGION_MARK_GRANULE),
            "corrupt retired TLAB header"
        );
        offsets.push(u32::try_from(offset).expect("TLAB offset fits bounded chunk"));
        expected = offset + size;
    });
    assert!(expected == used, "generated TLAB header was not published");
    chunk.header_offsets = offsets;
    chunk.header_offsets.len()
}

#[cfg(test)]
/// Seal every active TLAB without indexing its headers. The minor collector
/// indexes only the chunks it touches; other callers use
/// `retire_all_tlabs_locked`.
pub(super) fn retire_all_tlabs_unindexed(state: &mut GcState) {
    retire_all_tlabs_unindexed_in(crate::runtime::current(), state);
}

pub(super) fn retire_all_tlabs_unindexed_in(owner: &crate::runtime::Runtime, state: &mut GcState) {
    sync_tlab_accounting_in(&owner.gc, state);
    retire_all_tlab_cursors(&owner.telemetry.footprint, state);
}

#[cfg(test)]
/// Initial mark captures start maps and must not index old-LAB objects while
/// retiring nursery cursors. Minor and baseline index consumers keep their flush.
pub(super) fn retire_all_tlabs_unindexed_for_mark(state: &mut GcState) {
    retire_all_tlabs_unindexed_for_mark_in(crate::runtime::current(), state);
}

pub(super) fn retire_all_tlabs_unindexed_for_mark_in(
    owner: &crate::runtime::Runtime,
    state: &mut GcState,
) {
    // Retirement keeps the derived totals continuous, so one sync afterwards
    // also publishes the fast allocations folded in from retired chunks.
    retire_all_tlab_cursors(&owner.telemetry.footprint, state);
    sync_tlab_accounting_unindexed_in(&owner.gc, state);
}

fn retire_all_tlab_cursors(
    footprint: &crate::gc_telemetry::footprint::Counters,
    state: &mut GcState,
) {
    // An allocator may have sealed its exhausted chunk before joining this
    // stop. Remember its minor epoch rather than counting only live cursors.
    // Non-minor stops preserve the evidence until the next minor consumes it.
    let allocators = state
        .tlab_states
        .values()
        .filter(|record| record.last_allocation_minor == Some(state.minor_collections))
        .count();
    state.young_allocators = state.young_allocators.max(allocators);
    let addresses: Vec<usize> = state.tlab_states.keys().copied().collect();
    for address in addresses {
        retire_tlab_locked_in(footprint, state, address);
    }
}

#[cfg(test)]
/// Seal every active TLAB and index every retired chunk that still lacks its
/// header index. Returns the headers indexed. O(chunks + newly indexed headers).
pub(super) fn retire_all_tlabs_locked(state: &mut GcState) -> usize {
    retire_all_tlabs_locked_in(crate::runtime::current(), state)
}

fn retire_all_tlabs_locked_in(owner: &crate::runtime::Runtime, state: &mut GcState) -> usize {
    retire_all_tlabs_unindexed_in(owner, state);
    state.tlab_chunks.iter_mut().map(index_retired_chunk).sum()
}

pub(super) fn retire_tlabs_with_work_in(
    owner: &crate::runtime::Runtime,
    state: &mut GcState,
    work: &mut crate::gc_telemetry::stops::StopWorkV2,
) {
    let headers = retire_all_tlabs_locked_in(owner, state) as u64;
    work.metadata_objects += headers;
    work.metadata_bytes += headers * GC_HEADER_SIZE as u64;
}

fn retire_owned_tlabs_locked_in(
    runtime: &crate::runtime::Runtime,
    state: &mut GcState,
    owner: ThreadId,
    unregister: bool,
) {
    let addresses: Vec<_> = state
        .tlab_owners
        .get(&owner)
        .into_iter()
        .flat_map(|addresses| addresses.iter().copied())
        .collect();
    for address in addresses {
        retire_tlab_record_locked_in(runtime, state, address, unregister);
    }
    if unregister {
        state.tlab_owners.remove(&owner);
    }
}

/// Retire one registered TLS block, folding its counters into the totals, and
/// optionally forget the record. The caller fixes up `tlab_owners`.
fn retire_tlab_record_locked_in(
    runtime: &crate::runtime::Runtime,
    state: &mut GcState,
    address: usize,
    unregister: bool,
) {
    let record = state
        .tlab_states
        .get_mut(&address)
        .expect("owner index has a TLS record");
    let bytes = read_tlab_bytes_delta(record, &mut state.tlab_accounting_observation);
    // Retirement at the initial root handshake starts this owner's epoch
    // after all pre-snapshot allocation. Do not bill it to the new cycle.
    record.assist_observed_fast_bytes = record.observed_fast_allocated_bytes;
    add_tlab_accounting_in(&runtime.gc, state, 0, bytes);
    retire_tlab_locked_in(&runtime.telemetry.footprint, state, address);
    // With no active chunk this merges only the retired count: O(1).
    let GcState {
        tlab_states,
        tlab_chunks,
        tlab_addresses,
        ..
    } = &mut *state;
    let record = tlab_states.get_mut(&address).expect("retired record");
    let allocations = read_tlab_allocations_delta(record, tlab_chunks, tlab_addresses);
    add_tlab_accounting_in(&runtime.gc, state, allocations, 0);
    if unregister {
        state.tlab_states.remove(&address);
    }
}

/// Retire and forget the TLS block at `address` if it is registered, e.g.
/// before the block's thread-local storage is destroyed. O(1) expected.
pub(super) fn unregister_tlab_state(address: usize) {
    unregister_tlab_state_in(crate::runtime::current(), address);
}

pub(super) fn unregister_tlab_state_in(owner: &crate::runtime::Runtime, address: usize) {
    // Same coord -> heap order as mutator unregistration, so a collector never
    // observes a half-retired record.
    let (lock, _) = &owner.gc.coord;
    let _coord = willow_abi::sync::recover_lock(lock.lock());
    let mut state = willow_abi::sync::recover_lock(owner.gc.heap.lock());
    let Some(thread) = state.tlab_states.get(&address).map(|record| record.owner) else {
        return;
    };
    retire_tlab_record_locked_in(owner, &mut state, address, true);
    if let Some(addresses) = state.tlab_owners.get_mut(&thread) {
        addresses.remove(&address);
        if addresses.is_empty() {
            state.tlab_owners.remove(&thread);
        }
    }
}

#[cfg(test)]
pub(super) fn retire_tlabs_for_thread(owner: ThreadId) {
    retire_tlabs_for_thread_in(crate::runtime::current(), owner);
}

pub(super) fn retire_tlabs_for_thread_in(runtime: &crate::runtime::Runtime, owner: ThreadId) {
    debug_assert_eq!(owner, std::thread::current().id());
    if std::ptr::eq(runtime, crate::runtime::current()) && !HAS_REGISTERED_TLAB.replace(false) {
        return;
    }
    {
        let mut heap = willow_abi::sync::recover_lock(runtime.gc.heap.lock());
        retire_owned_tlabs_locked_in(runtime, &mut heap, owner, true);
    }
}

/// Storage and start bitmaps for one TLAB chunk, prepared before the
/// refill takes the heap lock. Zeroing a complete chunk and allocating both bitmaps
/// inside the critical section serialized every concurrent refill. Dropping an uninstalled
/// value releases the storage.
pub(super) struct ChunkStorage {
    block: StorageBlock,
    header_offsets: Vec<u32>,
    mark_bitmap: RegionMarkBitmap,
    concurrent_marks: Arc<concurrent_bitmap::ConcurrentMarkBits>,
}

struct StorageBlock(*mut u8);

impl StorageBlock {
    fn layout() -> Layout {
        Layout::from_size_align(GC_TLAB_CHUNK_SIZE, std::mem::align_of::<GcHeader>())
            .expect("TLAB chunk layout is valid")
    }

    /// Hand the storage to a chunk, whose cleanup releases it.
    fn into_raw(self) -> *mut u8 {
        let base = self.0;
        std::mem::forget(self);
        base
    }
}

impl Drop for StorageBlock {
    fn drop(&mut self) {
        // SAFETY: an uninstalled block still owns its storage exclusively.
        unsafe { dealloc(self.0, Self::layout()) };
    }
}

impl ChunkStorage {
    /// Reinitialize an empty cache-owned extent for generated allocation.
    /// Runtime prefix allocation uses the explicit nonzeroed preparation policy.
    #[cfg(test)]
    pub(super) fn from_cached(chunk: BumpChunk) -> Self {
        Self::from_cached_initialized::<true>(chunk)
    }

    pub(super) fn from_cached_initialized<const ZEROED: bool>(chunk: BumpChunk) -> Self {
        debug_assert_eq!(chunk.used, 0);
        debug_assert!(chunk.owner_state.is_none());
        // SAFETY: the cache transferred exclusive ownership of this full extent.
        if ZEROED {
            // SAFETY: The detached cache extent is exclusively owned for its full capacity.
            unsafe { chunk.base.write_bytes(0, GC_TLAB_CHUNK_SIZE) };
        }
        Self {
            block: StorageBlock(chunk.base),
            header_offsets: chunk.header_offsets,
            mark_bitmap: chunk.mark_bitmap,
            concurrent_marks: chunk.concurrent_marks,
        }
    }

    /// `None` when the system allocator fails; no heap lock is needed.
    #[cfg(test)]
    pub(super) fn allocate(allocator: &RuntimeStorageAllocator) -> Option<Self> {
        Self::allocate_initialized::<true>(allocator)
    }

    pub(super) fn allocate_initialized<const ZEROED: bool>(
        allocator: &RuntimeStorageAllocator,
    ) -> Option<Self> {
        // SAFETY: The layout is nonzero and valid. Generated allocation requests
        // full zeroing; runtime allocation initializes each prefix before publication.
        let base = unsafe {
            if ZEROED {
                allocate_region_storage(allocator, StorageBlock::layout())
            } else {
                allocate_uninitialized_region_storage(allocator, StorageBlock::layout())
            }
        };
        (!base.is_null()).then(|| Self {
            block: StorageBlock(base),
            header_offsets: Vec::new(),
            mark_bitmap: RegionMarkBitmap::new(GC_TLAB_CHUNK_SIZE),
            concurrent_marks: Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                GC_TLAB_CHUNK_SIZE / GC_REGION_MARK_GRANULE,
            )),
        })
    }
}

#[cfg(test)]
pub(super) fn allocate_tlab_chunk(state: &mut GcState, owner_state: usize) -> Option<*mut u8> {
    let mut storage = ChunkStorage::allocate(&state.storage_allocator);
    install_tlab_chunk(crate::runtime::current(), state, owner_state, &mut storage)
}

/// Install `storage` as `owner_state`'s current chunk, taking it only when
/// the reservation admits it. O(1) expected under the heap lock.
pub(super) fn install_tlab_chunk(
    owner: &crate::runtime::Runtime,
    state: &mut GcState,
    owner_state: usize,
    storage: &mut Option<ChunkStorage>,
) -> Option<*mut u8> {
    if storage.is_none() || !can_reserve_in(&owner.gc, state, GC_TLAB_CHUNK_SIZE) {
        return None;
    }
    let ChunkStorage {
        block,
        header_offsets,
        mark_bitmap,
        concurrent_marks,
    } = storage
        .take()
        .expect("TLAB storage was reserved before chunk installation");
    let base = block.into_raw();
    owner.gc.tlab_ever_allocated.store(true, Ordering::Release);
    state
        .tlab_addresses
        .insert(base as usize, state.tlab_chunks.len());
    state.tlab_chunks.push(BumpChunk {
        starts: Arc::new(tlab_starts::TlabStarts::new(owner_state)),
        lookup_comparisons: crate::observation::Value::default(),
        base,
        capacity: GC_TLAB_CHUNK_SIZE,
        used: 0,
        owner_state: Some(owner_state),
        kind: RegionKind::Nursery,
        live_bytes: 0,
        mark_bitmap,
        concurrent_marks,
        header_offsets,
    });
    // Release pairs with the barrier's acquire: a value allocated here and
    // handed to another mutator invalidates that mutator's old-value cache.
    owner.gc.chunk_epoch.fetch_add(1, Ordering::Release);
    super::publish::install_chunk_owner(owner, state, state.tlab_chunks.len() - 1);
    let chunk = state
        .tlab_chunks
        .last()
        .expect("new TLAB chunk was appended before publication");
    owner.gc.root_tlabs.insert(chunk);
    // SAFETY: the generated TLS is owned by this allocation's mutator.
    unsafe { tlab_state_at(owner_state) }.start_bits.store(
        chunk.mark_bitmap.bits.words_ptr() as usize,
        Ordering::Release,
    );
    state.tlab_reserved_bytes = state.tlab_reserved_bytes.saturating_add(GC_TLAB_CHUNK_SIZE);
    note_reservation_growth_in(owner, state);
    state.tlab_refills = state.tlab_refills.saturating_add(1);
    super::minor::admit_refill_survivor(owner, state);
    let record = state
        .tlab_states
        .get_mut(&owner_state)
        .expect("TLAB state is registered before refill");
    record.current_chunk = Some(base as usize);
    record.last_allocation_minor = Some(state.minor_collections);
    Some(base)
}
