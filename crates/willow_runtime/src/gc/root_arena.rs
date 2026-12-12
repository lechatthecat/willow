use super::*;

/// Stable mutable GC-reference slot, alone or in a [`GcRootArena`] chunk.
///
/// The collector receives the address of `value` and may rewrite it when a
/// young object moves. `Arc` ownership makes that address independent of arena
/// vector growth and keeps it alive after a logical root is released.
pub(super) struct GcRootCell(std::sync::atomic::AtomicPtr<u8>);

impl GcRootCell {
    /// Log before publishing the replacement. A failed CAS only retains an
    /// extra snapshot edge; retrying logs the actual value we next overwrite.
    /// This preserves atomic replacement when handles are shared by readers
    /// and writers, without exposing an unlogged deletion to the marker.
    fn replace(&self, value: *mut u8, mut before_store: impl FnMut(*mut u8)) {
        let mut old = self.0.load(Ordering::Acquire);
        loop {
            before_store(old);
            match self
                .0
                .compare_exchange_weak(old, value, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(actual) => old = actual,
            }
        }
    }
}

// Atomic publication permits concurrent marking; the Arc allocation keeps
// slot addresses stable until owner finalization. Relocation writes stay STW.

/// One stable mutable reference slot. A scoped handle unregisters and frees
/// its cell on Drop. An arena handle nulls its cell on Drop; the arena retains
/// the physical slot until owner finalization, preserving trace-slot lifetimes.
#[must_use = "retain the handle while its GC reference must remain rooted"]
pub(crate) struct GcRootHandle {
    cell: CellOwner,
    owner: Option<Arc<crate::runtime::Runtime>>,
}

enum CellOwner {
    /// Listed in the runtime root registry until the handle drops.
    Registered(Arc<GcRootCell>),
    /// Traced through its arena, which also keeps the chunk.
    Arena { chunk: Arc<ArenaChunk>, slot: u8 },
}

impl CellOwner {
    fn cell(&self) -> &GcRootCell {
        match self {
            Self::Registered(cell) => cell,
            Self::Arena { chunk, slot } => &chunk[*slot as usize],
        }
    }
}

impl GcRootHandle {
    /// A scoped native root, using the same stable cell as arena-owned roots.
    /// This operation does not safepoint. Reload after every GC point.
    pub(crate) fn new(value: *mut u8) -> Self {
        let cell = Arc::new(GcRootCell(std::sync::atomic::AtomicPtr::new(value)));
        // SAFETY: The handle owns the initialized Arc-backed atomic slot until registration
        // is removed in Drop.
        unsafe { willow_gc_add_runtime_root_slot(cell.0.as_ptr()) };
        Self {
            cell: CellOwner::Registered(cell),
            owner: None,
        }
    }

    #[cfg(test)]
    /// A private root keeps its owning heap alive until the slot is removed.
    /// The registry retains only the slot address, so this does not form a cycle.
    ///
    /// Such a root is held outside any task's stack (by a thread that need
    /// not run this runtime's tasks), so its value is published first.
    pub(crate) fn new_in(owner: Arc<crate::runtime::Runtime>, value: *mut u8) -> Self {
        super::publish::publish_in(&owner, value, super::PublicationPoint::RuntimeRoot, false);
        let cell = Arc::new(GcRootCell(std::sync::atomic::AtomicPtr::new(value)));
        // SAFETY: The handle owns the initialized Arc-backed atomic slot until registration
        // is removed in Drop.
        unsafe { root::add_runtime_root_slot_in(&owner, cell.0.as_ptr()) };
        Self {
            cell: CellOwner::Registered(cell),
            owner: Some(owner),
        }
    }

    fn owner(&self) -> &crate::runtime::Runtime {
        self.owner
            .as_deref()
            .unwrap_or_else(|| crate::runtime::current())
    }

    fn slot(&self) -> *mut *mut u8 {
        self.cell.cell().0.as_ptr()
    }

