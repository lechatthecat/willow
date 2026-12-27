//! Stop-the-world minor collection, survivor copying, and tenuring.

use crate::diagnostic_settings::StressKind;
use std::alloc::{Layout, dealloc};
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;

#[cfg(test)]
use super::runtime;
use super::{
    DropFn, GC_GENERATION_OLD, GC_GENERATION_YOUNG, GC_HEADER_SIZE, GC_REGION_MARK_GRANULE,
    GcHeader, GcPayload, GcRuntime, GcState, HeapObject, MinorRegistrySnapshot, RegionKind,
    RootSlot, allocate_old_region_object_for_move_in, append_object_reference_slots,
    append_parked_roots, index_retired_chunk, minor_stack_roots, runtime_root_slots,
    tlab_payload_generation, verify_old_region_metadata, verify_remembered_set,
};

/// Collector-private address keys use the shared folded multiply; SipHash
/// dominated minor collection time.
pub(super) use crate::id_hash::IdHasher as AddressHasher;
type AddressMap<V> = HashMap<usize, V, BuildHasherDefault<AddressHasher>>;
type AddressSet = HashSet<usize, BuildHasherDefault<AddressHasher>>;

// Bound each old-epoch publication batch after minor relocation. Keep the
// initial scratch capacity and the flush threshold tied to the same policy.
const PUBLICATION_BATCH_SIZE: usize = 32;

#[cfg(test)]
#[path = "minor_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "minor_deferral_tests.rs"]
mod deferral_tests;

#[cfg(test)]
#[path = "remembered_card_tests.rs"]
mod card_tests;

#[cfg(test)]
#[path = "minor_m4_probe.rs"]
mod m4_probe;

#[cfg(test)]
#[path = "minor_overlap_tests.rs"]
mod overlap_tests;

trait MinorObservation {
    fn reset_policy_visits(&self) {}
    fn policy_visit(&self) {}
    fn page_query(&self) {}
    fn snapshot_keys(&self, _keys: usize) {}
}

#[cfg(not(test))]
#[derive(Default)]
pub(super) struct RuntimeMinorObservation {
    _disabled: (),
}
#[cfg(not(test))]
impl MinorObservation for RuntimeMinorObservation {}

#[cfg(test)]
#[derive(Default)]
pub(super) struct RuntimeMinorObservation {
    page_queries: std::cell::Cell<usize>,
    policy_visits: std::cell::Cell<usize>,
    snapshot_dedup_keys: std::cell::Cell<usize>,
}
#[cfg(test)]
impl MinorObservation for RuntimeMinorObservation {
    fn reset_policy_visits(&self) {
        self.policy_visits.set(0);
    }
    fn policy_visit(&self) {
        self.policy_visits.set(self.policy_visits.get() + 1);
    }
    fn page_query(&self) {
        self.page_queries.set(self.page_queries.get() + 1);
    }
    fn snapshot_keys(&self, keys: usize) {
        self.snapshot_dedup_keys.set(keys);
    }
}

struct MinorCollector<'a> {
    owner: &'a crate::runtime::Runtime,
    // Own only a reserve admitted by this collector; an outer admission
    // remains responsible for a reserve prepared before the stop.
    release_reserve_on_drop: bool,
    work: crate::gc_telemetry::MarkWork,
    stop_work: &'a mut crate::gc_telemetry::stops::StopWorkV2,
    state: &'a mut GcState,
    survivor_destination: Option<usize>,
    promotion_destination: Option<usize>,
    promotion_entries: Vec<(usize, usize)>,
    buffer_promotion_entries: bool,
    /// Chunks at indices below this existed before the cycle; later ones are
    /// survivor destinations allocated by this cycle.
    source_chunks: usize,
    chunk_pages: AddressMap<[usize; 2]>,
    last_chunk: std::cell::Cell<Option<usize>>,
    forwarded_objects: usize,
    forwarded_per_chunk: Vec<usize>,
    /// Source chunks holding a young object promoted in place this cycle.
    pinned_per_chunk: Vec<bool>,
    /// Bytes of published young objects that survived this cycle (moved,
    /// tenured or retained in place).
    survived_shared_bytes: u64,
    /// Bytes of those survivors that are still young afterwards: they stay
    /// counted as published-young until they are tenured or die.
    young_shared_bytes: u64,
    /// Published young bytes exist (logs are drained before the collector
    /// starts), so moved objects may be shared and are accounted.
    count_shared: bool,
    /// `count_shared` or `track_owners`: the one per-copy test of the
    /// publication bookkeeping, off in private-only programs.
    account_moves: bool,
    /// Task ownership is recorded only for the publication verifier, its
    /// sole reader (`gc::publish`): survivors then keep their owner, except
    /// the owners in this set, which handed their objects over with a task
    /// result: their survivors belong to no task.
    track_owners: Option<crate::id_hash::IdSet<u64>>,
    published: Vec<usize>,
    // Old edges from inline generated layouts scanned by this minor. Publish
    // after all relocated targets have their epoch marks, so new-to-new edges
    // do not create duplicate trace jobs.
    major_old_edges: AddressSet,
    already_queued: AddressSet,
    worklist: Vec<(HeapObject, bool)>,
    // Reuse storage across objects; trace hooks retain their existing Vec ABI.
    reference_slots: Vec<*mut *mut u8>,
    inline_types: [Option<(u32, bool, bool)>; 4],
    scanned: AddressSet,
    registry: std::sync::Arc<MinorRegistrySnapshot>,
}

impl Drop for MinorCollector<'_> {
    fn drop(&mut self) {
        self.release_promotion_destination();
        if self.release_reserve_on_drop {
            release_survivor_reserve(self.state);
        }
    }
}

impl<'a> MinorCollector<'a> {
    fn new(
        owner: &'a crate::runtime::Runtime,
        state: &'a mut GcState,
        registry: std::sync::Arc<MinorRegistrySnapshot>,
        stop_work: &'a mut crate::gc_telemetry::stops::StopWorkV2,
    ) -> Self {
        debug_assert!(
            state
                .tlab_chunks
                .iter()
                .all(|chunk| chunk.owner_state.is_none()),
            "minor collection requires retired TLABs"
        );
        // A newly retired chunk is indexed only when a sweep needs its
        // headers (or debug validation first finds a young object in it);
        // the collector wrote every survivor header. Young
        // membership is answered by the chunk index plus start bitmap, so no
        // per-object index is built for the (mostly dead) nursery.
        let release_reserve_on_drop = !state.survivor_reserve_active;
        if release_reserve_on_drop {
            prepare_survivor_reserve_in(owner, state);
        }
        let source_chunks = state.tlab_chunks.len();
        let count_shared = state.published_young_bytes != 0;
        let track_owners = super::publish::tracks_owners(owner).then(|| {
            std::mem::take(&mut *willow_abi::sync::recover_lock(
                owner.gc.publication.handed_over_owners.lock(),
            ))
        });
        let mut collector = Self {
            owner,
            release_reserve_on_drop,
            work: crate::gc_telemetry::MarkWork::default(),
            stop_work,
            state,
            survivor_destination: None,
            promotion_destination: None,
            promotion_entries: Vec::new(),
            buffer_promotion_entries: false,
            source_chunks,
            // Each fixed-size source chunk intersects at most two pages.
            // Reserve once before indexing rather than rehashing at every
            // growth threshold. Destination chunks can still grow this map.
            chunk_pages: AddressMap::with_capacity_and_hasher(
                source_chunks.saturating_mul(2),
                Default::default(),
            ),
            last_chunk: std::cell::Cell::new(None),
            forwarded_objects: 0,
            forwarded_per_chunk: vec![0; source_chunks],
            pinned_per_chunk: vec![false; source_chunks],
            survived_shared_bytes: 0,
            young_shared_bytes: 0,
            count_shared,
            account_moves: count_shared || track_owners.is_some(),
            track_owners,
            published: Vec::new(),
            major_old_edges: AddressSet::default(),
            already_queued: AddressSet::default(),
            worklist: Vec::new(),
            reference_slots: Vec::new(),
            inline_types: [None; 4],
            scanned: AddressSet::default(),
            registry,
        };
        for index in 0..source_chunks {
            collector.index_chunk(index);
        }
        collector
    }

    fn index_chunk(&mut self, index: usize) {
        let chunk = &self.state.tlab_chunks[index];
        let start = chunk.base as usize;
        let page_bytes = super::GC_TLAB_CHUNK_SIZE;
        for page in start / page_bytes..=(start + chunk.capacity - 1) / page_bytes {
            let candidates = self.chunk_pages.entry(page).or_insert([usize::MAX; 2]);
            *candidates
                .iter_mut()
                .find(|slot| **slot == usize::MAX)
                .expect("disjoint fixed-size chunks overlap at most two page candidates") = index;
        }
    }

    // This cycle's fixed-size chunks have at most two candidates per page.
    // Expected O(1) lookup; no ordered-region search for every live child.
    // The map is used only before sweep compacts the chunk vector.
    #[inline]
    fn chunk_index(&self, header: usize) -> Option<usize> {
        // Sequential graph edges usually stay in the same retired chunk. The
        // range is rechecked against current `used`; indices stay stable until
        // sweep, after which this collector's page index is no longer queried.
        if let Some(index) = self.last_chunk.get() {
            let chunk = &self.state.tlab_chunks[index];
            let base = chunk.base as usize;
            if header >= base && header < base + chunk.used {
                return Some(index);
            }
        }
        self.state.minor_observation.page_query();
        let index = self
            .chunk_pages
            .get(&(header / super::GC_TLAB_CHUNK_SIZE))?
            .iter()
            .copied()
            .filter(|&index| index != usize::MAX)
            .find(|&index| {
                let chunk = &self.state.tlab_chunks[index];
                let base = chunk.base as usize;
                header >= base && header < base + chunk.used
            });
        self.last_chunk.set(index);
        index
    }

    fn chunk_generation(&self, address: usize) -> Option<u8> {
        let header = address.checked_sub(GC_HEADER_SIZE)?;
        let index = self.chunk_index(header)?;
        super::object_in_retired_chunk(&self.state.tlab_chunks[index], address, false)
            .map(|object| object.generation())
    }

