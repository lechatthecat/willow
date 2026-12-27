//! Region-sized epoch views. Persistent atomic start/mark bits stay with their
//! allocation; an epoch copies no per-object metadata. Collection serialization
//! and the stopped minor interlock keep backing storage alive while marker
//! readers are active. Minor relocation refreshes views only after quiescence.
use super::*;

const PAGE_BYTES: usize = 4096;
use super::epoch_observation::{
    EpochEvents, EpochObservation, EpochObservationRef, RegionEvents, RegionObservation,
    ViewEvents, ViewObservation,
};

struct RegionView {
    base: usize,
    capacity: usize,
    starts: Arc<concurrent_bitmap::ConcurrentMarkBits>,
    marks: Arc<concurrent_bitmap::ConcurrentMarkBits>,
}
impl RegionView {
    fn position(&self, header: usize) -> Option<usize> {
        let offset = header.checked_sub(self.base)?;
        (offset < self.capacity && offset.is_multiple_of(GC_REGION_MARK_GRANULE))
            .then_some(offset / GC_REGION_MARK_GRANULE)
    }
}

/// Collector serialization owns extent lifetimes. Only Arc metadata and
/// immutable extent coordinates are copied under the heap mutex; page-index
/// construction and bitmap reset run after releasing it, with phase inactive.
pub(super) struct Preparation {
    view_observation: ViewObservation,
    views: Vec<(RegionView, bool)>,
    old_regions: usize,
    old_objects: usize,
    objects: usize,
}
impl Preparation {
    pub(super) fn build(self, reset: bool) -> (RegionIndex, usize) {
        // Each regular page has at most two extent candidates. This upper
        // bound avoids repeated table growth without indexing large payloads.
        let (pages, large) =
            self.views
                .iter()
                .fold((0usize, 0usize), |(pages, large), (view, dedicated)| {
                    if *dedicated {
                        (
                            pages,
                            large.checked_add(1).expect("extent count fits usize"),
                        )
                    } else {
                        assert!(
                            view.capacity >= PAGE_BYTES,
                            "regular GC regions must span at least one index page"
                        );
                        let end = view
                            .base
                            .checked_add(view.capacity - 1)
                            .expect("live extent fits address space");
                        let count = end / PAGE_BYTES - view.base / PAGE_BYTES + 1;
                        (
                            pages
                                .checked_add(count)
                                .expect("page candidate count fits usize"),
                            large,
                        )
                    }
                });
        let mut page_index = IdMap::default();
        page_index.reserve(pages);
        let mut large_index = IdMap::default();
        large_index.reserve(large);
        let mut index = RegionIndex {
            regions: Vec::with_capacity(self.views.len()),
            tlab_ids: Vec::with_capacity(self.views.len() - self.old_regions),
            free_views: Vec::new(),
            last_id: 0,
            pages: page_index,
            large: large_index,
            objects: self.objects,
            old_regions: self.old_regions,
            old_objects: self.old_objects,
            observation: RegionObservation::default(),
            view_observation: self.view_observation,
        };
        let mut words = 0;
        for (position, (view, large)) in self.views.into_iter().enumerate() {
            if reset {
                words += view.marks.word_count();
                view.marks.clear();
            }
            index.add(view.base, view.capacity, &view.starts, &view.marks, large);
            if position >= self.old_regions {
                index.tlab_ids.push(index.last_view_id());
            }
        }
        (index, words)
    }
}

pub(super) struct LatePreparation {
    views: Vec<(RegionView, bool)>,
    new_old_regions: usize,
    old_regions: usize,
    old_objects: usize,
    objects: usize,
}

pub(super) struct RegionIndex {
    regions: Vec<Option<RegionView>>,
    tlab_ids: Vec<usize>,
    free_views: Vec<usize>,
    last_id: usize,
    // Fixed-size regular regions/chunks intersect a bounded number of pages.
    // Disjoint allocations of at least one page yield at most two candidates
    // per page, even when the underlying allocator does not page-align them.
    pages: IdMap<usize, [usize; 2]>,
    // Dedicated large allocations have exactly one start. Never index their
    // payload pages or allocate mark metadata proportional to payload size.
    large: IdMap<usize, usize>,
    objects: usize,
    old_regions: usize,
    old_objects: usize,
    observation: RegionObservation,
    view_observation: ViewObservation,
}
impl RegionIndex {
    #[cfg(test)]
    pub(super) fn capture(state: &GcState) -> Self {
        // Reset happened before the stop while the collector held epoch
        // serialization. This stopped publication only captures region views.
        Self::capture_preserving_marks(state)
    }
    pub(super) fn snapshot(state: &GcState) -> Preparation {
        let mut views = Vec::with_capacity(state.old_regions.len() + state.tlab_chunks.len());
        let mut old_objects = 0;
        for region in &state.old_regions {
            views.push((
                RegionView {
                    base: region.start(),
                    capacity: region.capacity,
                    starts: region.mark_bitmap.bits.clone(),
                    marks: region.concurrent_marks.clone(),
                },
                region.kind == RegionKind::LargeObject,
            ));
            old_objects += region.allocations.len();
        }
        for chunk in &state.tlab_chunks {
            views.push((
                RegionView {
                    base: chunk.base as usize,
                    capacity: chunk.capacity,
                    starts: chunk.mark_bitmap.bits.clone(),
                    marks: chunk.concurrent_marks.clone(),
                },
                false,
            ));
        }
        Preparation {
            view_observation: state.epoch_views.share(),
            views,
            old_regions: state.old_regions.len(),
            old_objects,
            objects: state.total_allocs.saturating_sub(state.total_frees) as usize,
        }
    }

