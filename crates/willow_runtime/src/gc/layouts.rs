//! Exact-key descriptor interning for runtime allocation paths. Generated
//! allocation sites instead reference immutable object-module data directly.
//!
//! Each runtime owns its registry, so independent runtimes never share
//! counts; releases consume the owned descriptor reference directly and never
//! depend on which runtime the releasing thread serves.
//!
//! Runtime allocation acquires a descriptor per object from many threads, so
//! the hit path takes only the shared lock and an atomic reference increment; a single mutex
//! here serialized every runtime allocation.
//! Entries whose count reaches zero stay interned until the map doubles past
//! its size after the previous purge, so hot shapes are not reinserted under
//! the exclusive lock after every sweep and the map stays O(peak live shapes).
//! Keys are four runtime-chosen words, so the folded-multiply hasher replaces
//! SipHash, which dominated runtime allocation CPU.
use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use willow_abi::GcLayoutDescriptor;

const MIN_PURGE_ENTRIES: usize = 1024;

/// One interned shape. The descriptor is the first field, so a header's
/// descriptor address is also its entry address. Releases need neither a key
/// lookup nor the releasing thread's runtime selection.
#[repr(C)]
struct Entry {
    descriptor: GcLayoutDescriptor,
    references: AtomicUsize,
}

/// Boxed entry keyed by its descriptor.
struct Interned(Box<Entry>);

impl PartialEq for Interned {
    fn eq(&self, other: &Self) -> bool {
        self.0.descriptor == other.0.descriptor
    }
}
impl Eq for Interned {}
impl std::hash::Hash for Interned {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.descriptor.hash(state);
    }
}
impl std::borrow::Borrow<GcLayoutDescriptor> for Interned {
    fn borrow(&self) -> &GcLayoutDescriptor {
        &self.0.descriptor
    }
}

struct Registry {
    entries: HashSet<Interned, BuildHasherDefault<super::minor::AddressHasher>>,
    purge_at: usize,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            entries: HashSet::default(),
            purge_at: MIN_PURGE_ENTRIES,
        }
    }
}

fn address_of(entry: &Entry) -> usize {
    (entry as *const Entry) as usize
}

/// SAFETY: `address` came from `acquire` and its reference is unreleased, so
/// the entry is not purged.
unsafe fn entry_at<'a>(address: usize) -> &'a Entry {
    // SAFETY: The descriptor registry retains the typed, aligned allocation while its address is
    // borrowed.
    unsafe { &*(address as *const Entry) }
}

impl Registry {
    /// Shared-lock hit path.
    fn acquire_existing(&self, layout: &GcLayoutDescriptor) -> Option<usize> {
        let entry = &self.entries.get(layout)?.0;
        entry
            .references
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("GC descriptor reference overflow");
        Some(address_of(entry))
    }

    fn acquire(&mut self, layout: GcLayoutDescriptor) -> usize {
        if let Some(address) = self.acquire_existing(&layout) {
            return address;
        }
        if self.entries.len() >= self.purge_at {
            // The exclusive lock excludes acquisition/reinterning. Owned releases may
            // run concurrently, but a zero count cannot be resurrected while we purge.
            // Amortized O(1).
            self.entries
                .retain(|entry| entry.0.references.load(Ordering::Acquire) != 0);
            self.purge_at = MIN_PURGE_ENTRIES.max(self.entries.len() * 2);
        }
        let entry = Box::new(Entry {
            descriptor: layout,
            references: AtomicUsize::new(1),
        });
        let address = address_of(&entry);
        self.entries.insert(Interned(entry));
        address
    }

    #[cfg(test)]
    fn live_entries(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.0.references.load(Ordering::Relaxed) != 0)
            .count()
    }
}

/// A runtime's descriptor registry.
#[derive(Default)]
pub(super) struct Layouts(RwLock<Registry>);

/// The registry interning this thread's runtime allocations: the serving
/// runtime's, so independent runtimes never share counts.
fn registry() -> &'static RwLock<Registry> {
    &crate::runtime::current().gc.layouts.0
}

pub(super) fn acquire(layout: GcLayoutDescriptor) -> usize {
    let owner = registry();
    if let Some(address) = willow_abi::sync::recover_lock(owner.read()).acquire_existing(&layout) {
        return address;
    }
    willow_abi::sync::recover_lock(owner.write()).acquire(layout)
}

const BATCH_REFERENCES: usize = 64;
const CACHE_ENTRIES: usize = 8;

struct Batch {
    layout: GcLayoutDescriptor,
    owner: &'static RwLock<Registry>,
    address: usize,
    remaining: usize,
}