    /// The young object whose payload starts at `address`, if it lies in a
    /// nursery or survivor chunk that existed when this cycle began. Chunks
    /// created by `allocate_survivor` are destinations, never sources.
    /// Expected O(1) for the bounded page index and start bit,
    /// with full publication validation retained in debug builds.
    fn young_source(&mut self, address: usize) -> Option<HeapObject> {
        let header = address.checked_sub(GC_HEADER_SIZE)?;
        let index = self.chunk_index(header)?;
        if index >= self.source_chunks {
            return None;
        }
        let chunk = &mut self.state.tlab_chunks[index];
        let offset = header - chunk.base as usize;
        if chunk.kind == RegionKind::Pinned
            || offset >= chunk.used
            || !offset.is_multiple_of(GC_REGION_MARK_GRANULE)
            || !chunk.mark_bitmap.is_marked(offset)
        {
            return None;
        }
        #[cfg(debug_assertions)]
        {
            let indexed = index_retired_chunk(chunk) as u64;
            self.stop_work.metadata_objects += indexed;
            self.stop_work.metadata_bytes += indexed * GC_HEADER_SIZE as u64;
        }
        // SAFETY: the stopped mutator publishes a start bit only after fully
        // initializing its header. Retirement fixes the allocated prefix;
        // alignment, bounds and exact publication were checked above.
        let object = HeapObject::from_raw(unsafe { chunk.base.add(offset) }.cast())?;
        (object.allocated() && object.generation() == GC_GENERATION_YOUNG).then_some(object)
    }

    /// Retain a young object in place by promoting it where it lies. Only a
    /// hard memory budget uses this for young objects: a root published from
    /// runtime code that cannot be deferred, or a nursery object left without
    /// evacuation space. Root slots are rewritten instead (`scan_root_slot`).
    /// Children of a retained object can still move; its reference slots are
    /// updated when it is scanned.
    fn pin_root(&mut self, payload: *mut u8, source: PinSource) {
        if payload.is_null() || super::is_static_payload(payload) {
            return;
        }
        let address = payload as usize;
        if !self.scanned.insert(address) {
            return;
        }
        if let Some(object) = self.young_source(address) {
            if *self.owner.diagnostics.gc_verify_no_pin {
                crate::failure::fatal_invariant(&format!(
                    "WILLOW_GC_VERIFY_NO_PIN: minor collection pinned a young object ({})",
                    source.describe()
                ));
            }
            object.set_generation(GC_GENERATION_OLD);
            // young_source cached the stable index of this source chunk.
            let chunk = self.last_chunk.get().expect("validated young source chunk");
            self.pinned_per_chunk[chunk] = true;
            if self.state.concurrent_cycle.is_some() {
                self.published.push(address);
            }
            self.state.survivor_stats.pinned_promotions += 1;
            let size = object.size();
            if object.shared() {
                self.survived_shared_bytes += size as u64;
            }
            let stats = &mut self.state.survivor_stats;
            stats.pinned_bytes = stats.pinned_bytes.saturating_add(size as u64);
            stats.active_pin_bytes += size as u64;
            stats.active_pins += 1;
            stats.pin_reasons[source as usize] += 1;
            self.state.pin_records.insert(
                address,
                crate::gc_telemetry::GcPinRecord {
                    owner_allocation: address,
                    reason: source.describe(),
                    minor_epoch: self.state.minor_collections,
                    major_epoch: self.state.major_collections,
                    bytes: size as u64,
                },
            );
            self.state.young_allocated_bytes =
                self.state.young_allocated_bytes.saturating_sub(size);
            self.state.promoted_objects = self.state.promoted_objects.saturating_add(1);
            self.state.promoted_bytes = self.state.promoted_bytes.saturating_add(size as u64);
            self.worklist.push((object, true));
            return;
        }
        let old_object = super::find_old_region_object(self.state, address, false).or_else(|| {
            let index = self.chunk_index(address.checked_sub(GC_HEADER_SIZE)?)?;
            super::object_in_retired_chunk(&self.state.tlab_chunks[index], address, false)
        });
        if let Some(object) = old_object
            && object.allocated()
            && object.generation() == GC_GENERATION_OLD
        {
            self.worklist.push((object, true));
            #[cfg(debug_assertions)]
            return;
        }
        #[cfg(debug_assertions)]
        panic!("willow gc: invalid root 0x{address:x} during minor collection");
    }

    /// An object of a publication parked at this stop stays where it lies
    /// (the publisher holds its address): retain it as old, like a pinned
    /// root, and scan its slots. `source` was validated by `young_source`,
    /// which cached its chunk.
    fn retain_in_place(&mut self, source: HeapObject) {
        let address = source.payload().as_ptr() as usize;
        if !self.scanned.insert(address) {
            return;
        }
        source.set_generation(GC_GENERATION_OLD);
        let chunk = self.last_chunk.get().expect("validated young source chunk");
        self.pinned_per_chunk[chunk] = true;
        if self.state.concurrent_cycle.is_some() {
            self.published.push(address);
        }
        let size = source.size();
        if source.shared() {
            self.survived_shared_bytes += size as u64;
        }
        self.state.young_allocated_bytes = self.state.young_allocated_bytes.saturating_sub(size);
        self.state.promoted_objects = self.state.promoted_objects.saturating_add(1);
        self.state.promoted_bytes = self.state.promoted_bytes.saturating_add(size as u64);
        self.worklist.push((source, true));
    }

    /// An object of a publication parked at this stop: the publisher holds
    /// its address, so it stays in place, and its unshared children move
    /// with updated slots.
    fn retain_parked(&mut self, address: usize) {
        match self.young_source(address) {
            Some(source) if source.forwarded_to().is_none() => self.retain_in_place(source),
            Some(_) => {}
            None => self.pin_root(address as *mut u8, PinSource::OldOrForeign),
        }
    }

    /// Publication bookkeeping of one copy: survived (and, when still
    /// young, still published-young) bytes of a published object, and the
    /// task owner of a young survivor.
    #[cold]
    #[inline(never)]
    fn account_move(
        &mut self,
        source: HeapObject,
        source_chunk: usize,
        target: HeapObject,
        size: usize,
    ) {
        let young = target.generation() != GC_GENERATION_OLD;
        if self.count_shared && target.shared() {
            self.survived_shared_bytes += size as u64;
            if young {
                self.young_shared_bytes += size as u64;
            }
        }
        if young {
            self.keep_survivor_owner(source, source_chunk, target);
        }
    }

    /// Survivors stay owned by their allocating task (`gc::publish`). Only
    /// the publication verifier records owners, so this runs only with it on.
    /// One segment is the common case: O(1); otherwise a binary search over
    /// the source chunk's few task switches.
    #[cold]
    #[inline(never)]
    fn keep_survivor_owner(&mut self, source: HeapObject, source_chunk: usize, target: HeapObject) {
        let Some(handed_over) = self.track_owners.as_ref() else {
            return;
        };
        let source_base = self.state.tlab_chunks[source_chunk].base as usize;
        let owner = self
            .state
            .chunk_owners
            .get(&source_base)
            .map_or(0, |segments| {
                segments.owner_at(source.as_ptr() as usize - source_base)
            });
        let owner = if handed_over.contains(&owner) {
            0
        } else {
            owner
        };
        let index = self
            .survivor_destination
            .expect("a young survivor lies in the survivor destination");
        let chunk = &self.state.tlab_chunks[index];
        let (base, capacity) = (chunk.base as usize, chunk.capacity);
        self.state
            .chunk_owners
            .entry(base)
            .or_default()
            .mark_owner_from(target.as_ptr() as usize - base, capacity, owner);
    }

    /// A per-cycle bump cursor: destinations are never evacuation sources in
    /// this cycle, and no search over old survivor chunks is needed per copy.
    fn allocate_survivor(
        &mut self,
        source: HeapObject,
        size: usize,
        age: u8,
    ) -> Option<HeapObject> {
        use super::GC_TLAB_CHUNK_SIZE;
        if size > GC_TLAB_CHUNK_SIZE {
            return None;
        }
        if self.survivor_destination.is_none_or(|index| {
            let chunk = &self.state.tlab_chunks[index];
            chunk.capacity - chunk.used < size
        }) {
            // Storage, start bits, concurrent marks and header-offset capacity
            // were admitted before publishing the stop request.
            let chunk = self.state.survivor_reserve.pop()?;
            self.state.survivor_reserve_stats.available_bytes -= chunk.capacity as u64;
            self.state.survivor_reserve_stats.consumed_bytes += chunk.capacity as u64;
            let index = self.state.tlab_chunks.len();
            self.state.tlab_addresses.insert(chunk.base as usize, index);
            if !self.state.chunk_owners.is_empty() {
                // A survivor destination starts with no task owners: drop
                // those of an earlier life of the same chunk base.
                self.state.chunk_owners.remove(&(chunk.base as usize));
            }
            self.owner.gc.root_tlabs.insert(&chunk);
            self.state.tlab_chunks.push(chunk);
            // A survivor chunk joins the heap: cached outside-chunk values
            // may lie in it now.
            self.owner
                .gc
                .chunk_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            self.index_chunk(index);
            self.state.survivor_stats.survivor_space_reserved += GC_TLAB_CHUNK_SIZE as u64;
            self.survivor_destination = Some(index);
        }
        let chunk = &mut self.state.tlab_chunks[self
            .survivor_destination
            .expect("survivor allocation selected or installed a destination chunk")];
        // SAFETY: The stopped collector owns the live source and a distinct aligned span of
        // its full size. It transfers descriptor ownership to this destination.
        let target = unsafe {
            HeapObject::initialize_moved_at(chunk.base.add(chunk.used), source, GC_GENERATION_YOUNG)
        }?;
        // SAFETY: The stopped collector exclusively initializes this live survivor's header before
        // publishing it.
        unsafe {
            (*target.as_ptr()).age = age;
        }
        chunk
            .header_offsets
            .push(u32::try_from(chunk.used).expect("chunk offset fits u32"));
        chunk.mark_bitmap.mark_stopped(chunk.used);
        chunk.used += size;
        chunk.live_bytes += size;
        self.state.survivor_stats.survivor_space_live += size as u64;
        self.state.allocated_bytes += size;
        self.state.young_allocated_bytes += size;
        Some(target)
    }

    fn release_promotion_destination(&mut self) {
        if let Some(index) = self.promotion_destination.take() {
            if self.buffer_promotion_entries {
                // Bulk-build sorted starts once per fresh region rather than
                // updating its allocation tree on every promotion.
                // Include the ordinary allocator's first entry in that same
                // build. Collect-then-append would build and discard a second
                // BTreeMap for every fresh promotion region.
                let allocations = &mut self.state.old_regions[index].allocations;
                debug_assert_eq!(allocations.len(), 1);
                *allocations = std::mem::take(allocations)
                    .into_iter()
                    .chain(self.promotion_entries.drain(..))
                    .collect();
                self.buffer_promotion_entries = false;
            }
            super::index_old_region(self.state, index);
        }
    }