    #[cfg(test)]
    fn capture_preserving_marks(state: &GcState) -> Self {
        Self::snapshot(state).build(false).0
    }
    /// Old extents cannot disappear during minor STW. Retain their page index
    /// and rebuild only TLAB extents plus newly allocated old regions. Work is
    /// independent of existing old-region pages/payload bytes. Retained pinned
    /// TLABs remain part of the TLAB extent count.
    fn refresh_stopped(&mut self, state: &GcState) {
        assert!(state.old_regions.len() >= self.old_regions);
        self.observation.reset_pages();
        for id in self.tlab_ids.drain(..) {
            let view = self.regions[id]
                .take()
                .expect("registered TLAB ID retains its region view until refresh");
            for page in view.base / PAGE_BYTES..=(view.base + view.capacity - 1) / PAGE_BYTES {
                self.observation.page();
                let candidates = self
                    .pages
                    .get_mut(&page)
                    .expect("indexed region extent has entries for all covered pages");
                for candidate in candidates.iter_mut() {
                    if *candidate == id {
                        *candidate = usize::MAX;
                    }
                }
                if candidates[0] == usize::MAX {
                    candidates.swap(0, 1);
                }
                if candidates[0] == usize::MAX {
                    self.pages.remove(&page);
                }
            }
            self.free_views.push(id);
        }
        self.objects = self.old_objects;
        for region in &state.old_regions[self.old_regions..] {
            self.add(
                region.start(),
                region.capacity,
                &region.mark_bitmap.bits,
                &region.concurrent_marks,
                region.kind == RegionKind::LargeObject,
            );
            self.objects += region.allocations.len();
        }
        self.old_regions = state.old_regions.len();
        self.old_objects = self.objects;
        for chunk in &state.tlab_chunks {
            self.add(
                chunk.base as usize,
                chunk.capacity,
                &chunk.mark_bitmap.bits,
                &chunk.concurrent_marks,
                false,
            );
            self.tlab_ids.push(self.last_view_id());
            self.objects += if chunk.needs_index() {
                chunk.mark_bitmap.bits.count()
            } else {
                chunk.header_offsets.len()
            };
        }
    }

    fn add(
        &mut self,
        base: usize,
        capacity: usize,
        starts: &Arc<concurrent_bitmap::ConcurrentMarkBits>,
        marks: &Arc<concurrent_bitmap::ConcurrentMarkBits>,
        large: bool,
    ) {
        self.view_observation.add();
        let view = Some(RegionView {
            base,
            capacity,
            starts: starts.clone(),
            marks: marks.clone(),
        });
        let id = if let Some(id) = self.free_views.pop() {
            self.regions[id] = view;
            id
        } else {
            self.regions.push(view);
            self.regions.len() - 1
        };
        self.last_id = id;
        if large {
            self.large.insert(base, id);
        } else {
            assert!(
                capacity >= PAGE_BYTES,
                "regular GC regions must span at least one index page"
            );
            for page in base / PAGE_BYTES..=(base + capacity - 1) / PAGE_BYTES {
                self.observation.page();
                let candidates = self.pages.entry(page).or_insert([usize::MAX; 2]);
                let slot = candidates
                    .iter_mut()
                    .find(|slot| **slot == usize::MAX)
                    .expect("disjoint page-sized regions have at most two candidates per page");
                *slot = id;
            }
        }
    }
    pub(super) fn publication_counts(&self) -> (usize, usize) {
        (self.regions.len(), self.pages.len() + self.large.len())
    }

    fn last_view_id(&self) -> usize {
        self.last_id
    }

    /// Snapshot only new extents under the heap mutex. Publish their page map
    /// after releasing that mutex and the initial global stop.
    ///
    /// `stopped_chunks` is the TLAB chunk count at the initial stop. Chunks
    /// appended after it hold only uncolored post-snapshot allocations; indexing
    /// them would make sweep reclaim their live objects, so they stay outside
    /// the epoch and implicitly black. Old regions color their allocations.
    fn snapshot_late(&self, state: &GcState, stopped_chunks: usize) -> LatePreparation {
        let new_old_regions = state.old_regions.len() - self.old_regions;
        let late_chunks = &state.tlab_chunks[self.tlab_ids.len()..stopped_chunks];
        let mut views = Vec::with_capacity(new_old_regions + late_chunks.len());
        let mut old_objects = self.old_objects;
        for region in &state.old_regions[self.old_regions..] {
            views.push((
                RegionView {
                    base: region.start(),
                    capacity: region.capacity,
                    starts: region.mark_bitmap.bits.clone(),
                    marks: region.concurrent_marks.clone(),
                },
                region.kind == RegionKind::LargeObject,
            ));
            old_objects += region.allocations.len();
        }
        for chunk in late_chunks {
            views.push((
                RegionView {
                    base: chunk.base as usize,
                    capacity: chunk.capacity,
                    starts: chunk.mark_bitmap.bits.clone(),
                    marks: chunk.concurrent_marks.clone(),
                },
                false,
            ));
        }
        LatePreparation {
            views,
            new_old_regions,
            old_regions: state.old_regions.len(),
            old_objects,
            objects: state.total_allocs.saturating_sub(state.total_frees) as usize,
        }
    }

    fn publish_late(&mut self, preparation: LatePreparation) {
        for (position, (view, large)) in preparation.views.into_iter().enumerate() {
            self.add(view.base, view.capacity, &view.starts, &view.marks, large);
            if position >= preparation.new_old_regions {
                self.tlab_ids.push(self.last_view_id());
            }
        }
        self.old_regions = preparation.old_regions;
        self.old_objects = preparation.old_objects;
        self.objects = preparation.objects;
    }

    #[cfg(test)]
    fn complete_initial(&mut self, state: &GcState) {
        self.publish_late(self.snapshot_late(state, state.tlab_chunks.len()));
    }

    fn locate_region_id(&self, address: usize) -> Option<(usize, usize)> {
        self.observation.lookup();
        let header = address.checked_sub(GC_HEADER_SIZE)?;
        if let Some(&id) = self.large.get(&header) {
            let view = self.regions[id]
                .as_ref()
                .expect("large-object index refers to an occupied region view");
            return view.position(header).map(|bit| (id, bit));
        }
        for &id in self.pages.get(&(header / PAGE_BYTES))? {
            if id == usize::MAX {
                break;
            }
            let view = self.regions[id]
                .as_ref()
                .expect("live page candidate refers to an occupied region view");
            if let Some(bit) = view.position(header) {
                return Some((id, bit));
            }
        }
        None
    }
    fn locate_region(&self, address: usize) -> Option<(&RegionView, usize)> {
        let (id, bit) = self.locate_region_id(address)?;
        Some((
            self.regions[id]
                .as_ref()
                .expect("successful region lookup identified an occupied view"),
            bit,
        ))
    }
    #[inline]
    fn locate_extent_cached(
        &self,
        address: usize,
        hint: &mut Option<usize>,
    ) -> Option<(&RegionView, usize)> {
        let header = address.checked_sub(GC_HEADER_SIZE)?;
        if let Some(id) = *hint
            && let Some(view) = self.regions.get(id).and_then(Option::as_ref)
            && let Some(bit) = view.position(header)
        {
            return Some((view, bit));
        }
        let (id, bit) = self.locate_region_id(address)?;
        *hint = Some(id);
        let view = self.regions[id]
            .as_ref()
            .expect("successful region lookup identified an occupied view");
        Some((view, bit))
    }
    fn locate_cached(
        &self,
        address: usize,
        hint: &mut Option<usize>,
    ) -> Option<(&RegionView, usize)> {
        self.locate_extent_cached(address, hint)
            .filter(|(view, bit)| view.starts.contains(*bit))
    }
    fn locate(&self, address: usize) -> Option<(&RegionView, usize)> {
        self.locate_region(address)
            .filter(|(view, bit)| view.starts.contains(*bit))
    }
}

