//! Live TLAB extents for address-root generation checks without the heap mutex.
//! Writers hold the heap mutex, then this lock. Readers never acquire the heap
//! mutex while holding this lock. Removal precedes storage release/reuse.
use super::*;

// An allocation is exactly one index page long, but need not be page-aligned.
// Disjoint extents therefore contribute at most two candidates to each page.
type Candidates = [Option<(
    usize,
    Arc<concurrent_bitmap::ConcurrentMarkBits>,
    Arc<tlab_starts::TlabStarts>,
)>; 2];

#[derive(Default)]
pub(super) struct RootTlabs(
    std::sync::RwLock<IdMap<usize, Candidates>>,
    crate::observation::Value<std::sync::atomic::AtomicUsize>,
);

impl RootTlabs {
    pub(super) fn insert(&self, chunk: &BumpChunk) {
        assert_eq!(chunk.capacity, GC_TLAB_CHUNK_SIZE);
        self.insert_view(chunk.base as usize, &chunk.mark_bitmap.bits, &chunk.starts);
    }

    fn insert_view(
        &self,
        base: usize,
        bits: &Arc<concurrent_bitmap::ConcurrentMarkBits>,
        starts: &Arc<tlab_starts::TlabStarts>,
    ) {
        let mut pages = willow_abi::sync::recover_lock(self.0.write());
        for page in base / GC_TLAB_CHUNK_SIZE..=base.div_ceil(GC_TLAB_CHUNK_SIZE) {
            let candidates = pages.entry(page).or_default();
            let slot = candidates
                .iter_mut()
                .find(|slot| slot.is_none())
                .expect("disjoint fixed-size TLAB extents have at most two candidates");
            *slot = Some((base, bits.clone(), starts.clone()));
        }
    }

    pub(super) fn remove(&self, base: usize) {
        let mut pages = willow_abi::sync::recover_lock(self.0.write());
        for page in base / GC_TLAB_CHUNK_SIZE..=base.div_ceil(GC_TLAB_CHUNK_SIZE) {
            let candidates = pages.get_mut(&page).expect("registered TLAB extent");
            let slot = candidates
                .iter_mut()
                .find(|slot| slot.as_ref().is_some_and(|(start, _, _)| *start == base))
                .expect("registered TLAB candidate");
            *slot = None;
            if candidates.iter().all(Option::is_none) {
                pages.remove(&page);
            }
        }
    }

    pub(super) fn clear(&self) {
        *willow_abi::sync::recover_lock(self.0.write()) = IdMap::default();
    }

    pub(super) fn generation(&self, address: usize) -> Option<u8> {
        let header = address.checked_sub(GC_HEADER_SIZE)?;
        let pages = willow_abi::sync::recover_lock(self.0.read());
        for (base, starts, prefix) in pages.get(&(header / GC_TLAB_CHUNK_SIZE))?.iter().flatten() {
            self.1.observe(|visits| {
                visits.fetch_add(1, Ordering::Relaxed);
            });
            let Some(offset) = header.checked_sub(*base) else {
                continue;
            };
            if offset >= GC_TLAB_CHUNK_SIZE {
                continue;
            }
            prefix.sync(*base, starts);
            if !offset.is_multiple_of(GC_REGION_MARK_GRANULE)
                || !starts.contains(offset / GC_REGION_MARK_GRANULE)
            {
                return None;
            }
            // The initialized cursor publishes headers. The extent read
            // lock prevents backing storage release. Generation changes only
            // at a stop crossed by publication's no-safepoint interval.
            let object = HeapObject::from_raw(header as *mut GcHeader)
                .expect("validated extent and start bit identify a non-null TLAB header");
            return Some(object.generation());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_lookup_checks_at_most_two_candidates_with_fragmented_extents() {
        for count in [64, 256, 1024, 4096] {
            let index = RootTlabs::default();
            // Empty start maps prove membership queries never read synthetic
            // storage. Sharing these empty bits is confined to this test.
            let bits = Arc::new(concurrent_bitmap::ConcurrentMarkBits::new(
                GC_TLAB_CHUNK_SIZE / GC_REGION_MARK_GRANULE,
            ));
            for i in 1..=count {
                index.insert_view(
                    i * GC_TLAB_CHUNK_SIZE + 8,
                    &bits,
                    &Arc::new(tlab_starts::TlabStarts::default()),
                );
            }
            index.1.store(0, Ordering::Relaxed);
            for i in 1..=count {
                assert_eq!(
                    index.generation(i * GC_TLAB_CHUNK_SIZE + 8 + GC_HEADER_SIZE),
                    None
                );
                assert_eq!(
                    index.generation(i * GC_TLAB_CHUNK_SIZE + GC_HEADER_SIZE),
                    None
                );
            }
            let visits = index.1.load(Ordering::Relaxed);
            assert!(visits <= 4 * count);
            for i in (1..=count).step_by(2) {
                index.remove(i * GC_TLAB_CHUNK_SIZE + 8);
            }
            assert_eq!(index.0.read().unwrap().len(), count);
            eprintln!(
                "extents={count} queries={} candidate_visits={visits} live_after_removal={}",
                2 * count,
                count / 2
            );
        }
    }

    #[test]
    fn generation_index_tracks_active_retired_survivor_and_released_chunks() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let tls = tlab_state_for_test();
        // SAFETY: The fixture owns the stable TLAB through unregistration. The requested size
        // and tracing metadata describe the object initialized here.
        let young = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 0, 0, 8, 0) };
        assert_eq!(
            runtime().root_tlabs.generation(young as usize),
            Some(GC_GENERATION_YOUNG)
        );
        assert_eq!(runtime().root_tlabs.generation(young as usize + 1), None);
        assert_eq!(runtime().root_tlabs.generation(1), None);
        assert_eq!(runtime().root_tlabs.generation(usize::MAX), None);
        let old = willow_alloc_typed(8, 0);
        assert_eq!(runtime().root_tlabs.generation(old as usize), None);
        {
            let mut state = runtime().heap.lock().unwrap();
            retire_all_tlabs_unindexed(&mut state);
        }
        assert_eq!(
            runtime().root_tlabs.generation(young as usize),
            Some(GC_GENERATION_YOUNG)
        );
        let mut slot = young;
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut slot) };
        willow_gc_minor_collect();
        assert_ne!(slot, young, "minor collection copies the live root");
        assert_eq!(
            runtime().root_tlabs.generation(slot as usize),
            Some(GC_GENERATION_YOUNG)
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
        willow_gc_collect();
        assert_eq!(runtime().root_tlabs.generation(slot as usize), None);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        assert!(runtime().root_tlabs.0.read().unwrap().is_empty());
    }
}