    /// The stopped collector exclusively fills one regular region. Re-key its
    /// candidate entry once per region rather than once per promoted object.
    fn allocate_promotion(
        &mut self,
        source: HeapObject,
        metadata: super::raw_heap::TraceMetadata,
    ) -> Option<HeapObject> {
        let size = GC_HEADER_SIZE + metadata.payload_size;
        if let Some(index) = self.promotion_destination {
            let allocated = if self.buffer_promotion_entries {
                // SAFETY: The stopped evacuation uses metadata and size from the live source
                // and transfers it once into a distinct region span.
                unsafe {
                    self.state.old_regions[index].allocate_fresh_promotion(
                        self.owner.gc.mark_phase(),
                        source,
                        size,
                        &mut self.promotion_entries,
                    )
                }
                .map(|object| (object, false))
            } else {
                // SAFETY: The stopped evacuation uses metadata and size from the live source
                // and transfers it once into a distinct region span.
                unsafe {
                    self.state.old_regions[index].allocate_object_for_move_buffered(
                        self.owner.gc.mark_phase(),
                        metadata,
                        Some(source),
                        None,
                    )
                }
            };
            if let Some((object, reused)) = allocated {
                super::account_old_region_allocation_in(
                    &self.owner.gc,
                    self.state,
                    size,
                    reused,
                    false,
                );
                return Some(object);
            }
            self.release_promotion_destination();
        }
        let previous_regions = self.state.old_regions.len();
        let object = allocate_old_region_object_for_move_in(
            self.owner,
            self.state,
            metadata,
            false,
            Some(source),
        )?;
        let index = self
            .state
            .old_addresses
            .candidate(object.as_ptr() as usize)
            .expect("promoted object has an old region");
        if self.state.old_regions[index].kind == RegionKind::Old {
            let available = self.state.old_regions[index].available_span();
            self.state.old_region_candidates.remove(&(available, index));
            self.promotion_destination = Some(index);
            self.buffer_promotion_entries = index >= previous_regions;
        }
        Some(object)
    }

    fn evacuate(&mut self, payload: *mut u8) -> *mut u8 {
        if payload.is_null() {
            return payload;
        }
        // Reference slots supplied by generated layouts and registered trace
        // hooks contain managed payloads. Most entries of a growing old array
        // already point to old objects: reject them before probing the nursery
        // page index. This is the same header proof used after scan_slot below.
        let object = HeapObject::from_payload(
            GcPayload::from_raw(payload)
                .expect("evacuation rejected null before constructing a payload"),
        );
        if object.generation() == GC_GENERATION_OLD {
            return payload;
        }
        // This slot already proves an exact allocated payload. Locate its
        // chunk only to distinguish pre-cycle sources from survivor targets;
        // root/publication boundaries still check exact start membership.
        let Some(index) = self.chunk_index(object.as_ptr() as usize) else {
            return payload;
        };
        if index >= self.source_chunks {
            return payload;
        }
        let chunk = &mut self.state.tlab_chunks[index];
        if chunk.kind == RegionKind::Pinned {
            return payload;
        }
        #[cfg(debug_assertions)]
        {
            let indexed = index_retired_chunk(chunk) as u64;
            self.stop_work.metadata_objects += indexed;
            self.stop_work.metadata_bytes += indexed * GC_HEADER_SIZE as u64;
        }
        debug_assert!(object.allocated());
        debug_assert!(
            chunk
                .mark_bitmap
                .is_marked(object.as_ptr() as usize - chunk.base as usize)
        );
        self.evacuate_source(object, payload)
    }

    /// `source` was validated once by the caller for this stopped cycle.
    fn evacuate_source(&mut self, source: HeapObject, payload: *mut u8) -> *mut u8 {
        if let Some(forwarded) = source.forwarded_to() {
            return forwarded.as_ptr();
        }

        let metadata = source.trace_metadata();
        let size = GC_HEADER_SIZE + metadata.payload_size;
        // young_source validated this exact source and cached its stable index.
        let source_chunk = self.last_chunk.get().expect("validated young source chunk");
        // SAFETY: the source is a validated young allocation under STW.
        let age = unsafe { (*source.as_ptr()).age }.saturating_add(1);
        let target = if age < self.state.tenuring.age() {
            self.allocate_survivor(source, size, age)
        } else {
            self.allocate_promotion(source, metadata)
        };
        let Some(target) = target else {
            if self.state.memory_limit_bytes.is_some()
                || (age < self.state.tenuring.age() && self.state.survivor_reserve.is_empty())
            {
                // A hard cap or exhausted pre-admitted reserve must not grow
                // survivor storage under STW. Retain in place, using the same
                // promotion path as value roots, and keep tracing it.
                self.state.survivor_reserve_stats.fallback_objects = self
                    .state
                    .survivor_reserve_stats
                    .fallback_objects
                    .saturating_add(1);
                self.pin_root(payload, PinSource::MemoryBudget);
                return payload;
            }
            crate::gc_telemetry::failure_record::emit_in(
                self.owner,
                "evacuation_allocation",
                "minor evacuation allocation failed without a region budget",
            );
            std::process::abort();
        };
        // SAFETY: source and target are distinct allocations with identical
        // payload sizes. Header/list metadata remains owned by the collector.
        unsafe {
            let from = source.payload().as_ptr();
            let to = target.payload().as_ptr();
            // Constant-sized scalar/pair payloads compile to direct loads and
            // stores instead of a general memcpy call for every tiny object.
            match metadata.payload_size {
                0 => {}
                8 => std::ptr::copy_nonoverlapping(from, to, 8),
                16 => std::ptr::copy_nonoverlapping(from, to, 16),
                size @ 17..=32 => {
                    // Two fixed-width copies cover every byte, including
                    // packed tails. The overlap is within the destination;
                    // source and destination allocations remain disjoint.
                    std::ptr::copy_nonoverlapping(from, to, 16);
                    std::ptr::copy_nonoverlapping(from.add(size - 16), to.add(size - 16), 16);
                }
                size => std::ptr::copy_nonoverlapping(from, to, size),
            }
        }
        // A published object moves like any young object: every holder is
        // stopped and visible to this collection, and the move copied its
        // shared byte (`gc::publish`). Without published young bytes no young
        // object is shared and the copy loop skips the accounting.
        if self.account_moves {
            self.account_move(source, source_chunk, target, size);
        }
        if target.generation() == GC_GENERATION_OLD {
            self.state.promoted_objects = self.state.promoted_objects.saturating_add(1);
            self.state.promoted_bytes = self.state.promoted_bytes.saturating_add(size as u64);
            self.state.survivor_stats.tenured_objects += 1;
            self.state.survivor_stats.tenured_bytes += size as u64;
        } else {
            self.state.survivor_stats.survivor_copies += 1;
            self.state.survivor_stats.survivor_bytes += size as u64;
        }
        self.state.moved_objects = self.state.moved_objects.saturating_add(1);
        let forwarded = target.payload().as_ptr();
        source.forward_to(target);
        self.forwarded_objects += 1;
        self.forwarded_per_chunk[source_chunk] += 1;
        if self.state.concurrent_cycle.is_some() {
            self.published.push(forwarded as usize);
        }
        if metadata.gc_ref_mask == 0 && self.inline_policy(metadata).0 {
            // A generated leaf has no slots to rewrite. Credit its scan here
            // instead of enqueueing and decoding the same header again.
            self.work.frame(
                metadata.layout_id,
                metadata.type_id,
                metadata.payload_size,
                0,
            );
            self.work.object(size, 0);
        } else {
            self.worklist.push((target, false));
        }
        forwarded
    }

    fn scan_slot(&mut self, slot: *mut *mut u8) {
        if slot.is_null() {
            return;
        }
        // SAFETY: slots come from layout masks or registered mutable trace hooks.
        let old = unsafe { *slot };
        let new = self.evacuate(old);
        if new != old {
            // SAFETY: minor collection owns all heap mutation under STW.
            unsafe { *slot = new };
        }
    }

    /// Evacuate a root slot's young referent and rewrite the slot.
    /// The slot is the holder's only copy across this collection, so the
    /// referent need not stay in place. A slot already rewritten earlier in
    /// this cycle (an aliased registration) names a destination and is left
    /// alone; old referents are traced as before.
    fn scan_root_slot(&mut self, slot: *mut *mut u8) {
        // SAFETY: published root slots stay valid while their owners are stopped.
        let value = unsafe { *slot };
        if value.is_null() {
            return;
        }
        if let Some(source) = self.young_source(value as usize) {
            let updated = self.evacuate_source(source, value);
            // SAFETY: the published root slot is writable under this stop.
            if updated != value {
                // SAFETY: During stopped evacuation the owner keeps these traced slots live and
                // writable. The published range bounds the scan.
                unsafe { *slot = updated };
            }
            return;
        }
        if !self.is_destination(value as usize) {
            self.pin_root(value, PinSource::OldOrForeign);
        }
    }

    /// Whether `address` names a destination, expected O(1).
    fn is_destination(&self, address: usize) -> bool {
        address
            .checked_sub(GC_HEADER_SIZE)
            .and_then(|header| self.chunk_index(header))
            .is_some_and(|index| index >= self.source_chunks)
    }

    // Both registries and the current major epoch are immutable throughout
    // this stopped minor. Cache only type dispatch, never payloads or liveness.
    #[inline]
    fn inline_policy(&mut self, metadata: super::raw_heap::TraceMetadata) -> (bool, bool) {
        let index = metadata.type_id as usize % self.inline_types.len();
        if let Some((id, inline, major)) = self.inline_types[index]
            && id == metadata.type_id
        {
            return (inline, major);
        }
        let inline = !willow_abi::is_bitmap_type(metadata.type_id)
            && !self.registry.trace.contains_key(&metadata.type_id);
        let major = inline
            && self
                .state
                .concurrent_cycle
                .as_ref()
                .is_some_and(|cycle| cycle.generated_inline(metadata));
        self.inline_types[index] = Some((metadata.type_id, inline, major));
        (inline, major)
    }