// Real heaps use RegionIndex directly. Synthetic addresses belong only to the
// injected fixture backend; region lookup/marking has one implementation.
#[cfg(not(test))]
type EpochData = RegionIndex;
#[cfg(test)]
#[path = "epoch_test_backend.rs"]
mod test_backend;
#[cfg(test)]
use test_backend::EpochData;

impl RegionIndex {
    #[cfg(not(test))]
    fn from_regions(index: Self) -> Self {
        index
    }
    fn len(&self) -> usize {
        self.objects
    }
    fn contains_extent(&self, base: usize) -> bool {
        self.locate_region(base + GC_HEADER_SIZE).is_some()
    }
    fn contains(&self, address: usize) -> bool {
        self.locate(address).is_some()
    }
    fn claim(&self, address: usize) -> bool {
        self.locate(address)
            .is_some_and(|(view, bit)| view.marks.claim(bit))
    }
    fn is_marked(&self, address: usize) -> bool {
        self.locate(address)
            .is_some_and(|(view, bit)| view.marks.contains(bit))
    }
    fn retains_allocated(&self, address: usize) -> bool {
        self.locate_region(address)
            .is_none_or(|(view, bit)| view.marks.contains(bit))
    }
    #[cfg(test)]
    fn metadata(&self, address: usize) -> Option<raw_heap::TraceMetadata> {
        self.locate(address)?;
        HeapObject::from_raw((address - GC_HEADER_SIZE) as *mut GcHeader)
            .map(|o| o.trace_metadata())
    }
    unsafe fn claimed_metadata(&self, address: usize) -> raw_heap::TraceMetadata {
        debug_assert!(self.contains(address));
        Self::read_claimed_header(address)
    }
    fn read_claimed_header(address: usize) -> raw_heap::TraceMetadata {
        HeapObject::from_raw((address - GC_HEADER_SIZE) as *mut GcHeader)
            .expect("claimed allocation is nonnull")
            .trace_metadata()
    }
    #[cfg(not(test))]
    // A drain owns the allocation lifetime; release builds must not reacquire
    // an epoch read lock for each already-claimed object.
    unsafe fn claimed_metadata_unlocked(
        index: &std::sync::RwLock<Self>,
        address: usize,
    ) -> raw_heap::TraceMetadata {
        debug_assert!(willow_abi::sync::recover_lock(index.read()).contains(address));
        Self::read_claimed_header(address)
    }
    fn uniform_extent(&self, base: usize, capacity: usize) -> Option<bool> {
        self.locate_extent_cached(base + GC_HEADER_SIZE, &mut None)
            .and_then(|(view, _)| {
                if view.base != base || view.capacity != capacity {
                    return None;
                }
                if view.marks.iter_set().next().is_none() {
                    Some(false)
                } else if view.marks.contains_all(&view.starts) {
                    Some(true)
                } else {
                    None
                }
            })
    }
    fn retains_allocated_cached(&self, address: usize, hint: &mut Option<usize>) -> bool {
        self.locate_extent_cached(address, hint)
            .is_none_or(|(view, bit)| view.marks.contains(bit))
    }
    fn needs_start_publication(&self, address: usize) -> bool {
        self.locate_region(address).is_some()
    }
    fn claim_metadata(
        &self,
        address: usize,
        hint: &mut Option<usize>,
    ) -> Option<Option<raw_heap::TraceMetadata>> {
        let (view, bit) = self.locate_cached(address, hint)?;
        if !view.marks.claim(bit) {
            return Some(None);
        }
        let object = HeapObject::from_raw((address - GC_HEADER_SIZE) as *mut GcHeader)
            .expect("published start names a header");
        Some(Some(object.trace_metadata()))
    }
}

