//! Lazily materialized starts for an initialized TLAB prefix. Allocation only
//! publishes its cursor; refill/retirement and metadata queries share this scan.
use super::*;

#[derive(Default)]
pub(super) struct TlabStarts {
    prefix: Mutex<Prefix>,
    pub(super) scanned: crate::observation::Value<AtomicUsize>,
    descriptor_loads: crate::observation::Value<AtomicUsize>,
    header_reads: crate::observation::Value<AtomicUsize>,
    word_publications: crate::observation::Value<AtomicUsize>,
}

#[derive(Default)]
struct Prefix {
    owner: Option<usize>,
    indexed: usize,
}

impl TlabStarts {
    pub(super) fn new(owner: usize) -> Self {
        Self {
            prefix: Mutex::new(Prefix {
                owner: Some(owner),
                indexed: 0,
            }),
            scanned: crate::observation::Value::default(),
            descriptor_loads: crate::observation::Value::default(),
            header_reads: crate::observation::Value::default(),
            word_publications: crate::observation::Value::default(),
        }
    }

    /// The chunk's heap/root-extent lock protects backing storage. Retirement
    /// takes this same mutex before invalidating the owner address, so a reader
    /// cannot outlive its TLS. Only immutable descriptors below an acquire-read
    /// initialized cursor are read, never payload or mutable header flags.
    pub(super) fn sync(&self, base: usize, bits: &concurrent_bitmap::ConcurrentMarkBits) {
        let mut prefix = willow_abi::sync::recover_lock(self.prefix.lock());
        if let Some(owner) = prefix.owner {
            // SAFETY: retirement clears owner under this lock before TLS removal.
            let end = unsafe { tlab_state_at(owner) }
                .cursor
                .load(Ordering::Acquire);
            self.scan(&mut prefix, base, end, bits);
        }
    }

    pub(super) fn seal(&self, base: usize, bits: &concurrent_bitmap::ConcurrentMarkBits) {
        let mut prefix = willow_abi::sync::recover_lock(self.prefix.lock());
        if let Some(owner) = prefix.owner {
            // SAFETY: the retiring mutator's registered TLS is still live.
            let end = unsafe { tlab_state_at(owner) }
                .cursor
                .load(Ordering::Acquire);
            self.scan(&mut prefix, base, end, bits);
            prefix.owner = None;
        }
    }

    fn merge_word(&self, bits: &concurrent_bitmap::ConcurrentMarkBits, index: usize, word: u64) {
        bits.merge_word_stopped(index, word);
        self.word_publications.observe(|count| {
            count.fetch_add(1, Ordering::Relaxed);
        });
    }