    fn scan_object(&mut self, object: HeapObject) {
        let address = object.payload().as_ptr() as usize;
        if !object.allocated() {
            return;
        }
        let metadata = object.trace_metadata();
        self.work.frame(
            metadata.layout_id,
            metadata.type_id,
            metadata.payload_size,
            metadata.gc_ref_mask,
        );
        let (inline, scanned_for_major) = self.inline_policy(metadata);
        let old_owner = object.generation() == GC_GENERATION_OLD;
        let mut has_young_child = false;
        if inline {
            let words = (metadata.payload_size / super::GC_STORAGE_WORD_BYTES).min(64);
            let mut mask =
                metadata.gc_ref_mask & u64::MAX.checked_shr((64 - words) as u32).unwrap_or(0);
            self.work.object(
                GC_HEADER_SIZE + metadata.payload_size,
                mask.count_ones() as usize,
            );
            while mask != 0 {
                let index = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                has_young_child |= self.scan_reference_slot(
                    object.payload_slot(index),
                    scanned_for_major,
                    old_owner,
                );
            }
        } else if let Some((first, count)) = (metadata.gc_ref_mask == 0)
            // SAFETY: This scan runs on the retained object at its final address
            // for this minor. Mutators stay stopped while we rewrite its initialized slots.
            .then(|| unsafe {
                crate::array::minor_reference_range(
                    metadata.type_id,
                    self.registry.trace.get(&metadata.type_id).copied(),
                    object.payload().as_ptr(),
                )
            })
            .flatten()
        {
            self.work
                .object(GC_HEADER_SIZE + metadata.payload_size, count);
            if old_owner && super::remembered::card_array_capacity(object).is_some() {
                // Large old buffers stay remembered per card, not as a whole.
                let cards = count.div_ceil(super::remembered::ARRAY_CARD_SLOTS);
                for card in 0..cards {
                    self.scan_array_card(address, first, count, card);
                }
                return;
            }
            for index in 0..count {
                // Built-in buffer length bounds this contiguous slot range.
                has_young_child |=
                    // SAFETY: During stopped evacuation the owner keeps these traced slots live
                    // and writable. The published range bounds the scan.
                    self.scan_reference_slot(unsafe { first.add(index) }, false, old_owner);
            }
        } else {
            let mut slots = std::mem::take(&mut self.reference_slots);
            append_object_reference_slots(object, &self.registry.trace, &mut slots);
            self.work.object(
                GC_HEADER_SIZE + metadata.payload_size,
                slots.iter().filter(|slot| !slot.is_null()).count(),
            );
            for &slot in &slots {
                has_young_child |= self.scan_reference_slot(slot, scanned_for_major, old_owner);
            }
            slots.clear();
            self.reference_slots = slots;
        }
        if has_young_child {
            super::barrier::remember_owner(self.state, address);
        }
    }

    /// Scan the slots of one card of the old card-remembered buffer `owner`
    /// (element slots start at `first`, `len` are traced), and record the card
    /// again when it still holds a young child. Returns the slots visited.
    fn scan_array_card(
        &mut self,
        owner: usize,
        first: *mut *mut u8,
        len: usize,
        card: usize,
    ) -> usize {
        let start = card.saturating_mul(super::remembered::ARRAY_CARD_SLOTS);
        let end = start
            .saturating_add(super::remembered::ARRAY_CARD_SLOTS)
            .min(len);
        let mut young = false;
        for index in start..end {
            // SAFETY: `len` is the buffer's published traced prefix.
            young |= self.scan_reference_slot(unsafe { first.add(index) }, false, true);
        }
        if young {
            super::barrier::remember_card(self.state, owner, card);
        }
        end.saturating_sub(start)
    }

    /// Scan only the recorded cards of a card-remembered old buffer. A buffer
    /// whose trace hook was replaced falls back to a whole-owner scan.
    fn scan_remembered_cards(&mut self, owner: usize, cards: Vec<usize>) {
        let object = HeapObject::from_payload(
            GcPayload::from_raw(owner as *mut u8)
                .expect("remembered card owner is a non-null managed payload"),
        );
        let metadata = object.trace_metadata();
        let range = (metadata.gc_ref_mask == 0)
            // SAFETY: The remembered old buffer cannot move during a minor. Stopped
            // mutators give the collector exclusive access through the last card scan.
            .then(|| unsafe {
                crate::array::minor_reference_range(
                    metadata.type_id,
                    self.registry.trace.get(&metadata.type_id).copied(),
                    owner as *mut u8,
                )
            })
            .flatten();
        let Some((first, len)) = range else {
            self.pin_root(owner as *mut u8, PinSource::RememberedOwner);
            return;
        };
        let mut slots = 0usize;
        for card in cards {
            slots += self.scan_array_card(owner, first, len, card);
        }
        self.work.remembered_card_slots(slots);
    }

    fn scan_reference_slot(
        &mut self,
        slot: *mut *mut u8,
        scanned_for_major: bool,
        old_owner: bool,
    ) -> bool {
        if slot.is_null() {
            return false;
        }
        if scanned_for_major {
            // Record old children before evacuation; newly promoted children
            // are credited and published by this stopped minor itself.
            // SAFETY: During stopped evacuation the owner keeps these traced slots live and
            // writable. The published range bounds the scan.
            let child = unsafe { *slot };
            if let Some(payload) = GcPayload::from_raw(child)
                && HeapObject::from_payload(payload).generation() == GC_GENERATION_OLD
            {
                self.major_old_edges.insert(child as usize);
            }
        }
        self.scan_slot(slot);
        if old_owner {
            // SAFETY: During stopped evacuation the owner keeps these traced slots live and
            // writable. The published range bounds the scan.
            let child = unsafe { *slot };
            if let Some(payload) = GcPayload::from_raw(child) {
                return HeapObject::from_payload(payload).generation() == GC_GENERATION_YOUNG;
            }
        }
        false
    }

