//! Lazily materialized starts for an initialized TLAB prefix. Allocation only
//! publishes its cursor; refill/retirement and metadata queries share this scan.
use super::*;

#[derive(Default)]
pub(super) struct TlabStarts {
    prefix: Mutex<Prefix>,
    pub(super) scanned: crate::observation::Value<AtomicUsize>,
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
        while prefix.indexed < used {
            let offset = prefix.indexed;
            // SAFETY: the release-published cursor covers complete initialized
            // headers. Each immutable descriptor supplies the next boundary.
            let object = HeapObject::from_raw((base + offset) as *mut GcHeader)
                .expect("TLAB prefix has a non-null base");
            let size = object.size();
            assert!(
                size >= GC_HEADER_SIZE
                    && size <= used - offset
                    && size.is_multiple_of(GC_REGION_MARK_GRANULE),
                "corrupt initialized TLAB header"
            );
            // All writes to an active start map are serialized by this mutex.
            bits.set_stopped(offset / GC_REGION_MARK_GRANULE);
            prefix.indexed += size;
            self.scanned.observe(|count| {
                count.fetch_add(1, Ordering::Relaxed);
            });
        }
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