impl Drop for Batch {
    fn drop(&mut self) {
        if self.remaining != 0 {
            // SAFETY: Positive owned references prevent purge through this update.
            // No entry access follows it: the last release may permit immediate purge.
            unsafe { entry_at(self.address) }
                .references
                .fetch_update(Ordering::Release, Ordering::Relaxed, |n| {
                    n.checked_sub(self.remaining)
                })
                .expect("GC descriptor batch reference underflow");
        }
    }
}

#[derive(Default)]
pub(super) struct DescriptorCache {
    entries: [Option<Batch>; CACHE_ENTRIES],
    next: usize,
    #[cfg(test)]
    acquisitions: usize,
}

impl DescriptorCache {
    pub(super) fn acquire(&mut self, layout: GcLayoutDescriptor) -> usize {
        self.acquire_in(registry(), layout)
    }

    fn acquire_in(
        &mut self,
        owner: &'static RwLock<Registry>,
        layout: GcLayoutDescriptor,
    ) -> usize {
        let slot = self.entries.iter().position(|entry| {
            entry
                .as_ref()
                .is_some_and(|batch| std::ptr::eq(batch.owner, owner) && batch.layout == layout)
        });
        if let Some(slot) = slot {
            let batch = self.entries[slot]
                .as_mut()
                .expect("matching descriptor cache slot is populated");
            if batch.remaining != 0 {
                batch.remaining -= 1;
                return batch.address;
            }
        }
        // Empty entries never use their stale address. Resolve the full key again.
        let address = {
            let guard = willow_abi::sync::recover_lock(owner.read());
            if let Some(address) = guard.acquire_existing(&layout) {
                reserve_batch_tail(address);
                address
            } else {
                drop(guard);
                let mut guard = willow_abi::sync::recover_lock(owner.write());
                let address = guard.acquire(layout);
                reserve_batch_tail(address);
                address
            }
        };
        #[cfg(test)]
        {
            self.acquisitions += 1;
        }
        let slot = slot.unwrap_or_else(|| {
            let slot = self.next;
            self.next = (self.next + 1) % CACHE_ENTRIES;
            slot
        });
        self.entries[slot] = Some(Batch {
            layout,
            owner,
            address,
            remaining: BATCH_REFERENCES - 1,
        });
        address
    }
}

fn reserve_batch_tail(address: usize) {
    // SAFETY: The caller holds a newly acquired reference and the registry guard.
    unsafe { entry_at(address) }
        .references
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(BATCH_REFERENCES - 1)
        })
        .expect("GC descriptor batch reference overflow");
}

/// Consume exactly one owned reference. Positive ownership prevents purge until
/// the decrement; no entry access may follow the last release.
pub(super) fn release(address: usize) {
    // SAFETY: The caller transfers one unreleased header/cache reference. Purge
    // observes the Release decrement with Acquire, and no entry borrow escapes it.
    unsafe { entry_at(address) }
        .references
        .fetch_update(Ordering::Release, Ordering::Relaxed, |n| n.checked_sub(1))
        .expect("GC descriptor reference underflow");
}

#[cfg(test)]
pub(super) fn with_exclusive_registry(action: impl FnOnce()) {
    let _guard = registry()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    action();
}