pub(super) struct EpochIndex(std::sync::RwLock<EpochData>, pub(super) EpochObservation);
/// Short reader for a batch; never held across a trace callback or safepoint.
pub(super) struct EpochReader<'a>(
    std::sync::RwLockReadGuard<'a, EpochData>,
    EpochObservationRef<'a>,
);
impl EpochReader<'_> {
    /// # Safety
    /// The address names a claimed allocation whose lifetime is owned by this drain.
    pub(super) unsafe fn claimed_metadata(&self, address: usize) -> raw_heap::TraceMetadata {
        // SAFETY: Only the worker that claimed this live epoch entry reads its metadata, before
        // the epoch is retired.
        unsafe { self.0.claimed_metadata(address) }
    }
    pub(super) fn uniform_extent(&self, base: usize, capacity: usize) -> Option<bool> {
        self.0.uniform_extent(base, capacity)
    }
    #[inline]
    pub(super) fn retains_allocated_cached(
        &self,
        address: usize,
        hint: &mut Option<usize>,
    ) -> bool {
        self.0.retains_allocated_cached(address, hint)
    }
    pub(super) fn needs_start_publication(&self, address: usize) -> bool {
        self.0.needs_start_publication(address)
    }
    pub(super) fn claim_metadata(
        &self,
        address: usize,
        hint: &mut Option<usize>,
    ) -> Option<Option<raw_heap::TraceMetadata>> {
        self.1.claim();
        self.0.claim_metadata(address, hint)
    }
}
impl EpochIndex {
    pub(super) fn regions(index: RegionIndex) -> Self {
        Self(
            std::sync::RwLock::new(EpochData::from_regions(index)),
            EpochObservation::default(),
        )
    }
    pub(super) fn snapshot_late(&self, state: &GcState, stopped_chunks: usize) -> LatePreparation {
        willow_abi::sync::recover_lock(self.0.read()).snapshot_late(state, stopped_chunks)
    }
    pub(super) fn publish_late(&self, preparation: LatePreparation) {
        willow_abi::sync::recover_lock(self.0.write()).publish_late(preparation);
    }
    pub(super) fn refresh_stopped(&self, state: &GcState) {
        willow_abi::sync::recover_lock(self.0.write()).refresh_stopped(state);
    }
    #[cfg(test)]
    pub(super) fn synthetic(
        objects: impl IntoIterator<Item = (usize, raw_heap::TraceMetadata)>,
    ) -> Self {
        Self(
            std::sync::RwLock::new(EpochData::synthetic(objects)),
            EpochObservation::default(),
        )
    }
    pub(super) fn len(&self) -> usize {
        willow_abi::sync::recover_lock(self.0.read()).len()
    }
    pub(super) fn contains_extent(&self, base: usize) -> bool {
        willow_abi::sync::recover_lock(self.0.read()).contains_extent(base)
    }
    pub(super) fn contains(&self, address: usize) -> bool {
        willow_abi::sync::recover_lock(self.0.read()).contains(address)
    }
    pub(super) fn claim(&self, address: usize) -> bool {
        willow_abi::sync::recover_lock(self.0.read()).claim(address)
    }
    pub(super) fn reader(&self) -> EpochReader<'_> {
        self.1.read();
        let reader = EpochReader(
            willow_abi::sync::recover_lock(self.0.read()),
            EpochObservation::borrow(&self.1),
        );
        self.1.acquired();
        reader
    }
    pub(super) fn is_marked(&self, address: usize) -> bool {
        willow_abi::sync::recover_lock(self.0.read()).is_marked(address)
    }
    /// Partition non-null `values` under one read lock: push those a claim
    /// could still turn into work onto `pending`, and count those already
    /// marked and those unindexed outside every captured extent once late
    /// extents are published (implicitly black). Returns `(marked, unindexed)`.
    pub(super) fn retain_claimable(
        &self,
        values: &[usize],
        late_published: bool,
        pending: &mut Vec<usize>,
    ) -> (u64, u64) {
        let index = willow_abi::sync::recover_lock(self.0.read());
        let (mut marked, mut unindexed) = (0, 0);
        for &address in values.iter().filter(|&&address| address != 0) {
            if index.is_marked(address) {
                marked += 1;
            } else if late_published
                && !index.contains(address)
                && !index.needs_start_publication(address)
            {
                unindexed += 1;
            } else {
                pending.push(address);
            }
        }
        (marked, unindexed)
    }
    pub(super) fn retains_allocated(&self, address: usize) -> bool {
        willow_abi::sync::recover_lock(self.0.read()).retains_allocated(address)
    }
    /// # Safety
    /// Address must name an allocation claimed by this epoch's active drain.
    pub(super) unsafe fn claimed_metadata(&self, address: usize) -> raw_heap::TraceMetadata {
        // SAFETY: Only the worker that claimed this live epoch entry reads its metadata, before
        // the epoch is retired.
        unsafe { EpochData::claimed_metadata_unlocked(&self.0, address) }
    }
    #[cfg(test)]
    pub(super) fn marked_count(&self) -> usize {
        self.0.read().unwrap().marked_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claimed_metadata_with_waiting_late_publisher_completes() {
        use std::time::{Duration, Instant};
        const KEY: &str = "WILLOW_EPOCH_READER_RACE_CHILD";
        const TEST: &str =
            "gc::epoch_index::tests::claimed_metadata_with_waiting_late_publisher_completes";
        let Ok(mode) = std::env::var(KEY) else {
            // A regressed recursive read cannot be unwound. Bound each shape
            // in its own child so failure never wedges the test runner.
            for mode in ["object", "batch"] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"])
                    .env(KEY, mode)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(60);
                while child.try_wait().unwrap().is_none() {
                    if Instant::now() >= deadline {
                        child.kill().unwrap();
                        let output = child.wait_with_output().unwrap();
                        panic!("{mode} drain/publisher deadlocked: {output:?}");
                    }
                    std::thread::yield_now();
                }
                let output = child.wait_with_output().unwrap();
                assert!(output.status.success(), "{mode}: {output:?}");
            }
            return;
        };
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let objects = [willow_alloc_typed(8, 1), willow_alloc_typed(8, 1)];
        let index = RegionIndex::capture(&runtime().heap.lock().unwrap());
        let cycle = Arc::new(ConcurrentCycle::with_index(
            EpochIndex::regions(index),
            IdSet::default(),
            IdMap::default(),
            0,
        ));
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let late_object = unsafe { willow_gc_alloc_layout(0, 0, GC_OLD_REGION_SIZE as i64, 0) };
        let late = {
            let state = runtime().heap.lock().unwrap();
            cycle.objects.snapshot_late(&state, state.tlab_chunks.len())
        };
        assert!(!cycle.objects.contains(late_object as usize));
        if mode == "object" {
            for object in objects {
                cycle.enqueue(object);
            }
        } else {
            assert_eq!(mode, "batch");
            cycle.enqueue_satb_batch(&objects.map(|object| object as usize));
        }
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let publisher_cycle = cycle.clone();
        let publisher = std::thread::spawn(crate::runtime::serving(move || {
            start_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            // The generated-object reader is already held: this publication
            // cannot acquire its write lock until that reader is released.
            assert!(matches!(
                publisher_cycle.objects.0.try_write(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            waiting_tx.send(()).unwrap();
            publisher_cycle.objects.publish_late(late);
        }));
        let reader_cycle = Arc::downgrade(&cycle);
        cycle.objects.1.set_hook(move || {
            let reader_cycle = reader_cycle.upgrade().expect("drain retains the cycle");
            start_tx.send(()).unwrap();
            waiting_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            // Linux's writer-preferring lock exposes the queued writer by
            // denying a fresh read. Other OS policies may allow new readers.
            if cfg!(target_os = "linux") {
                crate::test_sync::until("publisher did not queue behind its reader", || {
                    matches!(
                        reader_cycle.objects.0.try_read(),
                        Err(std::sync::TryLockError::WouldBlock)
                    )
                });
            }
            // Other lock policies need not reject new readers. The publisher's
            // failed try_write above still proves it meets the held reader.
        });
        let mut worker = cycle.queue.register_assist();
        let (scanned, _) = cycle.drain_worker(8, &mut Vec::new(), &mut worker);
        assert_eq!(scanned, 2);
        assert!(!cycle.objects.1.has_hook());
        publisher.join().unwrap();
        assert_eq!(cycle.active_drains.load(Ordering::Acquire), 0);
        assert!(cycle.objects.0.try_write().is_ok(), "epoch reader leaked");
        assert!(cycle.objects.contains(late_object as usize));
        for object in objects {
            assert!(cycle.is_marked(object as usize));
        }
        assert_eq!(cycle.work.lock().unwrap().scanned_bytes, 16);
        assert!(cycle.queue.snapshot().is_drained());
        drop(worker);
        assert_eq!(cycle.queue.end_epoch(), 0);
        drop(cycle);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn minor_refresh_does_not_rebuild_existing_old_pages_or_clear_colors() {
        let _guard = isolated_runtime();
        for count in [1, 16, 64, 256] {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal_for_test() };
            let mut roots = Vec::with_capacity(count);
            // Separate regular old regions make an adverse old-heap dimension.
            for _ in 0..count {
                // SAFETY: The requested layout describes the initialized words of this object
                // and its type’s tracing or finalization contract.
                roots.push(unsafe {
                    willow_gc_alloc_layout(1, 0, (GC_OLD_REGION_SIZE / 2) as i64, 0)
                });
                // SAFETY: Capacity was reserved for every push. The last element is initialized
                // and its address stays valid until all of these roots are popped.
                unsafe { willow_push_root(roots.as_mut_ptr().add(roots.len() - 1)) };
            }
            let tls = tlab_state_for_test();
            // SAFETY: The fixture owns the stable TLAB through unregistration. The requested
            // size and tracing metadata describe the object initialized here.
            let mut young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 2, 0, 8, 0) };
            let slot = (&mut young as *mut *mut u8).cast::<u8>();
            runtime().runtime_root_slots.add(slot);
            let (_, cycle) = root_handshake::begin().unwrap();
            for &root in &roots {
                cycle.objects.claim(root as usize);
            }
            minor::collect_owned();
            let guard = cycle.objects.0.read().unwrap();
            let EpochData::Regions(index) = &*guard else {
                unreachable!()
            };
            // One source and one destination TLAB. Existing old pages cost zero.
            let bound = 2 * (GC_TLAB_CHUNK_SIZE / PAGE_BYTES + 1);
            assert!(index.observation.page_visits <= bound);
            eprintln!(
                "minor_refresh old_objects={count} page_visits={} bound={bound}",
                index.observation.page_visits
            );
            drop(guard);
            for &root in &roots {
                assert!(cycle.is_marked(root as usize));
            }
            assert!(cycle.is_marked(young as usize));
            let mut bound = 0;
            for round in 0..64 {
                let state = runtime().heap.lock().unwrap();
                cycle.objects.refresh_stopped(&state);
                let guard = cycle.objects.0.read().unwrap();
                let EpochData::Regions(index) = &*guard else {
                    unreachable!()
                };
                if round == 0 {
                    bound = index.regions.len();
                }
                assert_eq!(
                    index.regions.len(),
                    bound,
                    "retired view slots must be reused"
                );
                assert!(index.observation.page_visits <= 2 * (GC_TLAB_CHUNK_SIZE / PAGE_BYTES + 1));
            }
            println!(
                "minor_refresh old_objects={count} repeated_refreshes=64 view_slot_bound={bound}"
            );
            runtime().runtime_root_slots.remove(slot);
            crate::runtime::current()
                .mark_phase()
                .store(0, Ordering::Release);
            marking::set_concurrent_cycle(&mut runtime().heap.lock().unwrap(), None);
            cycle.queue.end_epoch();
            // SAFETY: The removed shadow-stack entries belong to this operation and their
            // slot storage is still live.
            unsafe { willow_pop_roots(count as i32) };
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn epoch_preparation_phase_zero_allocation_race_preserves_pre_activation_edges() {
        let _test = isolated_runtime();
        for _ in 0..32 {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { reset_internal_for_test() };
            // Thirty-two remark stops per run: a preempted 1ms stop would
            // take the stopped fallback this test does not exercise.
            crate::gc::deterministic_remark_clock_for_test();
            runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
            let collector = cycle_wait::CollectorGuard::try_acquire().unwrap();
            let mut root = willow_alloc_typed(8, 1);
            // SAFETY: The initialized slot stays at this address until its registration is
            // popped; collection may rewrite it there.
            unsafe { willow_push_root(&raw mut root) };
            // Stale previous-epoch colors must be reset, while allocation only
            // publishes starts and immutable headers under phase zero.
            let snapshot = {
                let state = runtime().heap.lock().unwrap();
                state.old_regions[0].concurrent_marks.set(0);
                RegionIndex::snapshot(&state)
            };
            let begin = Arc::new(std::sync::Barrier::new(2));
            let publisher = {
                let begin = begin.clone();
                let address = root as usize;
                std::thread::spawn(crate::runtime::serving(move || {
                    let _mutator = MutatorRegistration::new();
                    begin.wait();
                    // SAFETY: The requested layout describes the initialized words of this
                    // object and its type’s tracing or finalization contract.
                    let child =
                        unsafe { willow_gc_alloc_layout(0, 0, GC_OLD_REGION_SIZE as i64, 0) };
                    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves
                    // the accessed words.
                    unsafe {
                        store_gc_reference(address as *mut *mut u8, child);
                    }
                    child as usize
                }))
            };
            begin.wait();
            let (prepared, _) = snapshot.build(true);
            let child = publisher.join().unwrap();
            let cycle = Arc::new(ConcurrentCycle::with_index(
                EpochIndex::regions(prepared),
                IdSet::default(),
                IdMap::default(),
                1,
            ));
            let late = {
                let mut state = runtime().heap.lock().unwrap();
                marking::set_concurrent_cycle(&mut state, Some(cycle.clone()));
                crate::runtime::current()
                    .mark_phase()
                    .store(1, Ordering::Release);
                cycle.objects.snapshot_late(&state, state.tlab_chunks.len())
            };
            cycle.objects.publish_late(late);
            cycle.enqueue(root);
            let (_, plan) = mark_closure::finish(&cycle, std::time::Instant::now()).unwrap();
            assert!(cycle.is_marked(root as usize));
            assert!(cycle.is_marked(child));
            sweep::concurrent(plan);
            assert_eq!(
                willow_gc_allocated_bytes(),
                (2 * GC_HEADER_SIZE + 8 + GC_OLD_REGION_SIZE) as i64
            );
            // SAFETY: The removed shadow-stack entries belong to this operation and their
            // slot storage is still live.
            unsafe { willow_pop_roots(1) };
            drop(collector);
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn late_extent_root_enqueued_before_late_publication_is_marked() {
        let _test = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let collector = cycle_wait::CollectorGuard::try_acquire().unwrap();
        let mut anchor = willow_alloc_typed(8, 0);
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut anchor) };
        let (prepared, _) = {
            let state = runtime().heap.lock().unwrap();
            RegionIndex::snapshot(&state)
        }
        .build(true);
        // Created after preparation at phase zero: unmarked and outside every
        // captured extent until late publication.
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let mut late_root = unsafe { willow_gc_alloc_layout(0, 0, GC_OLD_REGION_SIZE as i64, 0) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut late_root) };
        let mut cycle = ConcurrentCycle::with_index(
            EpochIndex::regions(prepared),
            IdSet::default(),
            IdMap::default(),
            2,
        );
        cycle.late_published = std::sync::atomic::AtomicBool::new(false);
        let cycle = Arc::new(cycle);
        let late = {
            let mut state = runtime().heap.lock().unwrap();
            marking::set_concurrent_cycle(&mut state, Some(cycle.clone()));
            crate::runtime::current()
                .mark_phase()
                .store(1, Ordering::Release);
            cycle.objects.snapshot_late(&state, state.tlab_chunks.len())
        };
        // Root snapshot precedes late publication, as in the root handshake.
        cycle.enqueue(anchor);
        cycle.enqueue(late_root);
        assert!(
            cycle
                .unindexed
                .lock()
                .unwrap()
                .contains(&(late_root as usize))
        );
        cycle.publish_late(late);
        assert!(cycle.unindexed.lock().unwrap().is_empty());
        crate::gc::deterministic_remark_clock_for_test();
        let (_, plan) = mark_closure::finish(&cycle, std::time::Instant::now()).unwrap();
        assert!(cycle.is_marked(late_root as usize));
        sweep::concurrent(plan);
        assert_eq!(
            willow_gc_allocated_bytes(),
            (2 * GC_HEADER_SIZE + 8 + GC_OLD_REGION_SIZE) as i64
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(2) };
        drop(collector);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn tlab_chunk_created_after_initial_stop_stays_black_through_sweep() {
        let _test = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let collector = cycle_wait::CollectorGuard::try_acquire().unwrap();
        let mut anchor = willow_alloc_typed(8, 0);
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut anchor) };
        let (prepared, _) = {
            let state = runtime().heap.lock().unwrap();
            RegionIndex::snapshot(&state)
        }
        .build(true);
        let mut cycle = ConcurrentCycle::with_index(
            EpochIndex::regions(prepared),
            IdSet::default(),
            IdMap::default(),
            2,
        );
        cycle.late_published = std::sync::atomic::AtomicBool::new(false);
        let cycle = Arc::new(cycle);
        // The initial stop retires every cursor and fixes the late boundary.
        let stopped_chunks = {
            let mut state = runtime().heap.lock().unwrap();
            retire_all_tlabs_unindexed_for_mark(&mut state);
            marking::set_concurrent_cycle(&mut state, Some(cycle.clone()));
            crate::runtime::current()
                .mark_phase()
                .store(1, Ordering::Release);
            state.tlab_chunks.len()
        };
        cycle.enqueue(anchor);
        // After resume, but before late publication, a fresh TLAB chunk takes
        // an uncolored allocation named only by a post-snapshot root.
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let mut young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 1, 8, 0) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut young) };
        let chunk_base = {
            let mut state = runtime().heap.lock().unwrap();
            assert_eq!(state.tlab_chunks.len(), stopped_chunks + 1);
            let base = state.tlab_chunks[stopped_chunks].base as usize;
            let late = cycle.objects.snapshot_late(&state, stopped_chunks);
            // A refill retires the chunk, so the concurrent sweep visits it.
            retire_tlab_locked(&mut state, tls.as_ptr() as usize);
            drop(state);
            cycle.publish_late(late);
            base
        };
        assert!(!cycle.objects.contains_extent(chunk_base));
        assert!(cycle.objects.retains_allocated(young as usize));
        crate::gc::deterministic_remark_clock_for_test();
        let (_, plan) = mark_closure::finish(&cycle, std::time::Instant::now()).unwrap();
        sweep::concurrent(plan);
        let object = HeapObject::from_payload(GcPayload::from_raw(young).unwrap());
        assert!(object.allocated(), "post-stop TLAB allocation was swept");
        assert_eq!(object.generation(), GC_GENERATION_YOUNG);
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(2) };
        drop(collector);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn late_extent_child_traced_before_late_publication_is_marked() {
        let _test = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let collector = cycle_wait::CollectorGuard::try_acquire().unwrap();
        let mut anchor = willow_alloc_typed(8, 1);
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut anchor) };
        let (prepared, _) = {
            let state = runtime().heap.lock().unwrap();
            RegionIndex::snapshot(&state)
        }
        .build(true);
        // Stored at phase zero without a barrier: reachable only through the
        // captured anchor and outside every captured extent.
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let child = unsafe { willow_gc_alloc_layout(0, 0, GC_OLD_REGION_SIZE as i64, 0) };
        // SAFETY: The GC allocator word-aligns this payload and the fixture reserves the accessed
        // words.
        unsafe {
            store_gc_reference(anchor as *mut *mut u8, child);
        }
        let mut cycle = ConcurrentCycle::with_index(
            EpochIndex::regions(prepared),
            IdSet::default(),
            IdMap::default(),
            2,
        );
        cycle.late_published = std::sync::atomic::AtomicBool::new(false);
        let cycle = Arc::new(cycle);
        let late = {
            let mut state = runtime().heap.lock().unwrap();
            marking::set_concurrent_cycle(&mut state, Some(cycle.clone()));
            crate::runtime::current()
                .mark_phase()
                .store(1, Ordering::Release);
            cycle.objects.snapshot_late(&state, state.tlab_chunks.len())
        };
        cycle.enqueue(anchor);
        // A mutator assist may trace the anchor before late publication.
        cycle.drain_checked(64);
        assert!(cycle.is_marked(anchor as usize));
        assert!(cycle.unindexed.lock().unwrap().contains(&(child as usize)));
        cycle.publish_late(late);
        assert!(cycle.unindexed.lock().unwrap().is_empty());
        crate::gc::deterministic_remark_clock_for_test();
        let (_, plan) = mark_closure::finish(&cycle, std::time::Instant::now()).unwrap();
        assert!(cycle.is_marked(child as usize));
        sweep::concurrent(plan);
        assert_eq!(
            willow_gc_allocated_bytes(),
            (2 * GC_HEADER_SIZE + 8 + GC_OLD_REGION_SIZE) as i64
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
        drop(collector);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn initial_completion_publishes_late_extents_without_rebuilding_prepared_pages() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        runtime().heap.lock().unwrap().threshold_bytes = usize::MAX;
        let first = willow_alloc(8);
        let mut index = RegionIndex::capture(&runtime().heap.lock().unwrap());
        let old_pages = index.pages.clone();
        let before = index.observation.page_visits;
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) };
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let late = unsafe { willow_gc_alloc_layout(0, 0, GC_OLD_REGION_SIZE as i64, 0) };
        let mut state = runtime().heap.lock().unwrap();
        retire_all_tlabs_unindexed(&mut state);
        index.complete_initial(&state);
        drop(state);
        assert_prepared_candidates_preserved(&index, &old_pages);
        // Dedicated late objects add no payload pages; only the new TLAB does.
        assert!(
            index.observation.page_visits - before <= GC_TLAB_CHUNK_SIZE / PAGE_BYTES + 1,
            "late publication rebuilt prepared pages: before={before}, after={}",
            index.observation.page_visits
        );
        let epoch = EpochIndex::regions(index);
        for pointer in [first, young, late] {
            assert!(
                epoch.claim(pointer as usize),
                "missing or already marked object {pointer:p}"
            );
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    fn assert_prepared_candidates_preserved(index: &RegionIndex, old: &IdMap<usize, [usize; 2]>) {
        for (&page, candidates) in old {
            for (slot, &id) in candidates.iter().enumerate() {
                // A late, disjoint extent may occupy the unused slot on a
                // shared boundary page. Only existing candidates are immutable.
                if id != usize::MAX {
                    assert_eq!(
                        index.pages[&page][slot], id,
                        "prepared page {page}, slot {slot}"
                    );
                }
            }
        }
    }

    #[test]
    fn late_publication_preserves_candidates_on_shared_boundary_pages() {
        for count in [1, 16, 64, 256] {
            let mut index = empty();
            let view = |base| {
                let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                    PAGE_BYTES / GC_REGION_MARK_GRANULE,
                ));
                starts.set(0);
                RegionView {
                    base,
                    capacity: PAGE_BYTES,
                    starts,
                    marks: Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                        PAGE_BYTES / GC_REGION_MARK_GRANULE,
                    )),
                }
            };
            for id in 0..count {
                let v = view(GC_REGION_MARK_GRANULE + id * PAGE_BYTES);
                index.add(v.base, v.capacity, &v.starts, &v.marks, false);
            }
            let old = index.pages.clone();
            let before = index.observation.page_visits;
            index.publish_late(LatePreparation {
                views: vec![(view(GC_REGION_MARK_GRANULE + count * PAGE_BYTES), false)],
                new_old_regions: 0,
                old_regions: count,
                old_objects: count,
                objects: count + 1,
            });
            // Reproduces the old equality assertion's failure deterministically.
            assert_ne!(index.pages[&count], old[&count]);
            assert_eq!(index.pages[&count], [count - 1, count]);
            assert_prepared_candidates_preserved(&index, &old);
            assert_eq!(index.observation.page_visits - before, 2);
            let epoch = EpochIndex::regions(index);
            for id in 0..=count {
                let address = GC_REGION_MARK_GRANULE + id * PAGE_BYTES + GC_HEADER_SIZE;
                assert!(epoch.claim(address), "extent {id} of {count}");
                assert!(!epoch.claim(address));
            }
            println!("late publication prepared={count} added_page_visits=2");
        }
    }

    fn empty() -> RegionIndex {
        RegionIndex {
            regions: Vec::new(),
            tlab_ids: Vec::new(),
            free_views: Vec::new(),
            last_id: 0,
            pages: IdMap::default(),
            large: IdMap::default(),
            objects: 0,
            old_regions: 0,
            old_objects: 0,
            observation: RegionObservation::default(),
            view_observation: ViewObservation::default(),
        }
    }

    #[test]
    fn prepared_epoch_reserves_bounded_capacity_without_insertion_growth() {
        for count in [0, 1, 16, 64] {
            for pages_per_region in [1, 16, 64] {
                for alignment in [0, GC_REGION_MARK_GRANULE] {
                    for large_capacity in [GC_OLD_REGION_SIZE, 1usize << 40] {
                        let capacity = pages_per_region * PAGE_BYTES;
                        let mut views = Vec::new();
                        for id in 0..count {
                            let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                                capacity / GC_REGION_MARK_GRANULE,
                            ));
                            starts.set(0);
                            views.push((
                                RegionView {
                                    base: PAGE_BYTES + alignment + id * capacity,
                                    capacity,
                                    starts,
                                    marks: Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                                        capacity / GC_REGION_MARK_GRANULE,
                                    )),
                                },
                                false,
                            ));
                        }
                        for id in 0..count {
                            let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(1));
                            starts.set(0);
                            views.push((
                                RegionView {
                                    base: (1usize << 32) + id * large_capacity,
                                    capacity: large_capacity,
                                    starts,
                                    marks: Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(1)),
                                },
                                true,
                            ));
                        }
                        let preparation = Preparation {
                            view_observation: ViewObservation::default(),
                            views,
                            old_regions: count,
                            old_objects: count,
                            objects: count * 2,
                        };
                        let requested_pages =
                            count * (pages_per_region + usize::from(alignment != 0));
                        let mut expected_pages: IdMap<usize, [usize; 2]> = IdMap::default();
                        expected_pages.reserve(requested_pages);
                        let mut expected_large: IdMap<usize, usize> = IdMap::default();
                        expected_large.reserve(count);
                        let (index, _) = preparation.build(true);
                        assert_eq!(index.pages.capacity(), expected_pages.capacity());
                        assert_eq!(index.large.capacity(), expected_large.capacity());
                        assert_eq!(index.large.len(), count);
                        assert_eq!(
                            index.pages.len(),
                            count * pages_per_region + usize::from(count != 0 && alignment != 0)
                        );
                        assert!(requested_pages <= 2 * index.pages.len());
                        assert_eq!(index.tlab_ids.len(), count);
                        let epoch = EpochIndex::regions(index);
                        for id in 0..count {
                            for base in [
                                PAGE_BYTES + alignment + id * capacity,
                                (1usize << 32) + id * large_capacity,
                            ] {
                                assert!(epoch.claim(base + GC_HEADER_SIZE));
                                assert!(!epoch.claim(base + GC_HEADER_SIZE));
                                assert!(
                                    !epoch.contains(base + GC_HEADER_SIZE + GC_REGION_MARK_GRANULE)
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn uniform_extent_requires_exact_captured_bounds_and_uniform_marks() {
        let mut index = empty();
        let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(512));
        let marks = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(512));
        starts.set(0);
        starts.set(64);
        starts.set(511);
        index.add(8192, 4096, &starts, &marks, false);
        let epoch = EpochIndex::regions(index);
        let reader = epoch.reader();
        assert_eq!(reader.uniform_extent(8192, 4096), Some(false));
        for (base, size) in [(0, 4096), (8192, 2048), (8200, 4096), (16384, 4096)] {
            assert_eq!(reader.uniform_extent(base, size), None);
        }
        marks.set(0);
        assert_eq!(reader.uniform_extent(8192, 4096), None);
        marks.set(64);
        marks.set(511);
        assert_eq!(reader.uniform_extent(8192, 4096), Some(true));
        marks.unset(64);
        assert_eq!(reader.uniform_extent(8192, 4096), None);
    }

    #[test]
    fn page_index_has_bounded_candidates_and_reuses_persistent_atomic_storage() {
        for count in [1, 16, 64, 256, 1024] {
            let mut index = empty();
            let mut maps = Vec::new();
            for id in 0..count {
                // Deliberately unaligned and adjacent: shared boundary pages
                // exercise both candidates, exact ends and zero-sized payloads.
                let base = 8 + id * GC_OLD_REGION_SIZE;
                let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                    GC_OLD_REGION_SIZE / GC_REGION_MARK_GRANULE,
                ));
                let marks = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                    GC_OLD_REGION_SIZE / GC_REGION_MARK_GRANULE,
                ));
                for offset in [0, GC_OLD_REGION_SIZE - GC_HEADER_SIZE] {
                    starts.set(offset / GC_REGION_MARK_GRANULE);
                    marks.set(offset / GC_REGION_MARK_GRANULE);
                }
                marks.clear();
                index.add(base, GC_OLD_REGION_SIZE, &starts, &marks, false);
                assert!(Arc::ptr_eq(
                    &index.regions[id].as_ref().unwrap().marks,
                    &marks
                ));
                assert!(Arc::ptr_eq(
                    &index.regions[id].as_ref().unwrap().starts,
                    &starts
                ));
                assert_eq!(marks.count(), 0, "new epoch resets persistent color");
                maps.push((base, starts, marks));
            }
            assert_eq!(
                index.pages.len(),
                count * (GC_OLD_REGION_SIZE / PAGE_BYTES) + 1
            );
            let epoch = Arc::new(EpochIndex::regions(index));
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let epoch = epoch.clone();
                    std::thread::spawn(crate::runtime::serving(move || {
                        (0..count)
                            .flat_map(|id| {
                                [
                                    8 + id * GC_OLD_REGION_SIZE + GC_HEADER_SIZE,
                                    8 + (id + 1) * GC_OLD_REGION_SIZE,
                                ]
                            })
                            .filter(|&address| epoch.claim(address))
                            .count()
                    }))
                })
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|w| w.join().unwrap())
                    .sum::<usize>(),
                2 * count
            );
            for (base, starts, marks) in maps {
                assert!(!epoch.contains(base));
                assert!(!epoch.contains(base + GC_HEADER_SIZE + 1));
                assert!(!epoch.contains(base + 64 + GC_HEADER_SIZE));
                // A black allocation publishes color before its object-start.
                marks.set(64 / GC_REGION_MARK_GRANULE);
                starts.set(64 / GC_REGION_MARK_GRANULE);
                assert!(epoch.contains(base + 64 + GC_HEADER_SIZE));
                assert!(!epoch.claim(base + 64 + GC_HEADER_SIZE));
                // Sweep rebuilds starts, but liveness uses stable mark bits.
                starts.clear();
                assert!(epoch.retains_allocated(base + GC_HEADER_SIZE));
                assert!(!epoch.retains_allocated(base + 128 + GC_HEADER_SIZE));
            }
            println!(
                "epoch regions={count} header_copies=0 pages={} max_candidates=2 claims={}",
                count * 64 + 1,
                2 * count
            );
        }
    }

    #[test]
    fn dedicated_large_epoch_metadata_is_independent_of_payload_size() {
        for capacity in [GC_OLD_REGION_SIZE, 1 << 24, 1usize << 40] {
            let mut index = empty();
            let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(1));
            let marks = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(1));
            starts.set(0);
            index.add(PAGE_BYTES, capacity, &starts, &marks, true);
            assert!(index.pages.is_empty());
            assert_eq!(index.large.len(), 1);
            let epoch = EpochIndex::regions(index);
            assert!(epoch.claim(PAGE_BYTES + GC_HEADER_SIZE));
            assert!(!epoch.claim(PAGE_BYTES + GC_HEADER_SIZE));
            assert!(!epoch.contains(PAGE_BYTES + GC_HEADER_SIZE + GC_REGION_MARK_GRANULE));
            assert_eq!(marks.count(), 1);
            println!("large_capacity={capacity} page_entries=0 exact_entries=1 mark_words=1");
        }
    }
    #[test]
    fn cached_epoch_region_bounds_and_query_counts() {
        for count in [1usize, 10, 100] {
            let mut index = empty();
            for i in 0..count {
                let starts = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                    PAGE_BYTES / GC_REGION_MARK_GRANULE,
                ));
                let marks = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                    PAGE_BYTES / GC_REGION_MARK_GRANULE,
                ));
                starts.set(0);
                starts.set(2);
                index.add((i + 1) * 2 * PAGE_BYTES, PAGE_BYTES, &starts, &marks, false);
            }
            let mut hint = None;
            index.observation.reset_lookups();
            for i in 0..count {
                let base = (i + 1) * 2 * PAGE_BYTES;
                for _ in 0..100 {
                    for bit in [0, 2] {
                        let address = base + bit * GC_REGION_MARK_GRANULE + GC_HEADER_SIZE;
                        let (view, found) = index.locate_cached(address, &mut hint).unwrap();
                        assert_eq!((view.base, found), (base, bit));
                    }
                }
            }
            assert_eq!(index.observation.lookups(), count);
            for initial in [None, Some(0), Some(usize::MAX)] {
                hint = initial;
                for address in [
                    0,
                    1,
                    2 * PAGE_BYTES + GC_HEADER_SIZE + 1,
                    3 * PAGE_BYTES + GC_HEADER_SIZE,
                ] {
                    assert!(index.locate_cached(address, &mut hint).is_none());
                }
            }
            for view in index.regions.iter().flatten() {
                view.starts.clear();
                view.marks.set(2);
            }
            let epoch = EpochIndex::regions(index);
            let reader = epoch.reader();
            hint = None;
            let EpochData::Regions(index) = &*reader.0 else {
                unreachable!()
            };
            index.observation.reset_lookups();
            for i in 0..count {
                let base = (i + 1) * 2 * PAGE_BYTES;
                for _ in 0..100 {
                    for bit in [0, 2] {
                        let address = base + bit * GC_REGION_MARK_GRANULE + GC_HEADER_SIZE;
                        assert_eq!(
                            reader.retains_allocated_cached(address, &mut hint),
                            bit == 2
                        );
                    }
                }
            }
            assert_eq!(index.observation.lookups(), count);
            // New extents are implicitly black, even after a cached old extent.
            assert!(reader.retains_allocated_cached(
                (count + 2) * 2 * PAGE_BYTES + GC_HEADER_SIZE,
                &mut hint,
            ));
            eprintln!("epoch references={} region_queries={count}", count * 200);
        }
    }
}