    pub(crate) fn load(&self) -> *mut u8 {
        // SAFETY: see `GcRootCell`'s synchronization contract.
        self.cell.cell().0.load(Ordering::Acquire)
    }

    pub(crate) fn store(&self, value: *mut u8) {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        if let Some(owner) = self.owner.as_deref() {
            super::publish::publish_in(owner, value, super::PublicationPoint::RuntimeRoot, false);
        }
        self.cell.cell().replace(value, |old| {
            // SAFETY: The cell supplies its previous and incoming references without
            // asserting either header proof.
            unsafe {
                barrier::write_barrier_in(
                    self.owner(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    old,
                    value,
                    GcStoreDestination::GlobalStatic as i64,
                )
            };
        });
    }

    pub(crate) fn release(&self) {
        // SAFETY: see `GcRootCell`'s synchronization contract. Null is the GC
        // root protocol's explicit inactive-slot value.
        self.store(std::ptr::null_mut());
    }
}

impl Drop for GcRootHandle {
    fn drop(&mut self) {
        self.release();
        if matches!(self.cell, CellOwner::Registered(_)) {
            // SAFETY: The handle owns the initialized Arc-backed atomic slot until
            // registration is removed in Drop.
            unsafe { root::remove_runtime_root_slot_in(self.owner(), self.slot()) };
        }
    }
}

/// A scoped address loan. Unlike a relocatable handle, the leased object must
/// remain at its current address until Drop, including through park or unwind.
/// T records the kind of loan; the lease owns its root and cannot be cloned.
pub(crate) struct PinLease<T> {
    root: GcRootHandle,
    kind: std::marker::PhantomData<T>,
}

pub(crate) enum ForeignReference {}
pub(crate) enum InteriorPointer {}

impl PinLease<InteriorPointer> {
    /// Retain the containing allocation when a native byte slice borrows GC
    /// storage. Native addresses need no lease. Uses the existing region index;
    /// only an unindexed TLAB header prefix needs a bounded bitmap scan.
    pub(crate) fn for_address(address: *const u8) -> Option<Self> {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let owner = {
            let state = willow_abi::sync::recover_lock(runtime().heap.lock());
            find_old_region_object(&state, address as usize, true)
                .or_else(|| {
                    find_tlab_chunk(&state, address as usize).and_then(|chunk| {
                        if chunk.owner_state.is_none() {
                            return object_in_retired_chunk(chunk, address as usize, true);
                        }
                        let relative =
                            (address as usize).checked_sub(chunk.base as usize + GC_HEADER_SIZE)?;
                        chunk
                            .starts
                            .sync(chunk.base as usize, &chunk.mark_bitmap.bits);
                        let offset = chunk.mark_bitmap.last_start_in(0, relative)?;
                        // The caller borrows an already published allocation;
                        // start bits only select headers at/before that address.
                        let object =
                            // SAFETY: Allocation metadata identifies a header-aligned object start
                            // within this live region or chunk.
                            HeapObject::from_raw(unsafe { chunk.base.add(offset) }.cast())?;
                        (object.allocated()
                            && address as usize >= object.payload().as_ptr() as usize
                            && (address as usize) < object.as_ptr() as usize + object.size())
                        .then_some(object)
                    })
                })
                .map(|object| object.payload().as_ptr())
        };
        owner.map(Self::lease)
    }
}

impl PinLease<ForeignReference> {
    /// Lend `value` to native code (a Rust bridge call). Native code may read
    /// it (and what it references) from any thread until Drop, so it is
    /// published first, and the loan roots it where it lies.
    pub(crate) fn new(value: *mut u8) -> Self {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        super::publish::publish_in(
            crate::runtime::current(),
            value,
            super::PublicationPoint::NativeBoundary,
            false,
        );
        Self::lease(value)
    }
}

impl<T> PinLease<T> {
    /// Root `value` at its current address until Drop. An interior loan
    /// (`for_address`) is the runtime's own synchronous copy out of borrowed
    /// storage on this task's thread: no other task can reach the object
    /// through it, so it pins rather than publishes.
    fn lease(value: *mut u8) -> Self {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let root = GcRootHandle::new(value);
        runtime().pin_lease_slots.add(root.slot().cast());
        Self {
            root,
            kind: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn load(&self) -> *mut u8 {
        self.root.load()
    }
}

impl<T> Drop for PinLease<T> {
    fn drop(&mut self) {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        self.root
            .owner()
            .gc
            .pin_lease_slots
            .remove(self.root.slot().cast());
        // The handle's Drop performs the deletion barrier and unregisters.
    }
}

/// Stable arena for runtime-owned GC root slots.
///
/// Slots are retained until the arena itself is dropped, so a collector that
/// obtained an address from a trace callback never observes freed Rust heap
/// storage. Logical release nulls the slot immediately and task metadata may be
/// reclaimed; physical slot reclamation is synchronized with owner finalization.
pub(crate) struct GcRootArena {
    cells: Mutex<ArenaCells>,
}

/// Each spawned scope member takes one slot, so slots are allocated in chunks
/// rather than one heap allocation per member.
const ARENA_CHUNK_SLOTS: usize = 8;
type ArenaChunk = [GcRootCell; ARENA_CHUNK_SLOTS];

#[derive(Default)]
struct ArenaCells {
    chunks: Vec<Arc<ArenaChunk>>,
    /// Slots handed out; only the last chunk may have unused slots.
    len: usize,
}

impl ArenaCells {
    fn cell(&self, index: usize) -> &GcRootCell {
        &self.chunks[index / ARENA_CHUNK_SLOTS][index % ARENA_CHUNK_SLOTS]
    }
}

impl Default for GcRootArena {
    fn default() -> Self {
        let cells = Mutex::new(ArenaCells::default());
        // Some platforms lazily allocate native mutex storage on first use,
        // including try_lock(). Pay that cost before publishing the arena so
        // even its first, empty snapshot remains allocation-free.
        drop(willow_abi::sync::recover_lock(cells.lock()));
        Self { cells }
    }
}

impl GcRootArena {
    /// # Safety
    /// A non-null owner and value must be current, live GC payload starts with headers in this
    /// runtime. The arena registers the incoming reference for tracing.
    pub(crate) unsafe fn insert(&self, owner: *mut u8, value: *mut u8) -> GcRootHandle {
        if owner.is_null() {
            // SAFETY: The cell supplies its previous and incoming references without
            // asserting either header proof.
            unsafe {
                willow_gc_write_barrier(
                    owner,
                    std::ptr::null_mut(),
                    value,
                    GcStoreDestination::ContainerInternal as i64,
                )
            };
        } else {
            // Owners are object payload starts and so are their values, which
            // lets an old value skip the heap lock while marking is inactive.
            // SAFETY: The arena caller supplies the managed owner and its incoming managed
            // reference for the new cell.
            unsafe {
                write_barrier_object_owner(
                    owner,
                    std::ptr::null_mut(),
                    value,
                    GcStoreDestination::ContainerInternal as i64,
                )
            };
        }
        let mut cells = willow_abi::sync::recover_lock(self.cells.lock());
        let slot = cells.len % ARENA_CHUNK_SLOTS;
        if slot == 0 {
            cells.chunks.push(Arc::new(std::array::from_fn(|_| {
                GcRootCell(std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()))
            })));
        }
        let chunk = Arc::clone(cells.chunks.last().expect("chunk was just ensured"));
        chunk[slot].0.store(value, Ordering::Release);
        cells.len += 1;
        GcRootHandle {
            owner: None,
            cell: CellOwner::Arena {
                chunk,
                slot: slot as u8,
            },
        }
    }

    pub(crate) fn trace_slots(&self, slots: &mut Vec<*mut *mut u8>) {
        let cells = willow_abi::sync::recover_lock(self.cells.lock());
        slots.extend((0..cells.len).map(|index| cells.cell(index).0.as_ptr()));
    }

    /// Copy a bounded prefix of stable cells without waiting on an arena writer.
    /// `bound` fixes the initial extent; insertions publish new edges separately.
    pub(crate) fn snapshot_slice(
        &self,
        cursor: usize,
        limit: usize,
        bound: usize,
        children: &mut Vec<*mut u8>,
    ) -> Option<(usize, usize)> {
        let cells = match self.cells.try_lock() {
            Ok(cells) => cells,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(error)) => {
                willow_abi::sync::recover_lock(Err(error))
            }
        };
        let bound = bound.min(cells.len);
        let end = cursor.saturating_add(limit).min(bound);
        children.extend(
            (cursor.min(bound)..end).map(|index| cells.cell(index).0.load(Ordering::Acquire)),
        );
        Some((end, bound))
    }