    fn snapshot_roots(&self) -> Vec<*mut u8> {
        let mut mark_roots = Vec::new();
        if let Some(cycle) = self.state.concurrent_cycle.as_ref() {
            assert_eq!(
                cycle
                    .active_drains
                    .load(std::sync::atomic::Ordering::Acquire),
                0
            );
            let mut seen = AddressSet::default();
            let mut retain = |address, transport| {
                if self.chunk_generation(address) == Some(GC_GENERATION_YOUNG)
                    && if transport {
                        seen.insert(address)
                    } else {
                        !seen.contains(&address)
                    }
                {
                    mark_roots.push(address as *mut u8);
                }
            };
            cycle.queue.remap_stopped(|object| {
                retain(object.addr(), true);
                Some(object)
            });
            for &address in willow_abi::sync::recover_lock(cycle.deferred.lock()).iter() {
                retain(address, true);
            }
            for &address in willow_abi::sync::recover_lock(cycle.unindexed.lock()).iter() {
                retain(address, true);
            }
            for chunk in &self.state.tlab_chunks {
                if chunk.kind == RegionKind::Pinned {
                    continue;
                }
                let bits = if cycle.objects.contains_extent(chunk.base as usize) {
                    &chunk.concurrent_marks
                } else {
                    // Post-capture nursery extents inherit black allocation. Keep
                    // their starts alive through relocation before making them
                    // visible to the old epoch's explicit bitmap/index.
                    &chunk.mark_bitmap.bits
                };
                bits.for_each_set(|bit| {
                    let address =
                        chunk.base as usize + bit * GC_REGION_MARK_GRANULE + GC_HEADER_SIZE;
                    // Bits are unique within disjoint extents. Only queued
                    // transports need a dedup entry; never insert every marked
                    // survivor into a second per-object hash table.
                    retain(address, false);
                });
            }
            self.state.minor_observation.snapshot_keys(seen.len());
        }
        mark_roots
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one stopped collection owns source headers through pinning, evacuation, transport remapping and sweep; keeping these phases together exposes reclamation order and telemetry guard lifetimes without extra survivor walks"
    )]
    fn run(
        mut self,
        roots: MinorRoots,
        remembered: super::remembered::RememberedSet,
    ) -> (usize, crate::gc_telemetry::MarkWork) {
        let started = std::time::Instant::now();
        self.work.remembered_owners = remembered.len() as u64;
        let cpu_start = crate::gc_telemetry::workers::thread_cpu_ns();
        let evacuation = crate::gc_telemetry::measurement::Span::for_runtime(
            self.owner,
            crate::gc_telemetry::measurement::Phase::Evacuation,
        );
        let root_scan = crate::gc_telemetry::measurement::Span::fused_roots_in(self.owner);
        let count = roots.slots.len() + roots.values.len();
        self.work.root_scan_bytes = crate::gc_telemetry::MarkWork::roots(count).root_scan_bytes;
        self.stop_work.root_values += count as u64;
        // Value roots cannot be rewritten, so retain them in place before any
        // slot evacuates: a slot aliasing one of them then observes an old
        // object and keeps its value.
        // Explicit loans take attribution precedence over runtime-stack aliases.
        for &(root, source) in &roots.values {
            if source == PinSource::ScopedLoan {
                self.pin_root(root, source);
            }
        }
        for (root, source) in roots.values {
            if source != PinSource::ScopedLoan {
                self.pin_root(root, source);
            }
        }
        for address in self.owner.gc.publication.parked_objects() {
            self.retain_parked(address);
        }
        let remembered_scan = crate::gc_telemetry::pause::Span::new(
            &self.owner.telemetry.pause,
            crate::gc_telemetry::pause::Component::Remembered,
        );
        let (whole, carded) = remembered.into_parts();
        for owner in whole {
            // The set was taken; `scan_object` re-remembers owners that keep
            // a young child after this collection.
            HeapObject::from_payload(
                GcPayload::from_raw(owner as *mut u8)
                    .expect("remembered owner registry contains non-null managed payloads"),
            )
            .set_remembered(false);
            self.pin_root(owner as *mut u8, PinSource::RememberedOwner);
        }
        for (owner, cards) in carded {
            // Card-remembered buffers keep a clear header flag; only cards
            // still holding a young child are recorded again.
            self.scan_remembered_cards(owner, cards);
        }
        drop(remembered_scan);
        for slot in roots.slots {
            self.scan_root_slot(slot);
        }
        drop(root_scan);
        while let Some((object, root)) = self.worklist.pop() {
            // Evacuation queues each new destination once. A repeated root slot
            // may also pin a promoted destination; the root entry owns its scan.
            // Keep the dedup set proportional to roots/pins, not all survivors.
            if !root && self.scanned.contains(&(object.payload().as_ptr() as usize)) {
                continue;
            }
            self.scan_object(object);
        }

        self.release_promotion_destination();

        // All referents have moved, but source headers remain valid until sweep.
        // Translate every transport before freeing storage, including legacy and
        // not-yet-indexed work. Old/pinned referents keep their identity.
        if let Some(cycle) = self.state.concurrent_cycle.clone() {
            let remap = |address: usize| -> Option<usize> {
                if self.chunk_generation(address) == Some(GC_GENERATION_YOUNG)
                    && !self.is_destination(address)
                {
                    let source = HeapObject::from_payload(GcPayload::from_raw(address as *mut u8)?);
                    return source.forwarded_to().map(|new| new.as_ptr() as usize);
                }
                Some(address)
            };
            // Only queue-owned addresses need a dedup entry. Building the
            // complement from every copied object adds an avoidable O(V) table
            // even when the old marker queue is empty.
            let mut already_queued = AddressSet::default();
            cycle.queue.remap_stopped(|object| {
                let address = remap(object.addr())?;
                already_queued.insert(address);
                crate::gc_mark_queue::ObjectRef::from_addr(address)
            });
            cycle.remap_recovery_native_retries(remap);
            let mut deferred = willow_abi::sync::recover_lock(cycle.deferred.lock());
            *deferred = deferred.iter().copied().filter_map(&remap).collect();
            let mut unindexed = willow_abi::sync::recover_lock(cycle.unindexed.lock());
            *unindexed = unindexed.iter().copied().filter_map(remap).collect();
            self.already_queued = already_queued;
        }
        drop(evacuation);
        let cpu = cpu_start
            .zip(crate::gc_telemetry::workers::thread_cpu_ns())
            .and_then(|(a, b)| b.checked_sub(a));
        self.work.cpu_ns = cpu.unwrap_or(0);
        self.work.cpu_incomplete = cpu.is_none();

        self.work.mark_ns = crate::gc_telemetry::elapsed_ns(started);
        crate::gc_telemetry::milestones::reached(crate::gc_telemetry::GcStage::MarkComplete);
        let mut reclaimed_bytes = 0usize;
        let mut reclaimed_young = 0u64;
        // Nursery runs are usually one type; skip the registry probe for them.
        let mut last_type: Option<(u32, Option<DropFn>)> = None;
        let poison_moved = moved_sources_poisoned(&self.owner.diagnostics);
        self.state.survivor_stats.survivor_space_reserved = 0;
        self.state.survivor_stats.survivor_space_live = 0;
        let mut chunk_identities: Vec<_> = (0..self.state.tlab_chunks.len()).collect();
        let mut chunk_positions = vec![None; self.state.tlab_chunks.len()];
        let mut chunk_index = 0usize;
        while chunk_index < self.state.tlab_chunks.len() {
            // No allocation in an already-pinned chunk changes during a minor.
            // Keep its bitmap/live bytes and its identity for address remapping.
            if self.state.tlab_chunks[chunk_index].kind == RegionKind::Pinned {
                chunk_index += 1;
                continue;
            }
            let base = self.state.tlab_chunks[chunk_index].base;
            let used = self.state.tlab_chunks[chunk_index].used;
            let identity = chunk_identities[chunk_index];
            if identity >= self.source_chunks {
                // A destination of this cycle holds only the young copies
                // `allocate_survivor` indexed and marked: its offsets, start
                // bits and live bytes are already exact. Re-walking it would
                // revisit every survivor once more.
                let chunk = &self.state.tlab_chunks[chunk_index];
                debug_assert_eq!(chunk.kind, RegionKind::Survivor);
                debug_assert_eq!(chunk.live_bytes, chunk.used);
                debug_assert_eq!(chunk.header_offsets.len(), chunk.mark_bitmap.bits.count());
                let stats = &mut self.state.survivor_stats;
                stats.survivor_space_reserved += chunk.capacity as u64;
                stats.survivor_space_live += chunk.live_bytes as u64;
                chunk_index += 1;
                continue;
            }
            let source_objects = if !poison_moved && self.forwarded_per_chunk[identity] != 0 {
                let chunk = &self.state.tlab_chunks[chunk_index];
                if chunk.needs_index() {
                    chunk.mark_bitmap.bits.count()
                } else {
                    chunk.header_offsets.len()
                }
            } else {
                0
            };
            if !poison_moved
                && self.forwarded_per_chunk[identity] != 0
                && (self.forwarded_per_chunk[identity] == source_objects
                    || self.sparse_survivor_chunk_is_dead(chunk_index, identity))
            {
                // Every published object in this chunk was forwarded exactly
                // once, or the rest are unreachable young objects without
                // drop hooks. Descriptor ownership moved with each
                // destination; no source owns a drop or descriptor release.
                // Discard the whole prefix without decoding every header.
                let objects = source_objects as u64;
                self.stop_work.swept_objects += objects;
                reclaimed_young += objects;
                self.state.allocated_bytes = self.state.allocated_bytes.saturating_sub(used);
                self.state.young_allocated_bytes =
                    self.state.young_allocated_bytes.saturating_sub(used);
                reclaimed_bytes = reclaimed_bytes.saturating_add(used);
                self.release_chunk(chunk_index, &mut chunk_identities);
                continue;
            }
            if self.state.tlab_chunks[chunk_index].needs_index() {
                // An unindexed chunk can now also contain forwarded or
                // pinned sources. Those require the shortcuts above or a
                // complete sweep below, including relocation poisoning.
                if self.forwarded_per_chunk[identity] == 0
                    && !self.pinned_per_chunk[identity]
                    && !self.may_drop(chunk_index)
                {
                    // Nothing to run per object: account the whole chunk from
                    // its bump prefix and start-bit popcount, O(chunk words).
                    let objects = self.state.tlab_chunks[chunk_index].mark_bitmap.bits.count();
                    #[cfg(debug_assertions)]
                    self.verify_dead_chunk(chunk_index);
                    self.stop_work.swept_objects += objects as u64;
                    reclaimed_young += objects as u64;
                    self.state.allocated_bytes = self.state.allocated_bytes.saturating_sub(used);
                    self.state.young_allocated_bytes =
                        self.state.young_allocated_bytes.saturating_sub(used);
                    reclaimed_bytes = reclaimed_bytes.saturating_add(used);
                    self.release_chunk(chunk_index, &mut chunk_identities);
                    continue;
                }
                // Drops, retained objects and poisoning need a per-object
                // walk; build the complete validated index first.
                let indexed = index_retired_chunk(&mut self.state.tlab_chunks[chunk_index]) as u64;
                self.stop_work.metadata_objects += indexed;
                self.stop_work.metadata_bytes += indexed * GC_HEADER_SIZE as u64;
            }
            let mut has_allocated = false;
            let mut live_bytes = 0usize;
            self.state.tlab_chunks[chunk_index].mark_bitmap.clear();
            // Retirement and survivor copying index every header, so visit the
            // index instead of chasing `offset += size`; independent header
            // loads overlap instead of serializing on the previous header.
            let offsets = std::mem::take(&mut self.state.tlab_chunks[chunk_index].header_offsets);
            debug_assert!(
                offsets.last().is_none_or(|&last| {
                    // SAFETY: indexed offsets name headers in the retired prefix.
                    let object = HeapObject::from_raw(unsafe { base.add(last as usize) }.cast())
                        .expect("indexed TLAB header is non-null");
                    last as usize + object.size() == used
                }) && (used == 0) == offsets.is_empty(),
                "minor collection requires a complete TLAB header index"
            );
            for &offset in &offsets {
                let offset = offset as usize;
                self.stop_work.metadata_objects += 1;
                self.stop_work.metadata_bytes += GC_HEADER_SIZE as u64;
                // SAFETY: minor collection has already validated this retired prefix.
                let object = HeapObject::from_raw(unsafe { base.add(offset) }.cast())
                    .expect("TLAB header address is non-null");
                // Young objects left in a source chunk were either copied
                // (forwarded) or unreachable; reclaim both in this same walk.
                if object.allocated() && object.generation() == GC_GENERATION_YOUNG {
                    self.stop_work.swept_objects += 1;
                    let size = object.size();
                    let type_id = object.type_id();
                    let drop_fn = match last_type {
                        Some((cached, drop_fn)) if cached == type_id => drop_fn,
                        _ => {
                            let drop_fn = self.registry.drops.get(&type_id).copied();
                            last_type = Some((type_id, drop_fn));
                            drop_fn
                        }
                    };
                    let forwarded = object.forwarded_to().is_some();
                    if let Some(drop_fn) = drop_fn
                        && !forwarded
                    {
                        // SAFETY: unreachable young objects still own their runtime payload.
                        unsafe {
                            super::run_drop_hook(
                                &self.owner.gc,
                                drop_fn,
                                object.payload().as_ptr(),
                                crate::observation::Value::new(|| type_id),
                            )
                        };
                    }
                    if poison_moved && forwarded {
                        // A holder that kept the pre-move address instead of
                        // reloading its root slot now reads poison, not a
                        // plausible stale copy.
                        // SAFETY: the moved source payload is collector-owned.
                        unsafe {
                            std::ptr::write_bytes(
                                object.payload().as_ptr(),
                                MOVED_PAYLOAD_POISON,
                                size - GC_HEADER_SIZE,
                            )
                        };
                    }
                    object.reclaim_in_place();
                    reclaimed_young += 1;
                    self.state.allocated_bytes = self.state.allocated_bytes.saturating_sub(size);
                    self.state.young_allocated_bytes =
                        self.state.young_allocated_bytes.saturating_sub(size);
                    reclaimed_bytes = reclaimed_bytes.saturating_add(size);
                }
                if object.allocated() {
                    // Every young object of a source was reclaimed above;
                    // young survivors live only in skipped destinations.
                    debug_assert_eq!(object.generation(), GC_GENERATION_OLD);
                    has_allocated = true;
                    live_bytes = live_bytes.saturating_add(object.size());
                    self.state.tlab_chunks[chunk_index]
                        .mark_bitmap
                        .mark_stopped(offset);
                }
            }
            self.state.tlab_chunks[chunk_index].header_offsets = offsets;
            if !has_allocated {
                self.release_chunk(chunk_index, &mut chunk_identities);
            } else {
                self.state.tlab_chunks[chunk_index].kind = RegionKind::Pinned;
                self.state.tlab_chunks[chunk_index].live_bytes = live_bytes;
                chunk_index += 1;
            }
        }
        // Every young published object (published since the previous minor
        // or still young after it) either survived above or died young
        // (`gc::publish`). Young survivors stay counted for the next minor.
        let published = std::mem::replace(
            &mut self.state.published_young_bytes,
            self.young_shared_bytes,
        );
        let died = published.saturating_sub(self.survived_shared_bytes);
        if died != 0 {
            self.owner
                .gc
                .publication
                .note_promoted_died(usize::try_from(died).unwrap_or(usize::MAX));
        }
        // Every forwarded source is a distinct reclaimed young object; the
        // rest were unreachable and count as frees.
        self.state.total_frees = self
            .state
            .total_frees
            .saturating_add(reclaimed_young.saturating_sub(self.forwarded_objects as u64));
        for (index, &identity) in chunk_identities.iter().enumerate() {
            chunk_positions[identity] = Some(index);
        }
        self.state.tlab_addresses.remap(&chunk_positions);
        if let Some(cycle) = self.state.concurrent_cycle.clone() {
            cycle.objects.refresh_stopped(self.state);
            // Publication must scan promoted black objects too; enqueue() would
            // suppress already-black destinations allocated in existing old regions.
            let mut pending = Vec::with_capacity(PUBLICATION_BATCH_SIZE);
            let mut scanned_work = crate::gc_telemetry::MarkWork::default();
            let publication_cpu_start = crate::gc_telemetry::workers::thread_cpu_ns();
            for address in self.published.drain(..) {
                cycle.objects.claim(address);
                if self.already_queued.contains(&address) {
                    continue;
                }
                let object = HeapObject::from_payload(
                    GcPayload::from_raw(address as *mut u8)
                        .expect("published cycle address identifies a non-null managed payload"),
                );
                let metadata = object.trace_metadata();
                if !self.registry.trace.contains_key(&metadata.type_id)
                    && cycle.account_scanned_inline(metadata, &mut scanned_work)
                {
                    continue;
                }
                pending.push(
                    crate::gc_mark_queue::ObjectRef::from_addr(address)
                        .expect("published cycle address identifies a non-null managed payload"),
                );
                if pending.len() == PUBLICATION_BATCH_SIZE {
                    cycle
                        .queue
                        .inject(crate::gc_mark_queue::MarkWork::new(
                            cycle.mark_epoch,
                            crate::gc_mark_queue::MarkWorkItem::ObjectBatch(
                                std::mem::take(&mut pending).into_boxed_slice(),
                            ),
                        ))
                        .expect("minor publications retain the old epoch");
                }
            }
            if !pending.is_empty() {
                cycle
                    .queue
                    .inject(crate::gc_mark_queue::MarkWork::new(
                        cycle.mark_epoch,
                        crate::gc_mark_queue::MarkWorkItem::ObjectBatch(pending.into_boxed_slice()),
                    ))
                    .expect("minor publications retain the old epoch");
            }
            for child in self.major_old_edges.drain() {
                cycle.enqueue(child as *mut u8);
            }
            // The collector already owns the epoch under STW. Account all
            // scanned publications once; no marker can race this minor phase.
            {
                let cpu = publication_cpu_start.and_then(|start| {
                    crate::gc_telemetry::workers::thread_cpu_ns()?.checked_sub(start)
                });
                let mut total = willow_abi::sync::recover_lock(cycle.work.lock());
                total.collector_mark_cpu_ns =
                    total.collector_mark_cpu_ns.saturating_add(cpu.unwrap_or(0));
                if let Some(cpu) = cpu.and_then(|cpu| total.cpu_ns.checked_add(cpu)) {
                    total.cpu_ns = cpu;
                } else {
                    total.cpu_incomplete = true;
                }
                total.frame_scans = total.frame_scans.saturating_add(scanned_work.frame_scans);
                total.objects = total.objects.saturating_add(scanned_work.objects);
                total.marked_bytes = total.marked_bytes.saturating_add(scanned_work.marked_bytes);
                total.scanned_bytes = total
                    .scanned_bytes
                    .saturating_add(scanned_work.scanned_bytes);
                total.descriptor_bytes = total
                    .descriptor_bytes
                    .saturating_add(scanned_work.descriptor_bytes);
                cycle.publish_completed_work(&total);
            }
            cycle.termination.restart();
        }
        crate::gc_telemetry::milestones::reached(crate::gc_telemetry::GcStage::SweepComplete);
        crate::gc_telemetry::observations::graph_work_in(self.owner, self.work);
        (reclaimed_bytes, std::mem::take(&mut self.work))
    }

    /// An indexed source chunk with survivors that holds only young
    /// objects, all allocated, none needing a drop hook: after evacuation
    /// nothing in it is live or owns a resource, so the whole chunk can be
    /// released without the per-object walk. A major sweep that reclaimed
    /// holes rebuilt the start bits from live objects only, so equal counts
    /// mean no reclaimed header remains; old objects exist only in pinned
    /// chunks or in sources promoted in place this cycle. O(chunk words).
    /// Only used when moved sources are not poisoned (release builds
    /// without relocation stress), like the all-forwarded shortcut.
    /// Restricted to nursery chunks: `may_drop` inspects only offset 0,
    /// which is sound only where generated fast-path allocation filled the
    /// rest; survivor chunks receive droppable copies at any offset.
    fn sparse_survivor_chunk_is_dead(&self, chunk_index: usize, identity: usize) -> bool {
        let chunk = &self.state.tlab_chunks[chunk_index];
        chunk.kind == RegionKind::Nursery
            && !self.pinned_per_chunk[identity]
            && (chunk.needs_index() || chunk.header_offsets.len() == chunk.mark_bitmap.bits.count())
            && !self.may_drop(chunk_index)
    }

    /// Whether an unindexed source chunk may hold an object with a drop hook.
    /// O(1): only its slow-path first object at offset 0 can, unless
    /// `generated_drop`.
    fn may_drop(&self, chunk_index: usize) -> bool {
        if self.registry.generated_drop {
            return true;
        }
        let chunk = &self.state.tlab_chunks[chunk_index];
        // SAFETY: the runtime slow path initialized the header at offset 0 of
        // this nonempty chunk before publishing it to generated code.
        let first = HeapObject::from_raw(chunk.base.cast()).expect("chunk base is non-null");
        self.registry.drops.contains_key(&first.type_id())
    }

    /// Debug-only check of the unwalked dead-chunk shortcut: its start bits
    /// tile the bump prefix with allocated young objects without drop hooks.
    #[cfg(debug_assertions)]
    fn verify_dead_chunk(&self, chunk_index: usize) {
        let chunk = &self.state.tlab_chunks[chunk_index];
        let mut expected = 0;
        chunk.mark_bitmap.bits.for_each_set(|index| {
            let offset = index * GC_REGION_MARK_GRANULE;
            assert_eq!(offset, expected, "generated TLAB header was not published");
            // SAFETY: `offset` ends the previous object inside the prefix.
            let object = HeapObject::from_raw(unsafe { chunk.base.add(offset) }.cast())
                .expect("published TLAB start bit names a non-null header");
            assert!(
                object.allocated()
                    && object.generation() == GC_GENERATION_YOUNG
                    && !self.registry.drops.contains_key(&object.type_id())
                    && object.forwarded_to().is_none(),
                "unwalked dead chunk holds a live, old or droppable object"
            );
            expected = offset + object.size();
        });
        assert_eq!(
            expected, chunk.used,
            "generated TLAB header was not published"
        );
    }

    /// Free a source chunk none of whose objects remain allocated.
    fn release_chunk(&mut self, chunk_index: usize, chunk_identities: &mut Vec<usize>) {
        let chunk = self.state.tlab_chunks.swap_remove(chunk_index);
        self.owner.gc.root_tlabs.remove(chunk.base as usize);
        if !self.state.chunk_owners.is_empty() {
            self.state.chunk_owners.remove(&(chunk.base as usize));
        }
        chunk_identities.swap_remove(chunk_index);
        self.state.released_bytes = self
            .state
            .released_bytes
            .saturating_add(chunk.capacity as u64);
        self.state.tlab_reserved_bytes -= chunk.capacity;
        let budget = super::region_cache_budget(self.state);
        // SAFETY: all source objects are dead or moved, and its extent was removed above.
        if let Some(chunk) = unsafe { self.state.region_cache.retain_survivor(chunk, budget) } {
            let layout = Layout::from_size_align(chunk.capacity, std::mem::align_of::<GcHeader>())
                .expect("released survivor capacity reconstructs its original allocation layout");
            // SAFETY: The owner releases this block once with the same base and Layout used to
            // allocate it.
            unsafe { dealloc(chunk.base, layout) };
        }
    }
}