    fn scan(
        &self,
        prefix: &mut Prefix,
        base: usize,
        end: usize,
        bits: &concurrent_bitmap::ConcurrentMarkBits,
    ) {
        // Installation registers the extent before publishing its first cursor.
        if end == 0 {
            return;
        }
        let used = end.checked_sub(base).expect("TLAB cursor precedes chunk");
        assert!(
            used <= GC_TLAB_CHUNK_SIZE && prefix.indexed <= used,
            "invalid TLAB initialized prefix"
        );
        // Reuse the last two immutable layouts. Allocation streams commonly
        // repeat a shape or alternate a container and its backing object. On a
        // hit the next boundary does not depend on another descriptor load.
        // This cache belongs to the scan, never to the allocation hot path.
        let mut layouts = [(0usize, 0usize); 2];
        let mut offset = prefix.indexed;
        let mut word_index = offset / (64 * GC_REGION_MARK_GRANULE);
        let mut word_bits = 0;
        let mut visited = 0;
        let mut matching_pairs = 0;
        let mut batch_layouts = [(0usize, 0usize); 2];
        let mut masks = [0u64; 8];
        let mut batch_pairs = 0;
        let mut batch_words = 0;
        let mut retry_at = 0;
        while offset < used {
            // A repeated pair eventually aligns with a bitmap word. Validate
            // the run one header at a time, using the cached stride instead
            // of a descriptor-size dependency. Each successful comparison
            // proves the next address is a header, never mutable payload.
            // Precomputed masks then publish the whole period by bitmap word.
            if matching_pairs >= 4
                && offset >= retry_at
                && offset.is_multiple_of(64 * GC_REGION_MARK_GRANULE)
            {
                if layouts != batch_layouts {
                    batch_layouts = layouts;
                    let stride = (layouts[0].1 + layouts[1].1) / GC_REGION_MARK_GRANULE;
                    let divisor = 1usize << stride.trailing_zeros().min(6);
                    batch_pairs = 64 / divisor;
                    batch_words = stride / divisor;
                    masks.fill(0);
                    if batch_words <= masks.len() {
                        for pair in 0..batch_pairs {
                            for bit in [
                                pair * stride,
                                pair * stride + layouts[0].1 / GC_REGION_MARK_GRANULE,
                            ] {
                                masks[bit / 64] |= 1u64 << (bit % 64);
                            }
                        }
                    }
                }
                let bytes = batch_words * 64 * GC_REGION_MARK_GRANULE;
                if batch_words <= masks.len() && bytes <= used - offset {
                    let mut at = offset;
                    let matches = (0..batch_pairs).all(|_| {
                        layouts.iter().all(|&(descriptor, size)| {
                            self.header_reads.observe(|count| {
                                count.fetch_add(1, Ordering::Relaxed);
                            });
                            // SAFETY: previous comparisons proved this boundary;
                            // the complete period is inside the acquired prefix.
                            let same = unsafe {
                                (*((base + at) as *const GcHeader)).descriptor == descriptor
                            };
                            at += size;
                            same
                        })
                    });
                    if matches {
                        if word_bits != 0 {
                            self.merge_word(bits, word_index, word_bits);
                        }
                        for (i, &mask) in masks[..batch_words].iter().enumerate() {
                            if mask != 0 {
                                self.merge_word(
                                    bits,
                                    offset / (64 * GC_REGION_MARK_GRANULE) + i,
                                    mask,
                                );
                            }
                        }
                        offset += bytes;
                        visited += batch_pairs * 2;
                        word_index = offset / (64 * GC_REGION_MARK_GRANULE);
                        word_bits = 0;
                        continue;
                    }
                    // Do not repeatedly probe overlapping mixed-layout runs.
                    retry_at = offset + bytes;
                    matching_pairs = 0;
                }
            }
            let mut matched = true;
            for layout in &mut layouts {
                if offset == used {
                    break;
                }
                // SAFETY: the release-published cursor covers complete initialized
                // headers. Each immutable descriptor supplies the next boundary.
                let header = (base + offset) as *const GcHeader;
                // SAFETY: active prefixes contain live, unforwarded headers. A
                // collection seals every prefix before changing header metadata.
                // Read only the immutable descriptor, not mutable header flags.
                self.header_reads.observe(|count| {
                    count.fetch_add(1, Ordering::Relaxed);
                });
                // SAFETY: the acquire-published prefix contains this complete,
                // immutable descriptor word; collection seals it before mutation.
                let descriptor = unsafe { (*header).descriptor };
                let size = if layout.0 == descriptor {
                    layout.1
                } else {
                    matched = false;
                    // SAFETY: the published header owns this immutable descriptor
                    // (or points to static generated data) until collection.
                    let size =
                        unsafe { (*(descriptor as *const willow_abi::GcLayoutDescriptor)).size }
                            as usize;
                    self.descriptor_loads.observe(|count| {
                        count.fetch_add(1, Ordering::Relaxed);
                    });
                    *layout = (descriptor, size);
                    size
                };
                assert!(
                    size >= GC_HEADER_SIZE
                        && size <= used - offset
                        && size.is_multiple_of(GC_REGION_MARK_GRANULE),
                    "corrupt initialized TLAB header"
                );
                let index = offset / GC_REGION_MARK_GRANULE;
                let next_word = index / 64;
                if next_word != word_index {
                    self.merge_word(bits, word_index, word_bits);
                    word_index = next_word;
                    word_bits = 0;
                }
                word_bits |= 1u64 << (index % 64);
                offset += size;
                visited += 1;
            }
            matching_pairs = if matched { matching_pairs + 1 } else { 0 };
        }
        if word_bits != 0 {
            self.merge_word(bits, word_index, word_bits);
        }
        prefix.indexed = offset;
        self.scanned.observe(|count| {
            count.fetch_add(visited, Ordering::Relaxed);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Same protocol as generated code, including zero-payload and mixed sizes.
    fn append(tls: &GcTlabState, size: usize) -> usize {
        let at = tls.cursor.load(Ordering::Relaxed);
        assert!(at + size <= tls.limit.load(Ordering::Relaxed));
        // SAFETY: this thread owns the reserved, aligned prefix through retirement.
        unsafe { initialize_generated_object_at_for_test(at as *mut u8, size, 0, 1, 0) }.unwrap();
        tls.cursor.store(at + size, Ordering::Release);
        at
    }

    #[test]
    fn batched_tlab_starts_scan_each_header_once() {
        let _guard = isolated_runtime();
        for count in [1, 16, 256, 2048] {
            let tls = tlab_state_for_test();
            // SAFETY: fixture owns stable TLS and requests an empty scalar object.
            let first = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 0, 0) };
            let base = first as usize - GC_HEADER_SIZE;
            let (starts, bits) = {
                let state = runtime().heap.lock().unwrap();
                let chunk = find_tlab_chunk(&state, first as usize).unwrap();
                (chunk.starts.clone(), chunk.mark_bitmap.bits.clone())
            };
            let mut offsets = vec![0];
            for i in 0..count {
                offsets.push(append(&tls, GC_HEADER_SIZE + (i % 3) * 8) - base);
            }
            assert_eq!(bits.count(), 1, "fast allocation must not update starts");
            assert_eq!(starts.scanned.load(Ordering::Relaxed), 0);
            for _ in 0..8 {
                starts.sync(base, &bits);
                assert_eq!(bits.count(), count + 1);
                assert_eq!(starts.scanned.load(Ordering::Relaxed), count + 1);
            }
            for offset in &offsets {
                assert!(bits.contains(offset / GC_REGION_MARK_GRANULE));
                assert!(!bits.contains(offset / GC_REGION_MARK_GRANULE + 1));
            }
            // Appending after an observation scans only the new suffix.
            append(&tls, GC_HEADER_SIZE + 8);
            assert_eq!(willow_gc_tlab_fast_allocations(), count as i64 + 1);
            assert_eq!(starts.scanned.load(Ordering::Relaxed), count + 2);
            drop(tls); // unregister seals the prefix before TLS storage expires
            starts.sync(base, &bits);
            assert_eq!(starts.scanned.load(Ordering::Relaxed), count + 2);
            assert_eq!(
                runtime().root_tlabs.generation(first as usize),
                Some(GC_GENERATION_YOUNG)
            );
            eprintln!(
                "allocations={} observations=10 header_visits={}",
                count + 2,
                starts.scanned.load(Ordering::Relaxed)
            );
            drop(starts);
            drop(bits);
            // SAFETY: all fixture allocations and external metadata views are dead.
            unsafe { reset_internal() };
        }
    }

    #[test]
    fn tlab_scan_layout_reuse_and_word_publication_scale() {
        let _guard = isolated_runtime();
        for count in [2, 32, 512, 2048] {
            for period in [1, 2, 3, 11] {
                let tls = tlab_state_for_test();
                // SAFETY: the fixture owns registered TLS until its drop.
                let first = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 0, 0) };
                let base = first as usize - GC_HEADER_SIZE;
                let (starts, bits) = {
                    let state = runtime().heap.lock().unwrap();
                    let chunk = find_tlab_chunk(&state, first as usize).unwrap();
                    (chunk.starts.clone(), chunk.mark_bitmap.bits.clone())
                };
                let mut offsets = vec![0];
                for i in 0..count {
                    let shape = if period == 11 {
                        if i % period == 10 { 2 } else { i % 2 }
                    } else {
                        i % period
                    };
                    offsets.push(append(&tls, GC_HEADER_SIZE + shape * 8) - base);
                }
                starts.sync(base, &bits);
                let loads = starts.descriptor_loads.load(Ordering::Relaxed);
                let words = starts.word_publications.load(Ordering::Relaxed);
                let reads = starts.header_reads.load(Ordering::Relaxed);
                assert!(reads <= 2 * (count + 1));
                let expected_words = offsets
                    .iter()
                    .map(|offset| offset / (64 * GC_REGION_MARK_GRANULE))
                    .collect::<std::collections::BTreeSet<_>>()
                    .len();
                assert_eq!(starts.scanned.load(Ordering::Relaxed), count + 1);
                assert_eq!(words, expected_words);
                assert!(loads <= if period <= 2 { 3 } else { count + 1 });
                assert_eq!(bits.count(), count + 1);
                for offset in offsets {
                    assert!(bits.contains(offset / GC_REGION_MARK_GRANULE));
                    assert!(!bits.contains(offset / GC_REGION_MARK_GRANULE + 1));
                }
                for _ in 0..8 {
                    starts.sync(base, &bits);
                }
                assert_eq!(starts.descriptor_loads.load(Ordering::Relaxed), loads);
                assert_eq!(starts.word_publications.load(Ordering::Relaxed), words);
                eprintln!(
                    "headers={} period={period} header_reads={reads} descriptor_loads={loads} bitmap_publications={words}",
                    count + 1
                );
                drop(tls);
                drop(starts);
                drop(bits);
                // SAFETY: all fixture pointers and metadata views are dead.
                unsafe { reset_internal() };
            }
        }
    }

    #[test]
    fn concurrent_tlab_prefix_observers_share_one_monotonic_scan() {
        let _guard = isolated_runtime();
        let tls = tlab_state_for_test();
        // SAFETY: fixture owns stable TLS and requests a scalar object.
        let first = unsafe { willow_gc_alloc_slow(tls.as_ptr(), 1, 0, 8, 0) };
        let base = first as usize - GC_HEADER_SIZE;
        let (starts, bits) = {
            let state = runtime().heap.lock().unwrap();
            let chunk = find_tlab_chunk(&state, first as usize).unwrap();
            (chunk.starts.clone(), chunk.mark_bitmap.bits.clone())
        };
        let done = std::sync::atomic::AtomicBool::new(false);
        let ready = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let (starts, bits, done, ready) = (&starts, &bits, &done, &ready);
                scope.spawn(move || {
                    ready.wait();
                    let mut prior = 0;
                    while !done.load(Ordering::Acquire) {
                        starts.sync(base, bits);
                        let current = bits.count();
                        assert!(current >= prior && current <= 1025);
                        prior = current;
                        std::thread::yield_now();
                    }
                    starts.sync(base, bits);
                    assert_eq!(bits.count(), 1025);
                });
            }
            ready.wait();
            for i in 0..1024 {
                append(&tls, GC_HEADER_SIZE + (i % 3) * 8);
            }
            done.store(true, Ordering::Release);
        });
        assert_eq!(starts.scanned.load(Ordering::Relaxed), 1025);
        drop(tls);
        starts.sync(base, &bits); // no dependency on the former TLS lifetime
        assert_eq!(starts.scanned.load(Ordering::Relaxed), 1025);
        drop(starts);
        drop(bits);
        // SAFETY: observers joined and no live payload remains.
        unsafe { reset_internal() };
    }
}