#[cfg(test)]
pub(super) fn references(key: GcLayoutDescriptor) -> usize {
    registry()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries
        .get(&key)
        .map_or(0, |entry| entry.0.references.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_batch_registry_identity_and_concurrent_purge() {
        let first: &'static RwLock<Registry> = Box::leak(Box::default());
        let second: &'static RwLock<Registry> = Box::leak(Box::default());
        let key = GcLayoutDescriptor {
            type_id: 3,
            layout_id: 9,
            gc_ref_mask: 1,
            size: 64,
        };
        let mut cache = DescriptorCache::default();
        let a = cache.acquire_in(first, key);
        let b = cache.acquire_in(second, key);
        assert_ne!(a, b);
        release(a);
        release(b);
        drop(cache);
        for owner in [first, second] {
            assert_eq!(owner.read().unwrap().live_entries(), 0);
        }
        for _ in 0..64 {
            let mut cache = DescriptorCache::default();
            let address = cache.acquire_in(first, key);
            release(address);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let start = &start;
                let dropper = scope.spawn(move || {
                    start.wait();
                    drop(cache);
                });
                start.wait();
                first
                    .write()
                    .unwrap()
                    .entries
                    .retain(|e| e.0.references.load(Ordering::Acquire) != 0);
                dropper.join().unwrap();
            });
            first
                .write()
                .unwrap()
                .entries
                .retain(|e| e.0.references.load(Ordering::Acquire) != 0);
            assert!(first.read().unwrap().entries.is_empty());
        }
    }

    #[test]
    fn descriptor_batches_bound_counts_and_release_evicted_shapes() {
        for shapes in [1usize, 8, 9, 16] {
            for count in [0usize, 1, 63, 64, 65, 128] {
                let owner: &'static RwLock<Registry> = Box::leak(Box::default());
                let mut cache = DescriptorCache::default();
                for index in 0..count {
                    let key = GcLayoutDescriptor {
                        type_id: (index % shapes) as u64,
                        layout_id: 2,
                        gc_ref_mask: 0,
                        size: 64,
                    };
                    let address = cache.acquire_in(owner, key);
                    release(address);
                }
                if shapes == 1 {
                    assert_eq!(cache.acquisitions, count.div_ceil(BATCH_REFERENCES));
                }
                let retained: usize = owner
                    .read()
                    .unwrap()
                    .entries
                    .iter()
                    .map(|e| e.0.references.load(Ordering::Acquire))
                    .sum();
                assert!(retained <= CACHE_ENTRIES * BATCH_REFERENCES);
                drop(cache);
                assert_eq!(owner.read().unwrap().live_entries(), 0);
            }
        }
    }

    #[test]
    fn descriptor_batch_drop_completes_under_exclusive_registry_lock() {
        let owner: &'static RwLock<Registry> = Box::leak(Box::default());
        let key = GcLayoutDescriptor {
            type_id: 0,
            layout_id: 0,
            gc_ref_mask: 0,
            size: 64,
        };
        let mut cache = DescriptorCache::default();
        let address = cache.acquire_in(owner, key);
        release(address);
        let guard = owner.write().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            drop(cache);
            sent.send(()).unwrap();
        });
        let result = received.recv_timeout(std::time::Duration::from_secs(10));
        drop(guard);
        worker.join().unwrap();
        result.expect("batch destruction must not wait for registry lock");
        assert_eq!(owner.read().unwrap().live_entries(), 0);
    }

    #[test]
    fn exhausted_descriptor_batch_reacquires_after_purge() {
        let owner: &'static RwLock<Registry> = Box::leak(Box::default());
        let key = GcLayoutDescriptor {
            type_id: 0,
            layout_id: 0,
            gc_ref_mask: 0,
            size: 64,
        };
        let mut cache = DescriptorCache::default();
        for _ in 0..BATCH_REFERENCES {
            let address = cache.acquire_in(owner, key);
            release(address);
        }
        owner
            .write()
            .unwrap()
            .entries
            .retain(|e| e.0.references.load(Ordering::Acquire) != 0);
        let address = cache.acquire_in(owner, key);
        release(address);
        drop(cache);
        assert_eq!(owner.read().unwrap().live_entries(), 0);
    }

    #[test]
    fn owned_descriptor_release_progresses_under_writer_and_isolates_owners() {
        for owners in [1, 4, 16] {
            for count in [1, 64, 256] {
                let shape = GcLayoutDescriptor {
                    type_id: 7,
                    layout_id: 1,
                    gc_ref_mask: 0,
                    size: 64,
                };
                let registries: Vec<&'static RwLock<Registry>> = (0..owners)
                    .map(|_| &*Box::leak(Box::new(RwLock::new(Registry::default()))))
                    .collect();
                let mut addresses = Vec::new();
                for owner in &registries {
                    let mut writer = owner.write().unwrap();
                    let address = writer.acquire(shape);
                    for _ in 1..count {
                        assert_eq!(writer.acquire(shape), address);
                    }
                    addresses.push(address);
                }
                for (index, owner) in registries.iter().enumerate() {
                    #[expect(
                        clippy::readonly_write_lock,
                        reason = "exercise release while registry acquisition and purge are exclusively blocked"
                    )]
                    let writer = owner.write().unwrap();
                    for remaining in (0..count).rev() {
                        release(addresses[index]);
                        assert_eq!(
                            writer
                                .entries
                                .get(&shape)
                                .unwrap()
                                .0
                                .references
                                .load(Ordering::Acquire),
                            remaining
                        );
                    }
                    assert_eq!(writer.live_entries(), 0);
                    for later in &registries[index + 1..] {
                        assert_eq!(
                            later
                                .read()
                                .unwrap()
                                .entries
                                .get(&shape)
                                .unwrap()
                                .0
                                .references
                                .load(Ordering::Acquire),
                            count
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn owned_descriptor_final_release_races_purge_and_reintern() {
        use std::sync::{Arc, Barrier};
        for peers in [1, 4, 16] {
            let owner: &'static RwLock<Registry> = Box::leak(Box::default());
            let barrier = Arc::new(Barrier::new(peers + 1));
            std::thread::scope(|scope| {
                for peer in 0..peers {
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        for wave in 0..64 {
                            let shape = GcLayoutDescriptor {
                                type_id: if wave % 2 == 0 { peer as u64 } else { 0 },
                                layout_id: wave % 4,
                                gc_ref_mask: 0,
                                size: 64,
                            };
                            let address = owner.write().unwrap().acquire(shape);
                            barrier.wait();
                            release(address);
                            barrier.wait();
                            barrier.wait();
                        }
                    });
                }
                for _ in 0..64 {
                    barrier.wait();
                    owner
                        .write()
                        .unwrap()
                        .entries
                        .retain(|e| e.0.references.load(Ordering::Acquire) != 0);
                    barrier.wait();
                    let mut writer = owner.write().unwrap();
                    assert_eq!(writer.live_entries(), 0);
                    writer
                        .entries
                        .retain(|e| e.0.references.load(Ordering::Acquire) != 0);
                    assert!(writer.entries.is_empty());
                    drop(writer);
                    barrier.wait();
                }
            });
        }
    }

    #[test]
    fn poisoned_descriptor_registry_preserves_interning_and_nonblocking_release() {
        let _runtime = crate::gc::isolated_runtime();
        let shape = GcLayoutDescriptor {
            type_id: 7,
            layout_id: 1,
            gc_ref_mask: 0,
            size: 64,
        };
        // Isolated runtimes are pooled and may retain unrelated live shapes.
        let baseline = registry()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_entries();
        let initial_references = references(shape);
        let first = acquire(shape);
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = registry()
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                panic!("injected descriptor registry poison");
            })
            .is_err()
        );
        assert!(registry().is_poisoned());
        assert_eq!(acquire(shape), first);
        assert_eq!(references(shape), initial_references + 2);
        let second = acquire(GcLayoutDescriptor { size: 128, ..shape });
        assert_ne!(first, second);
        release(first);
        release(first);
        release(second);
        assert_eq!(
            registry()
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_entries(),
            baseline
        );
        assert_eq!(references(shape), initial_references);
        let owned = acquire(shape);
        with_exclusive_registry(|| release(owned));
        assert_eq!(references(shape), initial_references);
    }

    #[test]
    fn descriptor_size_does_not_truncate_large_allocations() {
        let owner: &'static RwLock<Registry> = Box::leak(Box::default());
        let mut registry = owner.write().unwrap();
        let key = GcLayoutDescriptor {
            type_id: 0,
            layout_id: 0,
            gc_ref_mask: 0,
            size: u64::from(u32::MAX) + 1,
        };
        let address = registry.acquire(key);
        // SAFETY: The descriptor registry retains the typed, aligned allocation while its address
        // is borrowed.
        assert_eq!(unsafe { *(address as *const GcLayoutDescriptor) }, key);
        release(address);
        assert_eq!(registry.live_entries(), 0);
    }

    #[test]
    fn descriptors_share_exact_shapes_and_release_unique_sizes() {
        for n in [1, 16, 256, 4096] {
            let owner: &'static RwLock<Registry> = Box::leak(Box::default());
            let mut registry = owner.write().unwrap();
            let mut addresses = Vec::new();
            for size in 1..=n {
                // Equal fingerprints must not merge distinct allocation sizes.
                let layout = GcLayoutDescriptor {
                    type_id: 7,
                    layout_id: 1,
                    gc_ref_mask: 2,
                    size,
                };
                let first = registry.acquire(layout);
                assert_eq!(first, registry.acquire(layout));
                addresses.push(first);
            }
            assert_eq!(registry.entries.len(), n as usize);
            for address in addresses {
                release(address);
                assert_eq!(
                    // SAFETY: The descriptor registry retains the typed, aligned allocation while
                    // its address is borrowed.
                    unsafe { (*(address as *const GcLayoutDescriptor)).type_id },
                    7
                );
                release(address);
            }
            assert_eq!(registry.live_entries(), 0);
            println!(
                "shapes={n} acquisitions={} releases={} remaining=0",
                n * 2,
                n * 2
            );
        }
    }

    #[test]
    fn released_shapes_stay_interned_until_the_map_doubles() {
        let shape = |size| GcLayoutDescriptor {
            type_id: 3,
            layout_id: 4,
            gc_ref_mask: 0,
            size,
        };
        let owner: &'static RwLock<Registry> = Box::leak(Box::default());
        let mut registry = owner.write().unwrap();
        // A hot shape released to zero and reacquired keeps its entry.
        let hot = registry.acquire(shape(1));
        release(hot);
        assert_eq!(registry.acquire(shape(1)), hot);
        release(hot);
        for size in 2..=MIN_PURGE_ENTRIES as u64 {
            let address = registry.acquire(shape(size));
            release(address);
        }
        assert_eq!(registry.entries.len(), MIN_PURGE_ENTRIES);
        // The next insertion purges every zero-count entry once.
        let live = registry.acquire(shape(0));
        assert_eq!(registry.entries.len(), 1);
        assert_eq!(registry.live_entries(), 1);
        assert_eq!(registry.purge_at, MIN_PURGE_ENTRIES);
        release(live);
    }
}