/// Fill for the payload a minor collection moved away from, written by debug
/// runtimes and under `WILLOW_GC_STRESS=relocate`.
/// Pointer words become non-canonical addresses on every 64-bit target.
pub(super) const MOVED_PAYLOAD_POISON: u8 = 0xA5;

/// Roots of one minor collection. Slots are rewritten when their referent
/// moves; values come from owners parked inside runtime code, which cannot
/// observe a move. A young value defers the collection unless a hard memory
/// budget forces in-place retention.
#[derive(Default)]
pub(super) struct MinorRoots {
    pub(super) slots: Vec<*mut *mut u8>,
    pub(super) values: Vec<(*mut u8, PinSource)>,
}

/// Why a minor collection retained a young object in place. Reported by
/// `WILLOW_GC_VERIFY_NO_PIN`, which turns any young pin into a fatal error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PinSource {
    /// A root slot published outside a relocation-safe scope, where runtime
    /// Rust frames may hold raw copies of the referent. Reaches `pin_root`
    /// only under a hard memory budget or after the bounded deferral
    /// (`should_defer_minor`) runs out.
    RuntimeCodeStack,
    /// A remembered-set owner (always old in a consistent heap).
    RememberedOwner,
    /// A root slot naming an object that is neither a live young source nor a
    /// destination of this cycle.
    OldOrForeign,
    /// A hard memory budget left no evacuation space.
    MemoryBudget,
    /// An explicitly scoped interior/foreign address loan.
    ScopedLoan,
}

impl PinSource {
    fn describe(self) -> &'static str {
        match self {
            Self::RuntimeCodeStack => "root slot published from runtime code",
            Self::RememberedOwner => "remembered-set owner",
            Self::OldOrForeign => "root slot outside the young source chunks",
            Self::MemoryBudget => "memory budget or admitted reserve left no evacuation space",
            Self::ScopedLoan => "scoped fixed-address loan",
        }
    }
}

#[cfg(test)]
use crate::diagnostic_settings::verify_no_pin_enabled;

