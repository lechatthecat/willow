use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RegionKind {
    Nursery,
    Survivor,
    Old,
    LargeObject,
    Pinned,
}

pub(super) struct RegionMarkBitmap {
    pub(super) bits: Arc<concurrent_bitmap::ConcurrentMarkBits>,
}

impl RegionMarkBitmap {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            bits: Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                capacity.div_ceil(GC_REGION_MARK_GRANULE),
            )),
        }
    }
    pub(super) fn clear(&self) {
        self.bits.clear();
    }
    pub(super) fn mark(&self, offset: usize) {
        self.bits.set(offset / GC_REGION_MARK_GRANULE);
    }
    pub(super) fn mark_stopped(&self, offset: usize) {
        self.bits.set_stopped(offset / GC_REGION_MARK_GRANULE);
    }
    pub(super) fn is_marked(&self, offset: usize) -> bool {
        self.bits.contains(offset / GC_REGION_MARK_GRANULE)
    }
    /// Highest object start in `[floor, offset]`, if any.
    pub(super) fn last_start_in(&self, floor: usize, offset: usize) -> Option<usize> {
        if floor > offset {
            return None;
        }
        self.bits
            .last_set_in(
                floor.div_ceil(GC_REGION_MARK_GRANULE),
                offset / GC_REGION_MARK_GRANULE,
            )
            .map(|index| index * GC_REGION_MARK_GRANULE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RegionFreeSpan {
    pub(super) offset: usize,
    pub(super) size: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SweepPhase {
    Unswept,
    Sweeping,
    #[default]
    Swept,
    Released,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SweepState {
    pub(super) epoch: u64,
    pub(super) phase: SweepPhase,
}

trait AllocationObservation {
    fn attempt(&mut self) {}
    fn cleared(&mut self, _bytes: usize) {}
}
#[cfg(not(test))]
#[derive(Default)]
pub(super) struct NoAllocationObservation {
    _private: (),
}
#[cfg(not(test))]
impl AllocationObservation for NoAllocationObservation {}
#[cfg(not(test))]
type RegionAllocationObservation = NoAllocationObservation;
#[cfg(test)]
type RegionAllocationObservation = zero_initialization_tests::AllocationCounts;

/// Metadata for one regular or large-object old-generation region.
///
/// Invariants:
/// - `[base, base + capacity)` is one allocator-owned, header-aligned block.
/// - `used <= capacity`; the unallocated bump tail is `[used, capacity)`.
/// - `allocations` maps object-header offsets to aligned physical spans.
/// - free spans are disjoint holes below `used` and never overlap allocations.
/// - `live_bytes` is the sum of logical header+payload sizes for allocations.
/// - mark bits identify object starts retained by the latest major mark/sweep.
pub(super) struct OldRegion {
    pub(super) base: *mut u8,
    pub(super) capacity: usize,
    pub(super) used: usize,
    /// Only fresh dedicated zeroed backing may skip its first object clear.
    /// Carving, promotion and every allocation consume this state; reuse never restores it.
    pristine: bool,
    pub(super) kind: RegionKind,
    pub(super) live_bytes: usize,
    pub(super) allocations: BTreeMap<usize, usize>,
    pub(super) free_spans: FreeSpans,
    pub(super) largest_free_span: usize,
    pub(super) sweep_pending: bool,
    pub(super) sweep_state: SweepState,
    pub(super) reusable_after_epoch: u64,
    pub(super) sweep_quarantined: bool,
    /// Active per-thread old allocation buffers carved from this region.
    pub(super) active_labs: usize,
    pub(super) observation: RegionAllocationObservation,
    pub(super) mark_bitmap: RegionMarkBitmap,
    pub(super) concurrent_marks: Arc<concurrent_bitmap::ConcurrentMarkBits>,
}

/// Shared indexed storage for mutator TLABs and collector-only survivor chunks.
/// Survivor chunks never have an owner_state and are never refilled by mutators.
pub(super) struct BumpChunk {
    pub(super) starts: Arc<tlab_starts::TlabStarts>,
    pub(super) lookup_comparisons: crate::observation::Value<std::sync::atomic::AtomicUsize>,
    pub(super) base: *mut u8,
    pub(super) capacity: usize,
    /// Allocated prefix in bytes. For an active chunk this is refreshed from
    /// its owner's atomic cursor when the TLAB is retired.
    pub(super) used: usize,
    pub(super) owner_state: Option<usize>,
    pub(super) kind: RegionKind,
    pub(super) live_bytes: usize,
    pub(super) mark_bitmap: RegionMarkBitmap,
    pub(super) concurrent_marks: Arc<concurrent_bitmap::ConcurrentMarkBits>,
    /// All physical headers in a retired chunk, sorted by offset. Reclaimed
    /// headers remain valid until chunk release; lookups check allocated().
    /// Built lazily by `index_retired_chunk`: a retired chunk without it was
    /// never swept or promoted from, so its start bits name exactly its
    /// published headers, all allocated and young.
    pub(super) header_offsets: Vec<u32>,
}

/// Task ownership of a TLAB chunk's allocated prefix: `(start offset, owner)`
/// sorted by offset. Owner is a task id plus one; zero names no task. Each
/// entry owns bytes up to the next entry's offset. Only the publication
/// verifier reads it, so it lives beside the chunk table, keyed by chunk base
/// (`GcState::chunk_owners`), and the hot `BumpChunk` carries nothing for it.
/// See `gc::publish`.
#[derive(Debug, Default)]
pub(super) struct OwnerSegments(pub(super) Vec<(u32, u64)>);

impl OwnerSegments {
    /// Task owner of the object starting at `offset`, or zero.
    pub(super) fn owner_at(&self, offset: usize) -> u64 {
        match self.0.as_slice() {
            [] => 0,
            [(_, owner)] => *owner,
            segments => {
                let index = segments.partition_point(|&(start, _)| start as usize <= offset);
                index.checked_sub(1).map_or(0, |index| segments[index].1)
            }
        }
    }

    /// Record that bytes from `offset` on belong to `owner`. Equal offsets
    /// overwrite (the previous owner allocated nothing); equal owners merge.
    pub(super) fn mark_owner_from(&mut self, offset: usize, capacity: usize, owner: u64) {
        if offset >= capacity {
            return;
        }
        let offset = offset as u32;
        match self.0.last_mut() {
            Some(last) if last.0 == offset => {
                last.1 = owner;
                let len = self.0.len();
                if len >= 2 && self.0[len - 2].1 == owner {
                    self.0.pop();
                }
            }
            Some(last) if last.1 == owner => {}
            Some(last) if last.0 > offset => {}
            _ => self.0.push((offset, owner)),
        }
    }
}

impl BumpChunk {
    /// A retired, nonempty chunk whose header index is not built yet.
    pub(super) fn needs_index(&self) -> bool {
        self.owner_state.is_none() && self.used != 0 && self.header_offsets.is_empty()
    }
}

pub(super) struct TlabStateRecord {
    /// Last minor epoch in which this owner installed a chunk, even if retired.
    pub(super) last_allocation_minor: Option<u64>,
    pub(super) address: usize,
    pub(super) owner: ThreadId,
    pub(super) current_chunk: Option<usize>,
    /// Cursor just past the slow-path first object of `current_chunk`; the
    /// fast-path bytes of the active chunk are `cursor - chunk_fast_start`.
    pub(super) chunk_fast_start: usize,
    /// Fast-path totals of this TLAB's already retired chunks.
    pub(super) retired_fast_allocations: u64,
    pub(super) retired_fast_bytes: u64,
    pub(super) observed_fast_allocations: u64,
    pub(super) observed_fast_allocated_bytes: u64,
    pub(super) assist_observed_fast_bytes: u64,
}

impl RegionMarkBitmap {
    pub(super) fn unmark(&self, offset: usize) {
        self.bits.unset(offset / GC_REGION_MARK_GRANULE);
    }
}

impl OldRegion {
    pub(super) fn new(
        allocator: &RuntimeStorageAllocator,
        kind: RegionKind,
        capacity: usize,
    ) -> Option<Self> {
        let layout = Layout::from_size_align(capacity, std::mem::align_of::<GcHeader>()).ok()?;
        let pristine = kind == RegionKind::LargeObject;
        let base = if pristine {
            // SAFETY: Dedicated backing has the validated layout and is owned by this region.
            unsafe { allocate_region_storage(allocator, layout) }
        } else {
            // SAFETY: Publication initializes every exposed byte of this aligned owned storage.
            unsafe { allocate_uninitialized_region_storage(allocator, layout) }
        };
        if base.is_null() {
            return None;
        }
        // SAFETY: Fresh aligned storage of `capacity` bytes; publication initializes objects.
        Some(unsafe { Self::with_storage(kind, capacity, base, pristine) })
    }

    /// Region over released storage of exactly `capacity` bytes. Its stale
    /// contents stay opaque until object publication initializes the exposed span.
    ///
    /// # Safety
    /// As for [`Self::with_storage`].
    pub(super) unsafe fn reuse(kind: RegionKind, capacity: usize, base: *mut u8) -> Self {
        // SAFETY: The caller transfers ownership of an aligned allocation with this exact
        // capacity.
        unsafe { Self::with_storage(kind, capacity, base, false) }
    }

    /// # Safety
    /// `base` came from either region-storage allocator with `capacity` bytes and
    /// is owned by no other region or cache. When `pristine`, all bytes are zeroed.
    unsafe fn with_storage(
        kind: RegionKind,
        capacity: usize,
        base: *mut u8,
        pristine: bool,
    ) -> Self {
        debug_assert!(matches!(kind, RegionKind::Old | RegionKind::LargeObject));
        let bitmap_capacity = if kind == RegionKind::LargeObject {
            GC_REGION_MARK_GRANULE
        } else {
            capacity
        };
        Self {
            base,
            capacity,
            used: 0,
            pristine,
            kind,
            live_bytes: 0,
            allocations: BTreeMap::new(),
            free_spans: FreeSpans::default(),
            largest_free_span: 0,
            sweep_pending: false,
            sweep_state: SweepState::default(),
            reusable_after_epoch: 0,
            sweep_quarantined: false,
            active_labs: 0,
            observation: RegionAllocationObservation::default(),
            mark_bitmap: RegionMarkBitmap::new(bitmap_capacity),
            concurrent_marks: Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                bitmap_capacity.div_ceil(GC_REGION_MARK_GRANULE),
            )),
        }
    }

    /// Hand an empty region's storage to the caller; dropping the region
    /// afterwards frees only its metadata.
    pub(super) fn take_storage(&mut self) -> *mut u8 {
        assert!(
            self.allocations.is_empty(),
            "released region owns no objects"
        );
        std::mem::replace(&mut self.base, std::ptr::null_mut())
    }

    pub(super) fn start(&self) -> usize {
        self.base as usize
    }

    pub(super) fn end(&self) -> usize {
        self.start().saturating_add(self.capacity)
    }

    pub(super) fn contains(&self, address: usize) -> bool {
        address >= self.start() && address < self.end()
    }

    #[cfg(test)]
    /// # Safety
    /// The type, payload extent and tracing mask must agree, including any required bitmap
    /// descriptor or native hooks. Initialize native fields before the object can be traced
    /// or finalized.
    pub(super) unsafe fn allocate_object(
        &mut self,
        type_id: u32,
        layout_id: u64,
        gc_ref_mask: u64,
        payload_size: usize,
    ) -> Option<(HeapObject, bool)> {
        // SAFETY: This fresh allocation forwards the caller’s validated type, size and mask
        // and has no evacuation source.
        unsafe {
            self.allocate_object_for_move(type_id, layout_id, gc_ref_mask, payload_size, None)
        }
    }

    #[cfg(test)]
    /// # Safety
    /// The type, payload extent and tracing mask must agree, including any required bitmap
    /// descriptor or native hooks. Initialize native fields before the object can be traced
    /// or finalized. For evacuation, the mutators must be stopped, the source must be live
    /// and match the metadata, and ownership of its descriptor must transfer exactly once.
    pub(super) unsafe fn allocate_object_for_move(
        &mut self,
        type_id: u32,
        layout_id: u64,
        gc_ref_mask: u64,
        payload_size: usize,
        source: Option<HeapObject>,
    ) -> Option<(HeapObject, bool)> {
        // SAFETY: The caller establishes the type and layout and exclusive access to any
        // evacuation source. The region owns the destination storage.
        unsafe {
            self.allocate_object_for_move_buffered(
                crate::runtime::current().mark_phase(),
                raw_heap::TraceMetadata {
                    type_id,
                    layout_id,
                    gc_ref_mask,
                    payload_size,
                },
                source,
                None,
            )
        }
    }

    /// A stopped collector may buffer entries for a newly reserved region;
    /// it must publish them before exposing the region to any heap index reader.
    /// A non-null `source` also requires all bitmap writers to be quiescent;
    /// only stopped minor evacuation supplies one.
    /// # Safety
    /// The type, payload extent and tracing mask must agree, including any required bitmap
    /// descriptor or native hooks. Initialize native fields before the object can be traced
    /// or finalized. For evacuation, the mutators must be stopped, the source must be live
    /// and match the metadata, and ownership of its descriptor must transfer exactly once.
    pub(super) unsafe fn allocate_object_for_move_buffered(
        &mut self,
        phase: &std::sync::atomic::AtomicU8,
        metadata: raw_heap::TraceMetadata,
        source: Option<HeapObject>,
        pending: Option<&mut Vec<(usize, usize)>>,
    ) -> Option<(HeapObject, bool)> {
        let raw_heap::TraceMetadata {
            type_id,
            layout_id,
            gc_ref_mask,
            payload_size,
        } = metadata;
        assert!(
            !self.sweep_quarantined,
            "reclaimed spans are not reusable before sweep completion"
        );
        self.observation.attempt();
        let total_size = GC_HEADER_SIZE.checked_add(payload_size)?;
        let span_size = total_size.checked_next_multiple_of(GC_REGION_MARK_GRANULE)?;
        // The sweep-built index preserves address-ordered first fit without
        // scanning holes or shifting the remaining spans after every reuse.
        let mut reused = false;
        let offset = if let Some(offset) = self.free_spans.take(span_size) {
            reused = true;
            offset
        } else {
            let end = self.used.checked_add(span_size)?;
            if end > self.capacity {
                return None;
            }
            let offset = self.used;
            self.used = end;
            offset
        };

        self.largest_free_span = self.free_spans.largest();

        // SAFETY: the chosen span is exclusively owned by this allocation.
        let raw = unsafe { self.base.add(offset) };
        // Evacuation initializes the header and copies every payload byte
        // before the stopped collector publishes the destination. Zeroing the
        // same bytes first is redundant. Only fresh dedicated zeroed backing
        // may skip clearing; regular and reused regions initialize every span.
        if source.is_none() && !self.pristine {
            // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
            // bounded by its allocation.
            unsafe { std::ptr::write_bytes(raw, 0, span_size) };
            self.observation.cleared(span_size);
        }
        self.pristine = false;
        let object = if let Some(source) = source {
            debug_assert_eq!(source.size(), total_size);
            // SAFETY: The stopped collector owns the live source and a distinct aligned span
            // of its full size. It transfers descriptor ownership to this destination.
            unsafe { HeapObject::initialize_moved_at(raw, source, GC_GENERATION_OLD) }
        } else {
            // SAFETY: The region carved an exclusive aligned span covering the checked header
            // and payload size for the supplied metadata.
            unsafe {
                HeapObject::initialize_at(
                    raw,
                    total_size,
                    type_id,
                    layout_id,
                    gc_ref_mask,
                    GC_GENERATION_OLD,
                )
            }
        }?;
        if let Some(pending) = pending {
            debug_assert!(!reused, "buffered promotion uses a fresh region");
            pending.push((offset, span_size));
        } else {
            self.allocations.insert(offset, span_size);
        }
        self.live_bytes = self.live_bytes.saturating_add(total_size);
        // Header initialization and black color precede publishing the start bit.
        // An epoch reader that observes the start may safely read immutable metadata.
        if phase.load(Ordering::Acquire) != 0 {
            if source.is_some() {
                self.concurrent_marks
                    .set_stopped(offset / GC_REGION_MARK_GRANULE);
            } else {
                self.concurrent_marks.set(offset / GC_REGION_MARK_GRANULE);
            }
        }
        if source.is_some() {
            self.mark_bitmap.mark_stopped(offset);
        } else {
            self.mark_bitmap.mark(offset);
        }
        if self.sweep_pending {
            // Marking is closed, but this region has not yet been swept. New
            // allocations must survive its pending visit, including reused holes.
            object.begin_trace();
        }
        Some((object, reused))
    }

    /// Stopped evacuation into a fresh, exclusively owned promotion region.
    /// No free-span search, zeroing, or per-object tree insertion is needed.
    #[inline]
    /// # Safety
    /// The stopped collector must own the live source, transfer it exactly once,
    /// and supply its full object size and an exclusive fresh promotion region.
    pub(super) unsafe fn allocate_fresh_promotion(
        &mut self,
        phase: &std::sync::atomic::AtomicU8,
        source: HeapObject,
        size: usize,
        pending: &mut Vec<(usize, usize)>,
    ) -> Option<HeapObject> {
        debug_assert!(!self.sweep_quarantined && !self.sweep_pending);
        debug_assert_eq!(self.largest_free_span, 0);
        self.observation.attempt();
        debug_assert_eq!(size, source.size());
        debug_assert!(size.is_multiple_of(GC_REGION_MARK_GRANULE));
        if size > self.capacity - self.used {
            return None;
        }
        let offset = self.used;
        // The validated young span is aligned and this cursor owns its tail.
        self.pristine = false;
        // SAFETY: The stopped collector owns the live source and a distinct aligned span of
        // its full size. It transfers descriptor ownership to this destination.
        let object = unsafe {
            HeapObject::initialize_moved_at(
                // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
                // bounded by its allocation.
                self.base.add(offset),
                source,
                GC_GENERATION_OLD,
            )
        }?;
        self.used += size;
        self.live_bytes += size;
        pending.push((offset, size));
        if phase.load(Ordering::Acquire) != 0 {
            self.concurrent_marks
                .set_stopped(offset / GC_REGION_MARK_GRANULE);
        }
        self.mark_bitmap.mark_stopped(offset);
        Some(object)
    }

    /// Reserve `[offset, offset + len)` for a per-thread allocation buffer,
    /// with `minimum <= len <= maximum`: the first free span of at least
    /// `minimum` bytes, else the bump tail. Returns `(offset, len, reused)`.
    pub(super) fn carve(&mut self, minimum: usize, maximum: usize) -> Option<(usize, usize, bool)> {
        assert!(
            !self.sweep_quarantined,
            "reclaimed spans are not reusable before sweep completion"
        );
        debug_assert!(minimum.is_multiple_of(GC_REGION_MARK_GRANULE));
        let maximum = maximum - maximum % GC_REGION_MARK_GRANULE;
        let carved = if let Some((offset, len)) = self.free_spans.take_up_to(minimum, maximum) {
            Some((offset, len, true))
        } else {
            let tail = self.capacity - self.used;
            (tail >= minimum).then(|| {
                let len = maximum.min(tail - tail % GC_REGION_MARK_GRANULE);
                let offset = self.used;
                self.used += len;
                (offset, len, false)
            })
        };
        self.largest_free_span = self.free_spans.largest();
        if carved.is_some() {
            self.pristine = false;
        }
        carved
    }

    /// Find the object whose payload starts at `address`, or whose payload
    /// contains it when `interior`. Exact lookups test the object-start bit in
    /// O(1); interior lookups use the ordered index and, for an address past
    /// every indexed object, the start bits of not yet indexed buffer objects.
    pub(super) fn object_for_address(&self, address: usize, interior: bool) -> Option<HeapObject> {
        if !self.contains(address) && (interior || address != self.end()) {
            return None;
        }
        let relative = address - self.start();
        let offset = if interior {
            match self.allocations.range(..=relative).next_back() {
                Some((&offset, &span)) if relative < offset + span => offset,
                indexed => {
                    // Only unindexed buffer objects (at most
                    // old_lab::MAX_OBJECT_SPAN each) lie past the indexed one.
                    let floor = indexed
                        .map_or(0, |(&offset, &span)| offset + span)
                        .max(relative.saturating_sub(old_lab::MAX_OBJECT_SPAN));
                    let header = relative.checked_sub(GC_HEADER_SIZE)?;
                    self.mark_bitmap.last_start_in(floor, header)?
                }
            }
        } else {
            let header = relative.checked_sub(GC_HEADER_SIZE)?;
            if !header.is_multiple_of(GC_REGION_MARK_GRANULE) || !self.mark_bitmap.is_marked(header)
            {
                return None;
            }
            header
        };
        // SAFETY: a start bit or index entry names a live object at this offset.
        let object = HeapObject::from_raw(unsafe { self.base.add(offset) }.cast())?;
        let payload = object.payload().as_ptr() as usize;
        let payload_end = object.as_ptr() as usize + object.size();
        ((!interior && payload == address)
            || (interior && address >= payload && address < payload_end))
            .then_some(object)
    }

    #[cfg(test)]
    pub(super) fn release_object(&mut self, object: HeapObject) {
        let offset = object.as_ptr() as usize - self.start();
        let Some(span_size) = self.allocations.remove(&offset) else {
            panic!(
                "willow gc: old object 0x{:x} is missing region allocation metadata",
                object.as_ptr() as usize
            );
        };
        self.live_bytes = self.live_bytes.saturating_sub(object.size());
        object.reclaim_in_place();
        self.mark_bitmap.unmark(offset);
        self.free_spans.push(RegionFreeSpan {
            offset,
            size: span_size,
        });
        self.coalesce_free_spans();
    }

    #[cfg(test)]
    pub(super) fn coalesce_free_spans(&mut self) {
        let mut spans: Vec<_> = self.free_spans.iter().copied().collect();
        spans.sort_unstable_by_key(|span| span.offset);
        let mut merged: Vec<RegionFreeSpan> = Vec::with_capacity(spans.len());
        for span in spans {
            if let Some(last) = merged.last_mut()
                && last.offset + last.size == span.offset
            {
                last.size += span.size;
                continue;
            }
            merged.push(span);
        }
        while merged
            .last()
            .is_some_and(|span| span.offset + span.size == self.used)
        {
            self.used = merged.pop().expect("tail span exists").offset;
        }
        self.largest_free_span = merged.iter().map(|span| span.size).max().unwrap_or(0);
        self.free_spans = FreeSpans::from(merged);
    }

    pub(super) fn available_span(&self) -> usize {
        self.largest_free_span.max(self.capacity - self.used)
    }

    pub(super) fn fragmentation_bytes(&self) -> usize {
        self.used.saturating_sub(self.live_bytes)
    }
}

/// Allocate validated region storage through its collector's allocator owner.
/// # Safety
/// Layout must be nonzero; the caller owns successful storage until deallocation.
pub(super) unsafe fn allocate_region_storage(
    allocator: &RuntimeStorageAllocator,
    layout: Layout,
) -> *mut u8 {
    // SAFETY: The computed nonzero region Layout supplies the required header alignment to the
    // allocator.
    unsafe { allocator.allocate::<true>(layout) }
}

/// Old regions and evacuation initialize published bytes; unused capacity stays opaque.
/// # Safety
/// As for allocate_region_storage; the caller initializes bytes before reading them.
pub(super) unsafe fn allocate_uninitialized_region_storage(
    allocator: &RuntimeStorageAllocator,
    layout: Layout,
) -> *mut u8 {
    // SAFETY: The computed nonzero region Layout supplies the required header alignment to the
    // allocator.
    unsafe { allocator.allocate::<false>(layout) }
}

impl Drop for OldRegion {
    fn drop(&mut self) {
        for &offset in self.allocations.keys() {
            // SAFETY: the region still owns each indexed header.
            HeapObject::from_raw(unsafe { self.base.add(offset) }.cast())
                .expect("live region allocation index names a non-null header")
                .reclaim_in_place();
        }
        if !self.base.is_null() {
            // SAFETY: each region owns one block and `Drop` runs exactly once.
            unsafe { region_cache::free_region_storage(self.base, self.capacity) };
        }
    }
}

#[cfg(test)]
mod zero_initialization_tests {
    use super::*;

    #[derive(Default)]
    pub(crate) struct AllocationCounts {
        pub(crate) allocation_attempts: usize,
        pub(crate) cleared_bytes: usize,
    }
    impl AllocationObservation for AllocationCounts {
        fn attempt(&mut self) {
            self.allocation_attempts += 1;
        }
        fn cleared(&mut self, bytes: usize) {
            self.cleared_bytes += bytes;
        }
    }

    fn assert_zero(object: HeapObject, bytes: usize) {
        // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
        // bounded by its allocation.
        let payload = unsafe { std::slice::from_raw_parts(object.payload().as_ptr(), bytes) };
        assert!(payload.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn fresh_and_reused_regions_preserve_zero_initialization() {
        let _guard = isolated_runtime();
        for kind in [RegionKind::Old, RegionKind::LargeObject] {
            for bytes in [0, 8, 64, 512, 4096, 65536] {
                let allocator = RuntimeStorageAllocator::default();
                let mut region = OldRegion::new(&allocator, kind, 131072).unwrap();
                let dedicated = kind == RegionKind::LargeObject;
                assert_eq!(allocator.zeroed_bytes(), if dedicated { 131072 } else { 0 });
                assert_eq!(region.pristine, dedicated);
                if !dedicated {
                    // SAFETY: No object is published; the test owns all non-pristine capacity.
                    unsafe { std::ptr::write_bytes(region.base, 0xa5, region.capacity) };
                }
                // SAFETY: The requested layout describes the initialized words of this object
                // and its type’s tracing or finalization contract.
                let (first, _) = unsafe { region.allocate_object(0, 0, 0, bytes) }.unwrap();
                assert_zero(first, bytes);
                let span = (GC_HEADER_SIZE + bytes).next_multiple_of(GC_REGION_MARK_GRANULE);
                let first_clear = if dedicated { 0 } else { span };
                assert_eq!(region.observation.cleared_bytes, first_clear);
                assert!(!region.pristine);
                // SAFETY: Allocation or poisoning initialized this unpublished, owned tail.
                let tail = unsafe {
                    std::slice::from_raw_parts(region.base.add(span), region.capacity - span)
                };
                assert!(
                    tail.iter()
                        .all(|byte| *byte == if dedicated { 0 } else { 0xa5 })
                );
                // SAFETY: The region owner reserves this contiguous span. The byte count or offset
                // is bounded by its allocation.
                unsafe { std::ptr::write_bytes(first.payload().as_ptr(), 0xa5, bytes) };
                region.release_object(first);
                assert_eq!(region.used, 0);
                assert!(
                    !region.pristine,
                    "tail trimming cannot restore fresh backing"
                );
                // SAFETY: The requested layout describes the initialized words of this object
                // and its type’s tracing or finalization contract.
                let (second, _) = unsafe { region.allocate_object(0, 0, 0, bytes) }.unwrap();
                assert_zero(second, bytes);
                assert_eq!(region.observation.cleared_bytes, first_clear + span);
                println!(
                    "kind={kind:?} bytes={bytes} fresh_clear_bytes={first_clear} cumulative_clear_bytes={}",
                    region.observation.cleared_bytes
                );
            }
        }
    }

    #[test]
    fn released_storage_reuse_clears_every_allocation() {
        for kind in [RegionKind::Old, RegionKind::LargeObject] {
            let mut released =
                OldRegion::new(&RuntimeStorageAllocator::default(), kind, 4096).unwrap();
            let base = released.take_storage();
            drop(released);
            // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
            // bounded by its allocation.
            unsafe { std::ptr::write_bytes(base, 0xa5, 4096) };
            // SAFETY: released storage of exactly 4096 bytes, owned here.
            let mut region = unsafe { OldRegion::reuse(kind, 4096, base) };
            assert_eq!(region.start(), base as usize);
            assert!(!region.pristine);
            let bytes = 4096 - GC_HEADER_SIZE;
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            let (object, _) = unsafe { region.allocate_object(0, 0, 0, bytes) }.unwrap();
            assert_zero(object, bytes);
            assert_eq!(region.observation.cleared_bytes, 4096);
        }
    }

    #[test]
    fn reclaimed_middle_hole_is_cleared() {
        let _guard = isolated_runtime();
        let mut region =
            OldRegion::new(&RuntimeStorageAllocator::default(), RegionKind::Old, 4096).unwrap();
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let (first, _) = unsafe { region.allocate_object(0, 0, 0, 64) }.unwrap();
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let (_last, _) = unsafe { region.allocate_object(0, 0, 0, 64) }.unwrap();
        // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
        // bounded by its allocation.
        unsafe { std::ptr::write_bytes(first.payload().as_ptr(), 0xa5, 64) };
        region.release_object(first);
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let (replacement, reused) = unsafe { region.allocate_object(0, 0, 0, 64) }.unwrap();
        assert!(reused);
        assert_zero(replacement, 64);
    }

    #[test]
    fn lab_carving_and_promotion_preserve_initialization() {
        let _guard = isolated_runtime();
        let mut carved =
            OldRegion::new(&RuntimeStorageAllocator::default(), RegionKind::Old, 4096).unwrap();
        assert!(carved.carve(4096, 4096).is_some());
        assert!(!carved.pristine);
        // Model a dirty retired LAB whose whole span became the bump tail.
        // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
        // bounded by its allocation.
        unsafe { std::ptr::write_bytes(carved.base, 0xa5, carved.capacity) };
        carved.used = 0;
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let (object, _) = unsafe { carved.allocate_object(0, 0, 0, 64) }.unwrap();
        assert_zero(object, 64);

        for buffered in [false, true] {
            let mut source_region =
                OldRegion::new(&RuntimeStorageAllocator::default(), RegionKind::Old, 4096).unwrap();
            // SAFETY: The requested layout describes the initialized words of this object and its
            // type’s tracing or finalization contract.
            let (source, _) = unsafe { source_region.allocate_object(0, 0, 0, 64) }.unwrap();
            // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
            // bounded by its allocation.
            unsafe { std::ptr::write_bytes(source.payload().as_ptr(), 0xa5, 64) };
            let mut destination =
                OldRegion::new(&RuntimeStorageAllocator::default(), RegionKind::Old, 4096).unwrap();
            let copied = if buffered {
                let mut pending = Vec::new();
                // SAFETY: The caller establishes the type and layout and exclusive access to
                // any evacuation source. The region owns the destination storage.
                let copied = unsafe {
                    destination.allocate_fresh_promotion(
                        crate::runtime::current().mark_phase(),
                        source,
                        source.size(),
                        &mut pending,
                    )
                }
                .unwrap();
                destination.allocations.extend(pending);
                copied
            } else {
                // SAFETY: The stopped evacuation uses metadata and size from the live source
                // and transfers it once into a distinct region span.
                unsafe { destination.allocate_object_for_move(0, 0, 0, 64, Some(source)) }
                    .unwrap()
                    .0
            };
            // Evacuation's caller copies payload bytes after the region has
            // initialized the destination header and before publication.
            // SAFETY: The live source and fresh destination are distinct, and both reserve the
            // requested payload size.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    source.payload().as_ptr(),
                    copied.payload().as_ptr(),
                    64,
                )
            };
            // SAFETY: The region owner reserves this contiguous span. The byte count or offset is
            // bounded by its allocation.
            assert_eq!(unsafe { copied.payload().as_ptr().read() }, 0xa5);
            destination.release_object(copied);
            assert!(!destination.pristine);
            // SAFETY: The requested layout describes the initialized words of this object and
            // its type’s tracing or finalization contract.
            let (replacement, _) = unsafe { destination.allocate_object(0, 0, 0, 64) }.unwrap();
            assert_zero(replacement, 64);
        }
    }
}