    #[cfg(test)]
    pub(crate) fn slot_count(&self) -> usize {
        self.cells
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len
    }
}

/// Publish an edge stored outside GC-managed storage. Does not safepoint.
pub(crate) fn publish_native_reference(value: *mut u8) {
    if let Some(cycle) = willow_abi::sync::recover_lock(runtime().heap.lock())
        .concurrent_cycle
        .as_ref()
    {
        cycle.enqueue(value);
    }
}

/// Callback roots have a fixed runtime owner and can be released by unattached
/// threads. Keep this cold ownership path separate from scoped mutator roots.
pub(crate) struct CallbackRoot {
    cell: Box<GcRootCell>,
    owner: &'static crate::runtime::Runtime,
}

pub(crate) fn callback_mutator_registered() -> bool {
    safepoint::current_thread_is_registered()
}

impl CallbackRoot {
    pub(crate) fn new(value: *mut u8) -> Self {
        let owner = crate::runtime::current();
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        publish::publish_in(owner, value, PublicationPoint::RuntimeRoot, false);
        let cell = Box::new(GcRootCell(std::sync::atomic::AtomicPtr::new(value)));
        // SAFETY: registration occurs on the owning mutator, and this stable
        // cell remains alive until removal in Drop.
        unsafe { root::add_runtime_root_slot_in(owner, cell.0.as_ptr()) };
        Self { cell, owner }
    }