/// Run one minor collection over `roots`, or return `None` to defer it.
///
/// Value roots come from threads parked inside runtime code, whose Rust frames
/// may keep raw copies of a young referent. Such a park is
/// normally transient: the frame resumes after this stop and a later
/// allocation slow path retries, one TLAB chunk later (`minor_retry_bytes`).
/// Deferring instead of pinning keeps every nursery object movable. The
/// deferral is bounded: once young mutator allocation reaches the captured nursery
/// byte budget since the first pending request or root deferral, or under a hard memory
/// budget that cannot grow the nursery, the collection runs and promotes only
/// those runtime-held referents in place.
fn minor_collect_with_roots(
    owner: &crate::runtime::Runtime,
    mut roots: MinorRoots,
    force_pin: bool,
    stop_work: &mut crate::gc_telemetry::stops::StopWorkV2,
) -> Option<(u64, u64, crate::gc_telemetry::MarkWork)> {
    let root_scan = crate::gc_telemetry::measurement::Span::for_runtime(
        owner,
        crate::gc_telemetry::measurement::Phase::Roots,
    );
    append_parked_roots(&owner.gc, &mut roots);
    roots.slots.extend(runtime_root_slots(&owner.gc));
    roots.values.extend(
        owner
            .gc
            .pin_lease_slots
            .snapshot()
            .into_iter()
            .filter_map(|slot| {
                RootSlot::from_raw(slot.cast())
                    .and_then(RootSlot::load)
                    .map(|value| (value.as_ptr(), PinSource::ScopedLoan))
            }),
    );
    // Address runtime roots are old. Newly registered owners are remembered
    // below and subsequent stores use the old-to-young barrier. Scanning
    // the complete registry here would revisit every suspended task each minor.
    drop(root_scan);
    let registry = super::registry::minor_registry_snapshot_in(&owner.gc);
    let mut state = willow_abi::sync::recover_lock(owner.gc.heap.lock());
    owner.gc.runtime_roots.drain_pending(|address| {
        // A root may have been removed after transferring the owner elsewhere.
        // Pending addresses are obligations, not retention: under the heap lock
        // validate managed old storage before touching any header. Major sweep
        // removes reclaimed owners before their addresses become reusable.
        if super::barrier::payload_generation(&state, address as *mut u8)
            == Some(super::GC_GENERATION_OLD)
        {
            super::barrier::remember_owner(&mut state, address);
        }
    });
    // Promotion raises `occupied` per object; drop the lock-free headrooms
    // once instead of charging each copy.
    owner.gc.headroom.invalidate();
    if should_defer_minor(&mut state, &roots, force_pin) {
        state.survivor_stats.deferred_minor_collections += 1;
        let end = state
            .minor_deferral_start_bytes
            .expect("minor deferral initializes the allocation-clock start")
            .saturating_add(state.minor_deferral_budget_bytes);
        state.minor_retry_bytes = state
            .young_allocation_clock
            .saturating_add(super::GC_TLAB_CHUNK_SIZE as u64)
            .min(end);
        return None;
    }
    state.minor_deferral_start_bytes = None;
    state.minor_deferral_budget_bytes = 0;
    state.survivor_stats.minor_blockers = 0;
    state.minor_retry_bytes = 0;
    if owner.diagnostics.verify_barrier.unicode
        && let Err(message) = verify_remembered_set(&state, &registry.trace)
    {
        crate::gc_telemetry::failure_record::emit_in(owner, "invariant", &message);
        panic!("willow gc: write barrier verification failed: {message}");
    }
    if owner.diagnostics.publication_verifier_enabled()
        && let Err(message) = {
            let owners =
                willow_abi::sync::recover_lock(owner.gc.publication.handed_over_owners.lock());
            super::validation::verify_publication(
                &state,
                &registry.trace,
                |address| owner.gc.publication.parked_contains(address),
                &owners,
            )
        }
    {
        crate::gc_telemetry::failure_record::emit_in(owner, "invariant", &message);
        panic!("willow gc: publication verification failed: {message}");
    }
    let remembered_reset = crate::gc_telemetry::pause::Span::new(
        &owner.telemetry.pause,
        crate::gc_telemetry::pause::Component::Remembered,
    );
    let remembered = state.remembered_set.take();
    state.dirty_cards.clear();
    drop(remembered_reset);
    state.minor_collections = state.minor_collections.saturating_add(1);
    let before = state.allocated_bytes as u64;
    let young_before = state.young_allocated_bytes;
    let promoted_before = state.promoted_bytes;
    let copied_before = state.survivor_stats.survivor_bytes;
    let pinned_before = state.survivor_stats.pinned_promotions;
    let marking = state.concurrent_cycle.is_some();
    let collector = MinorCollector::new(owner, &mut state, registry, stop_work);
    let root_enumeration = crate::gc_telemetry::pause::Span::new(
        &owner.telemetry.pause,
        crate::gc_telemetry::pause::Component::Roots,
    );
    let mut mark_roots = collector.snapshot_roots();
    roots
        .slots
        .extend(mark_roots.iter_mut().map(|p| p as *mut *mut u8));
    drop(root_enumeration);
    let (_, work) = collector.run(roots, remembered);
    if state.survivor_stats.pinned_promotions != pinned_before {
        state.survivor_stats.pin_fallback_count += 1;
    }
    let survived = state.promoted_bytes.saturating_sub(promoted_before)
        + state
            .survivor_stats
            .survivor_bytes
            .saturating_sub(copied_before);
    // During a concurrent mark the major's snapshot (queued, deferred and
    // barrier-logged referents) roots young objects that died after the mark
    // began. Their copies are floating garbage, not nursery survival, so
    // they neither grow the nursery nor tenure directly; allocator evidence
    // waits for the next minor outside the mark.
    if !marking {
        state.tenuring.complete(young_before, survived);
        let allocators = std::mem::take(&mut state.young_allocators);
        state.nursery_threshold_bytes = state.nursery_policy.next(
            state.nursery_threshold_bytes,
            young_before,
            survived,
            allocators,
            state.memory_limit_bytes,
        );
    }
    if *owner.diagnostics.verify_regions
        && let Err(message) = verify_old_region_metadata(&state)
    {
        panic!("willow gc: region verification failed after minor collection: {message}");
    }
    let allocated_total = super::policy_allocated_total(&state);
    state
        .pacer
        .resume_allocation(crate::gc_telemetry::timestamp_ns(), allocated_total);
    super::progress::record_success(&owner.gc, state.total_allocated_bytes);
    Some((before, state.allocated_bytes as u64, work))
}

/// Whether a runtime frame parked outside a relocation-safe scope holds a
/// young value root and the collection may still wait for it to resume. The
/// wait is bounded by one captured nursery threshold of young allocation,
/// measured from the first pending request or consecutive root deferral.
/// A pending request's captured budget is never restarted by the root scan.
/// Collection is requested at a refill boundary; concurrent active TLABs can
/// overshoot by their bump runway.
/// Reservation caps remain independently enforced by the allocation paths.
fn should_defer_minor(state: &mut super::GcState, roots: &MinorRoots, force_pin: bool) -> bool {
    state.minor_observation.reset_policy_visits();
    // A scoped loan already requires in-place promotion. Its unsafe-stack
    // aliases cannot become movable by waiting, so do not accrue deferral debt
    // for them. Build the membership index once, rather than scanning leases
    // for every stack root (O(roots + loans), expected).
    let leased: AddressSet = roots
        .values
        .iter()
        .filter_map(|&(value, source)| {
            state.minor_observation.policy_visit();
            (source == PinSource::ScopedLoan).then_some(value as usize)
        })
        .collect();
    let blockers = roots
        .values
        .iter()
        .filter(|&&(value, source)| {
            state.minor_observation.policy_visit();
            source == PinSource::RuntimeCodeStack
                && !leased.contains(&(value as usize))
                && tlab_payload_generation(state, value as usize) == Some(GC_GENERATION_YOUNG)
        })
        .count();
    state.survivor_stats.minor_blockers = blockers as u64;
    if state.memory_limit_bytes.is_some() || force_pin || blockers == 0 {
        return false;
    }
    if state.minor_deferral_start_bytes.is_none() {
        state.minor_deferral_start_bytes = Some(state.young_allocation_clock);
        state.minor_deferral_budget_bytes = state.nursery_threshold_bytes as u64;
    }
    let age = super::minor_deferral_age(state);
    state.young_allocation_clock != u64::MAX && age < state.minor_deferral_budget_bytes
}

#[cfg(test)]
pub(crate) fn deferred_minor_collections_for_test() -> u64 {
    runtime()
        .heap
        .lock()
        .unwrap()
        .survivor_stats
        .deferred_minor_collections
}

/// Run a minor collection that promotes young referents of runtime-held value
/// roots in place, as under a hard memory budget, instead of deferring. Unit
/// fixtures use it to drive the remaining pinned-region paths without a
/// budget. The policy is passed through this call only; no override survives
/// return, deferral to another collector, or unwinding.
#[cfg(test)]
pub(crate) fn minor_collect_pinning_for_test() {
    minor_collect_with_policy(true);
}

// Only the major owner may relocate while its epoch exists. Requests coalesce;
// initial/remark/sweep requests are serviced at a safe owner boundary.

pub(super) fn requested(owner: &GcRuntime) -> bool {
    owner
        .minor_pending
        .load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
pub(super) fn service_pending() {
    service_pending_in(crate::runtime::current());
}

pub(super) fn service_pending_in(owner: &crate::runtime::Runtime) {
    if owner
        .gc
        .minor_pending
        .swap(false, std::sync::atomic::Ordering::AcqRel)
    {
        collect_owned_in(owner);
    }
}

fn collect_stopped(
    owner: &crate::runtime::Runtime,
    coord: &super::GcCoord,
    force_pin: bool,
    stop_work: &mut crate::gc_telemetry::stops::StopWorkV2,
) -> Option<(u64, u64, crate::gc_telemetry::MarkWork)> {
    {
        let mut state = willow_abi::sync::recover_lock(owner.gc.heap.lock());
        assert!(
            state.sweeping.is_none(),
            "minor relocation must wait for old sweep finalization"
        );
        if let Some(cycle) = &state.concurrent_cycle {
            assert_eq!(cycle.collector, std::thread::current().id());
        }
        super::flush_satb_all_locked(coord, &mut state);
        super::tlab::retire_all_tlabs_unindexed_in(owner, &mut state);
    }
    let root_scan = crate::gc_telemetry::measurement::Span::for_runtime(
        owner,
        crate::gc_telemetry::measurement::Phase::Roots,
    );
    let roots = minor_stack_roots(coord);
    drop(root_scan);
    let result = minor_collect_with_roots(owner, roots, force_pin, stop_work);
    if let Some(cycle) = willow_abi::sync::recover_lock(owner.gc.heap.lock())
        .concurrent_cycle
        .as_ref()
        && !cycle
            .buffers_revoked
            .load(std::sync::atomic::Ordering::Acquire)
    {
        // Concurrent marking and a closure reopened by its first seal resume
        // private publication; revoked closure keeps the authoritative seal.
        cycle.satb_shards.reopen_stopped(coord);
    }
    result
}

#[cfg(test)]
pub(super) fn collect_owned() {
    collect_owned_in(crate::runtime::current());
}

fn collect_owned_in(owner: &crate::runtime::Runtime) {
    let cycle = crate::gc_telemetry::Cycle::begin_in(
        &owner.telemetry,
        crate::gc_telemetry::CycleKind::Minor,
    );
    let _reserve = SurvivorAdmission::new(owner);
    let collected = super::safepoint::with_stw_in(
        owner,
        crate::gc_telemetry::stops::StopReason::Minor,
        |coord, stop_work| {
            if super::root::foreign_root_stack_owner_active_locked_in(&owner.gc, coord) {
                super::progress::record_skip(
                    &owner.gc,
                    super::GcSkipReason::ForeignOwnerAtHandshake,
                );
                return None;
            }
            collect_stopped(owner, coord, false, stop_work)
        },
    );
    drop(_reserve);
    if let Some((before, after, work)) = collected {
        crate::gc_telemetry::emit_cycle_in(owner, cycle.finish(before, after, work));
    }
}

pub(crate) fn minor_collect_internal() {
    minor_collect_with_policy(false);
}

pub(super) fn minor_collect_in(owner: &crate::runtime::Runtime) {
    minor_collect_with_policy_in(owner, false);
}

fn minor_collect_with_policy(force_pin: bool) {
    minor_collect_with_policy_in(crate::runtime::current(), force_pin);
}

fn minor_collect_with_policy_in(owner: &crate::runtime::Runtime, force_pin: bool) {
    if owner
        .gc
        .stop_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        owner
            .gc
            .minor_pending
            .store(true, std::sync::atomic::Ordering::Release);
        super::safepoint::safepoint_in(owner);
        return;
    }
    let Some(_serialize) = super::cycle_wait::CollectorGuard::try_acquire_in(owner) else {
        owner
            .gc
            .minor_pending
            .store(true, std::sync::atomic::Ordering::Release);
        super::safepoint::safepoint_in(owner);
        return;
    };
    if super::root::foreign_root_stack_owner_active_in(&owner.gc) {
        super::progress::record_skip(&owner.gc, super::GcSkipReason::ForeignOwner);
        return;
    }

    // This elected minor satisfies any request left at a previous owner boundary.
    owner
        .gc
        .minor_pending
        .swap(false, std::sync::atomic::Ordering::AcqRel);
    let cycle = crate::gc_telemetry::Cycle::begin_in(
        &owner.telemetry,
        crate::gc_telemetry::CycleKind::Minor,
    );
    let _reserve = SurvivorAdmission::new(owner);
    // Stop the world and scan every registered mutator, for the reason spelled
    // out over the major cycle's mark phase: a registration that races a
    // single-mutator scan leaves the newcomer's objects unmarked.
    let collected = super::safepoint::with_stw_in(
        owner,
        crate::gc_telemetry::stops::StopReason::Minor,
        |coord, stop_work| {
            // Recheck under the stop's coord hold: an owner may have left the
            // registry, stack still nonempty, after the unlocked check above.
            if super::root::foreign_root_stack_owner_active_locked_in(&owner.gc, coord) {
                return None;
            }
            Some(collect_stopped(owner, coord, force_pin, stop_work))
        },
    );
    let Some(collected) = collected else {
        super::progress::record_skip(&owner.gc, super::GcSkipReason::ForeignOwnerAtHandshake);
        return;
    };
    let Some((before, after, work)) = collected else {
        return;
    };
    drop(_reserve);
    let event = cycle.finish(before, after, work);
    drop(_serialize);
    crate::gc_telemetry::emit_cycle_in(owner, event);
}

/// Reserve one destination chunk per source chunk before the stop. Packing
/// and a hard cap can exhaust this finite reserve; that case uses the
/// existing traced in-place promotion fallback, never a stopped survivor
/// allocation. Refills before the stop admit their own destination
/// (`admit_refill_survivor`). Empty reserve chunks are not addressable heap
/// objects.
#[cfg(test)]
fn prepare_survivor_reserve(state: &mut GcState) {
    prepare_survivor_reserve_in(crate::runtime::current(), state);
}

fn prepare_survivor_reserve_in(owner: &crate::runtime::Runtime, state: &mut GcState) {
    assert!(!state.survivor_reserve_active);
    state.survivor_reserve_active = true;
    let count = state
        .tlab_chunks
        .iter()
        .filter(|c| c.kind != RegionKind::Pinned)
        .count();
    state.survivor_reserve_stats = crate::gc_telemetry::SurvivorReserveStats::default();
    state.survivor_reserve.reserve(count);
    state.tlab_chunks.reserve(count);
    for _ in 0..count {
        if !admit_survivor_chunk_in(owner, state) {
            break;
        }
    }
    state.survivor_reserve_stats.requested_bytes =
        (count as u64).saturating_mul(super::GC_TLAB_CHUNK_SIZE as u64);
}

/// A TLAB installed between admission and the stop is one more evacuation
/// source; admit its destination now so concurrent refills cannot exhaust
/// the reserve. O(1) under the heap lock the refill already holds.
pub(super) fn admit_refill_survivor(owner: &crate::runtime::Runtime, state: &mut GcState) {
    if state.survivor_reserve_active {
        state.survivor_reserve_stats.requested_bytes = state
            .survivor_reserve_stats
            .requested_bytes
            .saturating_add(super::GC_TLAB_CHUNK_SIZE as u64);
        admit_survivor_chunk_in(owner, state);
    }
}

#[cfg(test)]
fn admit_survivor_chunk(state: &mut GcState) -> bool {
    admit_survivor_chunk_in(crate::runtime::current(), state)
}

fn admit_survivor_chunk_in(owner: &crate::runtime::Runtime, state: &mut GcState) -> bool {
    use super::{BumpChunk, GC_TLAB_CHUNK_SIZE, RegionMarkBitmap};
    if !super::can_reserve_in(&owner.gc, state, GC_TLAB_CHUNK_SIZE) {
        return false;
    }
    if let Some(mut chunk) = state.region_cache.take_survivor() {
        chunk
            .header_offsets
            .reserve(GC_TLAB_CHUNK_SIZE / GC_HEADER_SIZE);
        state.survivor_reserve.push(chunk);
        state.tlab_reserved_bytes += GC_TLAB_CHUNK_SIZE;
        state.survivor_reserve_stats.admitted_bytes += GC_TLAB_CHUNK_SIZE as u64;
        state.survivor_reserve_stats.available_bytes += GC_TLAB_CHUNK_SIZE as u64;
        super::note_reservation_growth_in(owner, state);
        return true;
    }
    let layout = Layout::from_size_align(GC_TLAB_CHUNK_SIZE, std::mem::align_of::<GcHeader>())
        .expect("fixed TLAB chunk size and header alignment form a valid layout");
    // SAFETY: valid aligned region; release_survivor_reserve or the normal
    // chunk sweep owns it. Only initialized object starts below `used` are
    // readable: evacuation writes the full header and copies the full payload
    // before publishing the object. Empty reserve and unused tails stay opaque.
    let base =
        unsafe { super::allocate_uninitialized_region_storage(&state.storage_allocator, layout) };
    if base.is_null() {
        return false;
    }
    state.survivor_reserve.push(BumpChunk {
        starts: std::sync::Arc::new(super::tlab_starts::TlabStarts::default()),
        lookup_comparisons: crate::observation::Value::default(),
        base,
        capacity: GC_TLAB_CHUNK_SIZE,
        used: 0,
        owner_state: None,
        kind: RegionKind::Survivor,
        live_bytes: 0,
        mark_bitmap: RegionMarkBitmap::new(GC_TLAB_CHUNK_SIZE),
        concurrent_marks: std::sync::Arc::new(super::concurrent_bitmap::ConcurrentMarkBits::new(
            GC_TLAB_CHUNK_SIZE / GC_REGION_MARK_GRANULE,
        )),
        header_offsets: Vec::with_capacity(GC_TLAB_CHUNK_SIZE / GC_HEADER_SIZE),
    });
    state.tlab_reserved_bytes += GC_TLAB_CHUNK_SIZE;
    state.survivor_reserve_stats.admitted_bytes += GC_TLAB_CHUNK_SIZE as u64;
    state.survivor_reserve_stats.available_bytes += GC_TLAB_CHUNK_SIZE as u64;
    super::note_reservation_growth_in(owner, state);
    true
}

pub(super) fn release_survivor_reserve(state: &mut GcState) {
    while let Some(chunk) = state.survivor_reserve.pop() {
        state.tlab_reserved_bytes -= chunk.capacity;
        state.released_bytes = state.released_bytes.saturating_add(chunk.capacity as u64);
        let budget = super::region_cache_budget(state);
        // SAFETY: unused reserve chunks never contained published objects.
        if let Some(chunk) = unsafe { state.region_cache.retain_survivor(chunk, budget) } {
            let layout = Layout::from_size_align(chunk.capacity, std::mem::align_of::<GcHeader>())
                .expect("survivor reserve capacity reconstructs its original allocation layout");
            // SAFETY: The owner releases this block once with the same base and Layout used to
            // allocate it.
            unsafe { dealloc(chunk.base, layout) };
        }
    }
    state.survivor_reserve_active = false;
    state.survivor_reserve_stats.available_bytes = 0;
}

struct SurvivorAdmission<'a> {
    owner: &'a GcRuntime,
}
impl<'a> SurvivorAdmission<'a> {
    fn new(owner: &'a crate::runtime::Runtime) -> Self {
        {
            let mut heap = willow_abi::sync::recover_lock(owner.gc.heap.lock());
            prepare_survivor_reserve_in(owner, &mut heap);
        }
        Self { owner: &owner.gc }
    }
}
impl Drop for SurvivorAdmission<'_> {
    fn drop(&mut self) {
        let mut heap = willow_abi::sync::recover_lock(self.owner.heap.lock());
        release_survivor_reserve(&mut heap);
    }
}

/// Debug builds and relocation stress poison every moved source payload,
/// which needs the per-object sweep walk of each source chunk.
fn moved_sources_poisoned(diagnostics: &crate::diagnostic_settings::RuntimeDiagnostics) -> bool {
    cfg!(debug_assertions) || diagnostics.stress_enabled(StressKind::Relocate)
}

#[cfg(test)]
mod pending_owner_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn private_collectors_keep_pending_minor_requests_independent() {
        let first = GcRuntime::default();
        let second = GcRuntime::default();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for owner in [&first, &second] {
                let barrier = &barrier;
                scope.spawn(crate::runtime::serving(move || {
                    for _ in 0..64 {
                        assert!(!requested(owner));
                        owner.minor_pending.store(true, Ordering::Release);
                        owner.minor_pending.store(true, Ordering::Release);
                        barrier.wait();
                        assert!(requested(owner));
                        assert!(owner.minor_pending.swap(false, Ordering::AcqRel));
                        assert!(!owner.minor_pending.swap(false, Ordering::AcqRel));
                        barrier.wait();
                    }
                }));
            }
        });
        first.minor_pending.store(true, Ordering::Release);
        assert!(!requested(&second));
        drop(first);
        assert!(!requested(&second));
    }
}