    pub(crate) fn load(&self) -> *mut u8 {
        self.cell.0.load(Ordering::Acquire)
    }
}

impl Drop for CallbackRoot {
    fn drop(&mut self) {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        // A foreign destructor must serialize with relocation, even when its
        // default TLS owner happens to equal this root's owner. Registered
        // mutators instead participate in the existing stop handshake.
        let _coord = (!safepoint::current_thread_is_registered_in(&self.owner.gc))
            .then(|| willow_abi::sync::recover_lock(self.owner.gc.coord.0.lock()));
        barrier::satb_delete_in(self.owner, self.load());
        // Registration may be buffered on the creating mutator. A signed
        // removal joins that delta at the next stop without dereferencing the
        // now retired slot. This is the same registry protocol as scoped roots.
        self.owner
            .gc
            .runtime_root_slots
            .adjust(self.cell.0.as_ptr().cast(), -1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_cell_logs_before_publication_and_retries_changed_values() {
        // Synthetic addresses: replacement never dereferences the referents.
        let first = 8usize as *mut u8;
        let competing = 16usize as *mut u8;
        let replacement = 24usize as *mut u8;
        for value in [std::ptr::null_mut(), replacement] {
            let cell = GcRootCell(std::sync::atomic::AtomicPtr::new(first));
            let mut logged = Vec::new();
            cell.replace(value, |old| {
                assert_eq!(cell.0.load(Ordering::Acquire), old);
                logged.push(old);
                if logged.len() == 1 {
                    // Force a competing writer between the pre-write and CAS.
                    cell.0.store(competing, Ordering::Release);
                }
            });
            assert_eq!(logged[0], first);
            assert!(logged[1..].iter().all(|&old| old == competing));
            assert_eq!(cell.0.load(Ordering::Acquire), value);
        }
    }
}
