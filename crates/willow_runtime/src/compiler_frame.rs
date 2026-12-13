//! Precise tracing for compiler frames sharing one nonmoving allocation.
//!
//! Each activation has an immutable own-layout descriptor; only its active
//! reference bits enter the allocation bitmap. Sequential children may reuse
//! storage with different scalar/reference layouts. Metadata changes exclude
//! concurrent snapshots, and no barrier or safepoint runs under that lock.

use std::sync::{Mutex, TryLockError};

use crate::gc::{NativeGcRegistration, NativeGcType, TraceSliceProgress};
use willow_abi::{
    async_frame, compiler_frame_descriptor as descriptor_abi, continuation_frame as abi,
    runtime_type_ids::COMPILER_FRAME_TYPE_ID,
};

const WORD_BYTES: usize = 8;
const PREFIX_WORDS: usize = async_frame::HEADER_WORDS as usize + abi::PARAMETER_SLOT;

// Embedded reservations up to 512 bytes keep their bitmap in the
// sidecar instead of making a second allocation for a single word.
enum ActiveBits {
    Inline(u64),
    Wide(Box<[u64]>),
}

impl ActiveBits {
    fn new(words: usize) -> Self {
        if words <= 64 {
            Self::Inline(0)
        } else {
            Self::Wide(vec![0; words.div_ceil(64)].into_boxed_slice())
        }
    }

    fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline(bits) => std::slice::from_ref(bits),
            Self::Wide(bits) => bits,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            Self::Inline(bits) => std::slice::from_mut(bits),
            Self::Wide(bits) => bits,
        }
    }
}

struct TraceState {
    capacity_words: usize,
    active: Mutex<ActiveBits>,
    #[cfg(test)]
    drop_probe: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

impl TraceState {
    fn new(capacity_bytes: usize) -> Self {
        let capacity_words = capacity_bytes / WORD_BYTES;
        Self {
            capacity_words,
            active: Mutex::new(ActiveBits::new(capacity_words)),
            #[cfg(test)]
            drop_probe: None,
        }
    }
}

#[cfg(test)]
impl Drop for TraceState {
    fn drop(&mut self) {
        if let Some(probe) = &self.drop_probe {
            probe.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

struct Layout<'a> {
    own_words: usize,
    capacity_bytes: usize,
    scc: u64,
    bits: &'a [u64],
}

#[cfg(test)]
thread_local! {
    static LAYOUT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INACTIVE_WORD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Layout<'_> {
    /// # Safety
    /// Descriptor storage is immutable, aligned and covers its declared words.
    unsafe fn read<'a>(descriptor: *const u64) -> Layout<'a> {
        #[cfg(test)]
        LAYOUT_READS.set(LAYOUT_READS.get() + 1);
        assert!(!descriptor.is_null());
        assert_eq!(descriptor.addr() % std::mem::align_of::<u64>(), 0);
        // SAFETY: The descriptor contract supplies the two header words.
        let (own_bytes, bitmap_words) = unsafe {
            (
                *descriptor.add(descriptor_abi::OWN_BYTES_WORD),
                *descriptor.add(descriptor_abi::BITMAP_WORDS_WORD),
            )
        };
        let own_bytes = usize::try_from(own_bytes).expect("compiler frame extent fits usize");
        assert!(own_bytes >= PREFIX_WORDS * WORD_BYTES && own_bytes % WORD_BYTES == 0);
        assert!(own_bytes <= isize::MAX as usize);
        let own_words = own_bytes / WORD_BYTES;
        assert_eq!(bitmap_words, own_words.div_ceil(64) as u64);
        // SAFETY: The caller supplies the declared immutable bitmap and two trailing words.
        let (bits, capacity_bytes, scc) = unsafe {
            (
                std::slice::from_raw_parts(
                    descriptor.add(descriptor_abi::HEADER_WORDS),
                    own_words.div_ceil(64),
                ),
                *descriptor.add(
                    descriptor_abi::HEADER_WORDS
                        + own_words.div_ceil(64)
                        + descriptor_abi::CAPACITY_WORD,
                ),
                *descriptor.add(
                    descriptor_abi::HEADER_WORDS
                        + own_words.div_ceil(64)
                        + descriptor_abi::SCC_WORD,
                ),
            )
        };
        let capacity_bytes = usize::try_from(capacity_bytes).expect("compiler capacity fits usize");
        assert!(capacity_bytes >= own_bytes && capacity_bytes % WORD_BYTES == 0);
        assert!(capacity_bytes <= isize::MAX as usize && capacity_bytes <= i64::MAX as usize);
        assert_eq!(
            bits[0] & ((1u64 << async_frame::HEADER_WORDS) - 1),
            0,
            "compiler frame header is scalar"
        );
        assert_eq!(
            bits[0] & (1 << (async_frame::HEADER_WORDS as usize + abi::TASK_ID_SLOT)),
            0,
            "task id is scalar"
        );
        for word in async_frame::HEADER_WORDS as usize + abi::POLL_SLOT
            ..async_frame::HEADER_WORDS as usize + abi::PANIC_SLOT
        {
            assert_eq!(
                bits[word / 64] & (1 << (word % 64)),
                0,
                "compiler prefix is scalar"
            );
        }
        if !own_words.is_multiple_of(64) {
            assert_eq!(bits[bits.len() - 1] >> (own_words % 64), 0);
        }
        Layout {
            own_words,
            capacity_bytes,
            scc,
            bits,
        }
    }

    fn reference_words(&self) -> impl Iterator<Item = usize> + '_ {
        self.bits.iter().enumerate().flat_map(|(word, &bits)| {
            let mut bits = bits;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(word * 64 + bit)
            })
        })
    }
}

/// # Safety
/// The live frame contains the fixed compiler continuation prefix.
unsafe fn prefix_slot(frame: *mut u8, slot: usize) -> *mut usize {
    // SAFETY: ABI data slots follow the shared async-frame header and are word aligned.
    unsafe {
        frame
            .add((async_frame::HEADER_WORDS as usize + slot) * WORD_BYTES)
            .cast()
    }
}

/// Exact allocation base for a heap or embedded compiler frame.
///
/// # Safety
/// `frame` is a live initialized compiler frame, not a runtime-native frame.
pub(crate) unsafe fn owner(frame: *mut u8) -> *mut u8 {
    // SAFETY: The constructor writes this immutable prefix before exposing the frame.
    unsafe { *prefix_slot(frame, abi::OWNER_SLOT) as *mut u8 }
}

/// # Safety
/// `frame` is live and retains its allocation and sidecar through the borrow.
unsafe fn trace_state<'a>(frame: *mut u8) -> Option<&'a TraceState> {
    // SAFETY: A non-null pointer is the allocation-owned sidecar. Owners with
    // no embedded tail use their immutable bitmap and have no sidecar.
    unsafe { (*prefix_slot(frame, abi::TRACE_SLOT) as *const TraceState).as_ref() }
}

/// Read the already-validated fixed layout in constant time. Re-validating a
/// wide descriptor on every bounded trace slice would multiply tracing work.
///
/// # Safety
/// The live frame's descriptor was validated at allocation and is immutable.
unsafe fn fixed_bitmap<'a>(frame: *mut u8) -> (usize, &'a [u64]) {
    // SAFETY: The initialized prefix retains the validated static descriptor.
    unsafe {
        let descriptor = *prefix_slot(frame, abi::LAYOUT_SLOT) as *const u64;
        let words = *descriptor.add(descriptor_abi::OWN_BYTES_WORD) as usize / WORD_BYTES;
        (
            words,
            std::slice::from_raw_parts(
                descriptor.add(descriptor_abi::HEADER_WORDS),
                words.div_ceil(64),
            ),
        )
    }
}

/// Whether the owner's result word currently holds a managed reference.
///
/// # Safety
/// `allocation` is an exact, live compiler frame allocation base.
pub(crate) unsafe fn result_is_reference(allocation: *mut u8) -> bool {
    // SAFETY: Forwarded live-owner contract.
    let Some(state) = (unsafe { trace_state(allocation) }) else {
        // SAFETY: Fixed owners never reinterpret their reference slots.
        return unsafe { fixed_bitmap(allocation) }.1[0]
            & (1 << (async_frame::HEADER_WORDS as usize + abi::RESULT_SLOT))
            != 0;
    };
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    let active = willow_abi::sync::recover_lock(state.active.lock());
    active.as_slice()[0] & (1 << (async_frame::HEADER_WORDS as usize + abi::RESULT_SLOT)) != 0
}

/// # Safety
/// The collector retains this initialized allocation, with mutators stopped.
unsafe fn trace_stopped(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // SAFETY: Registered compiler-frame payload and sidecar remain live.
    let state = unsafe { trace_state(payload) };
    let active = state.map(|state| willow_abi::sync::recover_lock(state.active.lock()));
    let bits = match &active {
        Some(active) => active.as_slice(),
        // SAFETY: Fixed owners retain the validated descriptor throughout tracing.
        None => unsafe { fixed_bitmap(payload) }.1,
    };
    for (word, &bits) in bits.iter().enumerate() {
        let mut bits = bits;
        while bits != 0 {
            let index = word * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            // SAFETY: Activation bounds each active bit within the allocation.
            slots.push(unsafe { payload.add(index * WORD_BYTES).cast() });
        }
    }
}

/// # Safety
/// The collector retains this allocation; active slots use atomic stores.
unsafe fn trace_slice(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> TraceSliceProgress {
    assert!(limit > 0);
    // SAFETY: Registered compiler-frame payload and sidecar remain live.
    let state = unsafe { trace_state(payload) };
    let active = match state.map(|state| state.active.try_lock()) {
        Some(Ok(active)) => Some(active),
        Some(Err(TryLockError::WouldBlock)) => return TraceSliceProgress::Retry,
        Some(Err(TryLockError::Poisoned(error))) => {
            Some(willow_abi::sync::recover_lock(Err(error)))
        }
        None => None,
    };
    let (capacity, bits) = match (&active, state) {
        (Some(active), Some(state)) => (state.capacity_words, active.as_slice()),
        // SAFETY: Fixed reference slots are never reinterpreted as scalars.
        _ => unsafe { fixed_bitmap(payload) },
    };
    assert!(cursor <= capacity);
    let end = cursor.saturating_add(limit).min(capacity);
    for index in cursor..end {
        if bits[index / 64] & (1 << (index % 64)) != 0 {
            // SAFETY: The locked bitmap prevents scalar reuse; reference writers
            // use atomic operations, and the collector retains the allocation.
            children.push(unsafe {
                crate::gc::load_gc_reference(payload.add(index * WORD_BYTES).cast())
            });
        }
    }
    if end == capacity {
        TraceSliceProgress::Done
    } else {
        TraceSliceProgress::Continue(end)
    }
}

/// # Safety
/// The collector has exclusive access to this dead, initialized allocation.
unsafe fn finalize(payload: *mut u8) {
    // SAFETY: Only the exact allocation owns the sidecar; embedded frames never
    // receive independent GC finalizers. Clear the slot before releasing it.
    unsafe {
        let slot = prefix_slot(payload, abi::TRACE_SLOT);
        let state = std::mem::replace(&mut *slot, 0) as *mut TraceState;
        if !state.is_null() {
            drop(Box::from_raw(state));
        }
    }
}

const TYPES: &[NativeGcType] = &[
    // SAFETY: All instances carry this precise active bitmap and owned sidecar;
    // slices synchronize layout changes and inspect at most limit physical words.
    unsafe {
        NativeGcType::new(COMPILER_FRAME_TYPE_ID, Some(trace_stopped), Some(finalize))
            .with_concurrent_slice(trace_slice)
    },
];

/// Check each intersecting bitmap word once, preserving neighboring activations
/// in the first and last word. The caller bounds a nonempty payload range.
fn assert_inactive(active: &[u64], first: usize, end: usize) {
    let first_word = first / 64;
    let last_word = (end - 1) / 64;
    for (offset, &bits) in active[first_word..=last_word].iter().enumerate() {
        #[cfg(test)]
        INACTIVE_WORD_READS.set(INACTIVE_WORD_READS.get() + 1);
        let low = if offset == 0 { first % 64 } else { 0 };
        let high = if first_word + offset == last_word {
            (end - 1) % 64 + 1
        } else {
            64
        };
        let mask = (u64::MAX << low) & (u64::MAX >> (64 - high));
        assert_eq!(bits & mask, 0, "compiler frame storage is still active");
    }
}

/// Initialize one inactive segment while excluding snapshots of reused words.
///
/// # Safety
/// The caller exclusively owns this inactive, in-bounds segment. No activation
/// or borrowed storage still uses it. `state` belongs to `allocation`.
unsafe fn initialize(
    frame: *mut u8,
    allocation: *mut u8,
    state: &TraceState,
    descriptor: *const u64,
    layout: &Layout<'_>,
) {
    let first = (frame as usize - allocation as usize) / WORD_BYTES;
    let end = first
        .checked_add(layout.own_words)
        .expect("compiler frame extent overflow");
    assert!(end <= state.capacity_words);
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    let mut active = willow_abi::sync::recover_lock(state.active.lock());
    let active = active.as_mut_slice();
    assert_inactive(active, first, end);
    // SAFETY: This inactive segment is exclusively owned, initialized before
    // activation and bounded above. No safepoint or GC call occurs under the lock.
    unsafe {
        std::ptr::write_bytes(frame, 0, layout.own_words * WORD_BYTES);
        *prefix_slot(frame, abi::OWNER_SLOT) = allocation as usize;
        *prefix_slot(frame, abi::TRACE_SLOT) = std::ptr::from_ref(state) as usize;
        *prefix_slot(frame, abi::LAYOUT_SLOT) = descriptor as usize;
    }
    for index in layout.reference_words().map(|index| first + index) {
        active[index / 64] |= 1 << (index % 64);
    }
}

/// Allocate one nonmoving owner with room for its largest embedded call chain.
///
/// # Safety
/// `layout` is immutable process-lifetime
/// `[own_bytes, bitmap_words, bits..., capacity_bytes, scc_id]` storage.
/// `capacity_bytes` includes all reserved descendants. Root the returned owner
/// before any GC point and store managed arguments with normal write barriers.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_compiler_frame_alloc(
    capacity_bytes: i64,
    layout: *const u64,
) -> *mut u8 {
    // SAFETY: Forwarded immutable descriptor contract.
    let parsed = unsafe { Layout::read(layout) };
    let capacity = usize::try_from(capacity_bytes).expect("compiler frame capacity is nonnegative");
    assert!(capacity <= isize::MAX as usize && capacity % WORD_BYTES == 0);
    assert!(capacity >= parsed.capacity_bytes);
    // SAFETY: The descriptor and explicit capacity were validated above.
    unsafe { allocate_with_layout(capacity, layout, &parsed) }
}

/// Allocate from an already validated descriptor without re-entering the ABI.
///
/// # Safety
/// `layout` describes `parsed`; `capacity` is word aligned, fits isize/i64 and
/// covers parsed.capacity_bytes. The caller retains the allocation boundary.
unsafe fn allocate_with_layout(
    capacity: usize,
    layout: *const u64,
    parsed: &Layout<'_>,
) -> *mut u8 {
    let mut state =
        (capacity > parsed.own_words * WORD_BYTES).then(|| Box::new(TraceState::new(capacity)));
    let (type_id, mask) = if state.is_some() {
        // SAFETY: Reusable embedded storage uses the allocation-owned active bitmap.
        unsafe { NativeGcRegistration::CompilerFrame.ensure(TYPES) };
        (COMPILER_FRAME_TYPE_ID, 0)
    } else if parsed.own_words <= 64 {
        // Reuse inline frame tracing, including its initial-reference check:
        // an empty frame owes no minor scan merely because it was registered.
        // The fixed layout never reinterprets these reference slots.
        (0, parsed.bits[0])
    } else {
        // Fixed frames never reinterpret their slots. The descriptor's suffix
        // already has the collector's [word_count, bits...] bitmap format;
        // use its direct tracing path, with no native callback or finalizer.
        (
            willow_abi::GC_BITMAP_FRAME_TYPE_ID,
            // SAFETY: Layout::read validated this immutable process-lifetime suffix.
            unsafe { layout.add(descriptor_abi::BITMAP_WORDS_WORD) as u64 },
        )
    };
    // SAFETY: Both descriptors exactly describe the initialized payload below.
    // AsyncFrame allocations remain nonmoving old-generation storage.
    let frame = unsafe {
        crate::gc::willow_alloc_with_layout(
            crate::gc::GcObjectKind::AsyncFrame,
            type_id,
            capacity as i64,
            mask,
        )
    };
    if frame.is_null() {
        return frame;
    }
    // SAFETY: Fresh allocation is entirely inactive and uniquely owned. Nothing
    // between allocation and completed initialization can safepoint.
    // A fresh sidecar is exclusively owned: no snapshot can observe it yet.
    // Copy bitmap words directly; embedded reuse still takes initialize's lock.
    if let Some(state) = &mut state {
        let active = willow_abi::sync::recover_lock(state.active.get_mut());
        active.as_mut_slice()[..parsed.bits.len()].copy_from_slice(parsed.bits);
    }
    // SAFETY: Own storage is uniquely owned and zeroed before publication.
    // Reserved descendants remain inactive until initialize clears them.
    unsafe {
        std::ptr::write_bytes(frame, 0, parsed.own_words * WORD_BYTES);
        *prefix_slot(frame, abi::OWNER_SLOT) = frame as usize;
        *prefix_slot(frame, abi::LAYOUT_SLOT) = layout as usize;
        *prefix_slot(frame, abi::TRACE_SLOT) =
            state.map_or(0, |state| Box::into_raw(state) as usize);
    }
    crate::frame_lifetime::record(
        crate::frame_lifetime::FrameEventKind::Created,
        frame as usize,
        crate::frame_reclaim::current_epoch(),
        (capacity + std::mem::size_of::<crate::gc::GcHeader>()) as u64,
    );
    frame
}

/// Enter a child in the parent's reserved storage, without a GC allocation.
///
/// # Safety
/// `parent` is live and rooted through its exact owner. `offset` is relative to
/// `parent`, after its own segment; the entire child reservation is inactive and
/// unborrowed. The descriptor satisfies [`willow_compiler_frame_alloc`]. Root
/// arguments across later GC points and use write barriers when storing them.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_compiler_frame_enter(
    parent: *mut u8,
    offset: i64,
    layout: *const u64,
) -> *mut u8 {
    // SAFETY: Forwarded live parent and immutable child descriptor contracts.
    let (parent_layout, child_layout) = unsafe {
        (
            Layout::read(*prefix_slot(parent, abi::LAYOUT_SLOT) as *const u64),
            Layout::read(layout),
        )
    };
    let offset = usize::try_from(offset).expect("compiler child offset is nonnegative");
    // SAFETY: Forwarded parent contract and validated descriptors/offset.
    unsafe { enter_with_layout(parent, offset, layout, &parent_layout, &child_layout) }
}

/// # Safety
/// The caller supplies the enter ABI's live parent/inactive storage contract,
/// a nonnegative offset and the already validated parent and child layouts.
unsafe fn enter_with_layout(
    parent: *mut u8,
    offset: usize,
    layout: *const u64,
    parent_layout: &Layout<'_>,
    child_layout: &Layout<'_>,
) -> *mut u8 {
    // SAFETY: The parent is live and has an initialized prefix.
    let (allocation, state) = unsafe {
        (
            owner(parent),
            trace_state(parent).expect("embedded child requires reserved parent storage"),
        )
    };
    assert!(offset.is_multiple_of(WORD_BYTES) && offset / WORD_BYTES >= parent_layout.own_words);
    let first = (parent as usize - allocation as usize)
        .checked_add(offset)
        .expect("compiler child offset overflow");
    assert!(
        first
            .checked_add(child_layout.capacity_bytes)
            .is_some_and(|end| end <= state.capacity_words * WORD_BYTES)
    );
    // SAFETY: The complete child reservation fits the retained allocation.
    let frame = unsafe { allocation.add(first) };
    // SAFETY: The caller exclusively owns the inactive child segment.
    unsafe { initialize(frame, allocation, state, layout, child_layout) };
    frame
}

/// Select embedded storage for known acyclic calls, heap storage otherwise.
///
/// # Safety
/// The descriptor satisfies [`willow_compiler_frame_alloc`]. A non-null parent
/// satisfies [`willow_compiler_frame_enter`], including inactive child storage.
/// Erased calls pass null; known same-task calls pass their current activation.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_compiler_frame_prepare(
    parent: *mut u8,
    layout: *const u64,
) -> *mut u8 {
    // SAFETY: Forwarded immutable descriptor contract.
    let parsed = unsafe { Layout::read(layout) };
    let parent_layout = if parent.is_null() {
        None
    } else {
        // SAFETY: A non-null parent has an initialized immutable layout pointer.
        Some(unsafe { Layout::read(*prefix_slot(parent, abi::LAYOUT_SLOT) as *const u64) })
    };
    match parent_layout {
        Some(parent_layout) if parent_layout.scc != parsed.scc => {
            // SAFETY: Compiler planning reserves this acyclic child's full extent.
            unsafe {
                enter_with_layout(
                    parent,
                    parent_layout.own_words * WORD_BYTES,
                    layout,
                    &parent_layout,
                    &parsed,
                )
            }
        }
        _ => {
            // SAFETY: Recursive/erased entry owns a fresh complete reservation.
            unsafe { allocate_with_layout(parsed.capacity_bytes, layout, &parsed) }
        }
    }
}

/// Remove one completed activation's managed references before reusing storage.
///
/// # Safety
/// `frame` remains rooted through its owner and is exclusively retiring. Its
/// descendants are retired and no borrow uses its storage. The caller has
/// already consumed/rooted the result. No other mutator writes its slots.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_compiler_frame_retire(frame: *mut u8) {
    // SAFETY: Forwarded live, exclusively retiring activation contract.
    let (allocation, state, layout) = unsafe {
        (
            owner(frame),
            trace_state(frame),
            Layout::read(*prefix_slot(frame, abi::LAYOUT_SLOT) as *const u64),
        )
    };
    // Keep each loaded edge, its SATB deletion and atomic clear in the same
    // mutator interval. The deletion helper cannot safepoint; no bitmap lock is
    // held until every edge is cleared.
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    for index in layout.reference_words() {
        // SAFETY: Active reference slots are live, aligned and atomically read.
        let slot = unsafe { frame.add(index * WORD_BYTES).cast() };
        // SAFETY: The activation owns this active managed-reference word.
        let old = unsafe { crate::gc::load_gc_reference(slot) };
        // Deletion may enter collector coordination, so hold no bitmap lock.
        crate::gc::satb_delete(old);
        // SAFETY: The deletion barrier precedes this exclusive atomic clear.
        unsafe { crate::gc::store_gc_reference(slot, std::ptr::null_mut()) };
    }
    if let Some(state) = state {
        let first = (frame as usize - allocation as usize) / WORD_BYTES;
        let mut active = willow_abi::sync::recover_lock(state.active.lock());
        let active = active.as_mut_slice();
        for index in layout.reference_words().map(|index| first + index) {
            active[index / 64] &= !(1 << (index % 64));
        }
    }
    // A separately allocated same-task child stays rooted until its caller has
    // consumed the result. Claim that registration once, after clearing its
    // references, and release it without holding the bitmap mutex.
    // SAFETY: The compiler prefix reserves a naturally aligned atomic flags
    // word. Only heap children may own this registration.
    let flags = unsafe {
        std::sync::atomic::AtomicI64::from_ptr(prefix_slot(frame, abi::FLAGS_SLOT).cast())
    };
    if flags.fetch_and(!abi::NESTED_ROOT, std::sync::atomic::Ordering::AcqRel) & abi::NESTED_ROOT
        != 0
    {
        assert_eq!(frame, allocation, "embedded frame cannot own a heap root");
        crate::gc::remove_runtime_root_in(crate::runtime::current(), allocation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{GcRootHandle, isolated_runtime, willow_gc_collect};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    const RESULT_WORD: usize = async_frame::HEADER_WORDS as usize + abi::RESULT_SLOT;

    fn descriptor(own: usize, capacity: usize, scc: u64, references: &[usize]) -> &'static [u64] {
        let count = own.div_ceil(64);
        let mut words =
            vec![0; descriptor_abi::HEADER_WORDS + count + descriptor_abi::TRAILER_WORDS];
        words[descriptor_abi::OWN_BYTES_WORD] = (own * WORD_BYTES) as u64;
        words[descriptor_abi::BITMAP_WORDS_WORD] = count as u64;
        for &word in references {
            words[descriptor_abi::HEADER_WORDS + word / 64] |= 1 << (word % 64);
        }
        words[descriptor_abi::HEADER_WORDS + count + descriptor_abi::CAPACITY_WORD] =
            (capacity * WORD_BYTES) as u64;
        words[descriptor_abi::HEADER_WORDS + count + descriptor_abi::SCC_WORD] = scc;
        Box::leak(words.into_boxed_slice())
    }

    fn allocate(layout: &'static [u64]) -> GcRootHandle {
        // SAFETY: The fixture descriptors have process lifetime and valid extents;
        // registration immediately retains the exact allocation base.
        let frame = unsafe { willow_compiler_frame_prepare(std::ptr::null_mut(), layout.as_ptr()) };
        assert!(!frame.is_null());
        GcRootHandle::new(frame)
    }

    fn slots(frame: *mut u8) -> Vec<usize> {
        let mut slots = Vec::new();
        // SAFETY: These tests retain the owner and have no concurrent mutation.
        unsafe { trace_stopped(frame, &mut slots) };
        slots
            .into_iter()
            .map(|slot| (slot as usize - frame as usize) / WORD_BYTES)
            .collect()
    }

    #[test]
    fn compiler_frame_descriptor_preserves_wire_layout_and_bitmap_boundaries() {
        // Literal words pin the existing wire format independently of the shared constants.
        assert_eq!(
            descriptor(16, 32, 17, &[RESULT_WORD, PREFIX_WORDS]),
            &[128, 1, 16392, 256, 17]
        );
        for own in [16, 63, 64, 65, 127, 128, 129, 4096] {
            let encoded = descriptor(own, own + 16, 17, &[RESULT_WORD, own - 1]);
            assert_eq!(encoded.len(), own.div_ceil(64) + 4);
            // SAFETY: The fixture owns a complete, immutable, valid descriptor.
            let layout = unsafe { Layout::read(encoded.as_ptr()) };
            assert_eq!(layout.own_words, own);
            assert_eq!(layout.capacity_bytes, (own + 16) * WORD_BYTES);
            assert_eq!(layout.scc, 17);
            assert_eq!(
                layout.reference_words().collect::<Vec<_>>(),
                [RESULT_WORD, own - 1]
            );
        }
    }

    #[test]
    fn compiler_frame_bitmap_storage_scales_without_small_heap_buffers() {
        for capacity in [16, 32, 63, 64, 65, 128, 129, 1024, 4096] {
            let mut state = TraceState::new(capacity * WORD_BYTES);
            let bits = state.active.get_mut().unwrap();
            assert_eq!(matches!(bits, ActiveBits::Inline(_)), capacity <= 64);
            assert_eq!(bits.as_slice().len(), capacity.div_ceil(64));
            assert!(bits.as_slice().iter().all(|&word| word == 0));
            for index in 0..capacity {
                bits.as_mut_slice()[index / 64] |= 1 << (index % 64);
            }
            assert_eq!(
                bits.as_slice()
                    .iter()
                    .map(|word| word.count_ones() as usize)
                    .sum::<usize>(),
                capacity
            );
        }
    }

    #[test]
    fn compiler_frame_inactivity_checks_scale_by_bitmap_words_and_preserve_neighbors() {
        for first in [0usize, 1, 31, 63] {
            for length in [1, 16, 64, 65, 128, 1024] {
                let end = first + length;
                let mut active = vec![u64::MAX; end.div_ceil(64) + 1];
                for index in first..end {
                    active[index / 64] &= !(1 << (index % 64));
                }
                INACTIVE_WORD_READS.set(0);
                assert_inactive(&active, first, end);
                assert_eq!(INACTIVE_WORD_READS.get(), (end - 1) / 64 - first / 64 + 1);
                for index in [first, end - 1] {
                    active[index / 64] |= 1 << (index % 64);
                    assert!(
                        std::panic::catch_unwind(|| assert_inactive(&active, first, end)).is_err()
                    );
                    active[index / 64] &= !(1 << (index % 64));
                }
            }
        }
    }

    #[test]
    fn compiler_frame_preparation_validates_each_descriptor_once() {
        let _runtime = isolated_runtime();
        for capacity in [32, 64, 128, 1024] {
            LAYOUT_READS.set(0);
            let outer = allocate(descriptor(16, capacity, 1, &[RESULT_WORD]));
            assert_eq!(LAYOUT_READS.get(), 1);
            let child_layout = descriptor(
                capacity - 16,
                capacity - 16,
                2,
                &[RESULT_WORD, PREFIX_WORDS],
            );
            for repetitions in [1, 8, 32, 128] {
                LAYOUT_READS.set(0);
                for _ in 0..repetitions {
                    // SAFETY: Each prior child is retired before reusing its reservation.
                    let child = unsafe {
                        willow_compiler_frame_prepare(outer.load(), child_layout.as_ptr())
                    };
                    // SAFETY: The child is complete and has no outstanding borrowers.
                    unsafe { willow_compiler_frame_retire(child) };
                }
                // Two descriptors for entry, one for retirement, independent of width.
                assert_eq!(LAYOUT_READS.get(), repetitions * 3);
            }
            LAYOUT_READS.set(0);
            // SAFETY: Equal SCCs require a separate owner, with an immediately rooted result.
            let recursive = GcRootHandle::new(unsafe {
                willow_compiler_frame_prepare(outer.load(), descriptor(16, 16, 1, &[]).as_ptr())
            });
            assert_eq!(LAYOUT_READS.get(), 2);
            assert_ne!(recursive.load(), outer.load());
        }
    }

    #[test]
    fn fresh_compiler_frame_bitmaps_trace_only_initialized_own_storage() {
        let _runtime = isolated_runtime();
        for own in [16, 63, 64, 65, 128, 513] {
            let references = [RESULT_WORD, own - 1];
            let outer = allocate(descriptor(own, own + 16, 1, &references));
            assert_eq!(slots(outer.load()), references);
            for &word in &references {
                assert!(
                    // SAFETY: These initialized reference slots belong to the retained owner.
                    unsafe {
                        crate::gc::load_gc_reference(outer.load().add(word * WORD_BYTES).cast())
                    }
                    .is_null()
                );
            }
            let mut children = Vec::new();
            assert!(matches!(
                // SAFETY: Live, unmodified owner with a budget covering its entire reservation.
                unsafe { trace_slice(outer.load(), 0, own + 16, &mut children) },
                TraceSliceProgress::Done
            ));
            assert_eq!(children.len(), references.len());
            willow_gc_collect();
            // SAFETY: The parent's entire inactive suffix fits this child.
            let child = unsafe {
                willow_compiler_frame_enter(
                    outer.load(),
                    (own * WORD_BYTES) as i64,
                    descriptor(16, 16, 2, &[RESULT_WORD]).as_ptr(),
                )
            };
            assert_eq!(slots(outer.load()), [3, own - 1, own + 3]);
            // SAFETY: Completed child, no borrows or result to retain.
            unsafe { willow_compiler_frame_retire(child) };
            assert_eq!(slots(outer.load()), references);
        }
    }

    #[test]
    fn embedded_reference_storage_reuses_as_scalar_without_false_edges() {
        let _runtime = isolated_runtime();
        let outer = allocate(descriptor(16, 32, 1, &[RESULT_WORD]));
        let references = descriptor(16, 16, 2, &[RESULT_WORD, PREFIX_WORDS]);
        let scalar = descriptor(16, 16, 3, &[]);
        // SAFETY: The newly allocated parent has an inactive 16-word child reservation.
        let child = unsafe { willow_compiler_frame_prepare(outer.load(), references.as_ptr()) };
        // SAFETY: The initialized child shares the retained outer owner.
        assert_eq!(unsafe { owner(child) }, outer.load());
        assert_eq!(child as usize - outer.load() as usize, 16 * WORD_BYTES);
        // SAFETY: Scalar leaf has no references and is immediately rooted.
        let leaf = GcRootHandle::new(unsafe { crate::gc::willow_alloc_object(0, 8) });
        for word in [RESULT_WORD, PREFIX_WORDS] {
            // SAFETY: Descriptor marks these child slots as references; barrier uses
            // the exact owner while the store addresses the embedded slot.
            unsafe {
                crate::gc::willow_gc_write_barrier(
                    outer.load(),
                    std::ptr::null_mut(),
                    leaf.load(),
                    crate::gc::GcStoreDestination::AsyncFrameSlot as i64,
                );
                crate::gc::store_gc_reference(child.add(word * WORD_BYTES).cast(), leaf.load());
            }
        }
        drop(leaf);
        willow_gc_collect();
        assert_eq!(slots(outer.load()), [3, 19, 30]);
        // SAFETY: The outer result is a traced slot, regardless of its null value.
        assert!(unsafe { result_is_reference(outer.load()) });
        // SAFETY: Child is complete, no result is consumed and no borrow remains.
        unsafe { willow_compiler_frame_retire(child) };
        for word in [RESULT_WORD, PREFIX_WORDS] {
            assert!(
                // SAFETY: Retired storage remains allocated by the outer owner.
                unsafe { crate::gc::load_gc_reference(child.add(word * WORD_BYTES).cast()) }
                    .is_null()
            );
        }
        let before = crate::gc::willow_gc_allocated_bytes();
        // SAFETY: The prior child is retired; the scalar layout fits the same segment.
        let reused = unsafe { willow_compiler_frame_prepare(outer.load(), scalar.as_ptr()) };
        assert_eq!(reused, child);
        assert_eq!(crate::gc::willow_gc_allocated_bytes(), before);
        // SAFETY: The first parameter is now scalar storage, absent from the active bitmap.
        unsafe {
            reused
                .add(PREFIX_WORDS * WORD_BYTES)
                .cast::<u64>()
                .write(u64::MAX)
        };
        assert_eq!(slots(outer.load()), [3]);
        willow_gc_collect();
        assert_eq!(
            // SAFETY: Collection retains the exact owner and the untraced scalar remains intact.
            unsafe { reused.add(PREFIX_WORDS * WORD_BYTES).cast::<u64>().read() },
            u64::MAX
        );
    }

    #[test]
    fn embedded_descendants_share_one_old_allocation_base() {
        let _runtime = isolated_runtime();
        let outer = allocate(descriptor(16, 48, 10, &[]));
        let mid_layout = descriptor(16, 32, 11, &[PREFIX_WORDS]);
        let leaf_layout = descriptor(16, 16, 12, &[PREFIX_WORDS]);
        // SAFETY: Each call uses its parent's disjoint reserved suffix.
        let middle = unsafe { willow_compiler_frame_prepare(outer.load(), mid_layout.as_ptr()) };
        // SAFETY: The middle descriptor reserves the final 16 words.
        let leaf = unsafe { willow_compiler_frame_prepare(middle, leaf_layout.as_ptr()) };
        // SAFETY: Both activations retain the same initialized owner metadata.
        unsafe {
            assert_eq!(owner(middle), outer.load());
            assert_eq!(owner(leaf), outer.load());
            let header = outer.load().cast::<crate::gc::GcHeader>().sub(1);
            assert_eq!((*header).generation, willow_abi::gc_header::GENERATION_OLD);
        }
        assert_eq!(slots(outer.load()), [30, 46]);
        willow_gc_collect();
        // SAFETY: Interior pointers remain stable while their old allocation is rooted.
        assert_eq!(unsafe { owner(leaf) }, outer.load());
        // SAFETY: Descendants retire before their parents, with no outstanding borrow.
        unsafe {
            willow_compiler_frame_retire(leaf);
            willow_compiler_frame_retire(middle);
        }
        assert!(slots(outer.load()).is_empty());
    }

    #[test]
    fn embedded_bitmap_bits_cross_owner_words_at_unaligned_child_offsets() {
        let _runtime = isolated_runtime();
        let outer = allocate(descriptor(61, 128, 1, &[]));
        let layout = descriptor(67, 67, 2, &[RESULT_WORD, PREFIX_WORDS, 66]);
        // SAFETY: The child fills the parent's inactive 67-word suffix.
        let child = unsafe { willow_compiler_frame_prepare(outer.load(), layout.as_ptr()) };
        assert_eq!(slots(outer.load()), [64, 75, 127]);
        let mut children = Vec::new();
        assert!(matches!(
            // SAFETY: Both slices inspect the retained, unchanged owner.
            unsafe { trace_slice(outer.load(), 0, 64, &mut children) },
            TraceSliceProgress::Continue(64)
        ));
        assert!(children.is_empty());
        assert!(matches!(
            // SAFETY: The continuation resumes at the stable physical-word cursor.
            unsafe { trace_slice(outer.load(), 64, 64, &mut children) },
            TraceSliceProgress::Done
        ));
        assert_eq!(children.len(), 3);
        // SAFETY: No result or borrow survives this completed child.
        unsafe { willow_compiler_frame_retire(child) };
        assert!(slots(outer.load()).is_empty());
        assert_eq!(
            // SAFETY: Re-entering the same retired storage restores exactly its own bits.
            unsafe { willow_compiler_frame_prepare(outer.load(), layout.as_ptr()) },
            child
        );
        assert_eq!(slots(outer.load()), [64, 75, 127]);
    }

    #[test]
    fn compiler_frame_preparation_keeps_recursive_and_erased_entries_on_heap() {
        let _runtime = isolated_runtime();
        let layout = descriptor(16, 32, 7, &[]);
        let outer = allocate(layout);
        // SAFETY: Same SCC selects independent heap storage even with a known parent.
        let recursive = GcRootHandle::new(unsafe {
            willow_compiler_frame_prepare(outer.load(), layout.as_ptr())
        });
        let erased = allocate(descriptor(16, 16, 8, &[]));
        assert_ne!(recursive.load(), outer.load());
        assert_ne!(erased.load(), outer.load());
        // SAFETY: Heap entries own themselves, unlike embedded activations.
        unsafe {
            assert_eq!(owner(recursive.load()), recursive.load());
            assert_eq!(owner(erased.load()), erased.load());
        }
    }

    #[test]
    fn compiler_frame_trace_slices_bound_physical_work_and_cover_wide_bitmaps() {
        let _runtime = isolated_runtime();
        let reference_words = [RESULT_WORD, 64, 511, 512, 1024, 1499];
        let frame = allocate(descriptor(1500, 1500, 1, &reference_words));
        // SAFETY: This fixed-layout owner remains rooted throughout inspection.
        assert!(unsafe { trace_state(frame.load()) }.is_none());
        assert_eq!(slots(frame.load()), reference_words);
        for limit in [1, 7, 64, 512] {
            let mut cursor = 0;
            let mut calls = 0;
            let mut children = Vec::new();
            loop {
                calls += 1;
                let before = children.len();
                // SAFETY: Live owner, no mutation, positive bounded slice budget.
                let progress = unsafe { trace_slice(frame.load(), cursor, limit, &mut children) };
                assert!(children.len() - before <= limit);
                match progress {
                    TraceSliceProgress::Continue(next) => {
                        assert!(next > cursor && next - cursor <= limit);
                        cursor = next;
                    }
                    TraceSliceProgress::Done => break,
                    TraceSliceProgress::Retry => panic!("uncontended trace retried"),
                }
            }
            assert_eq!(calls, 1500usize.div_ceil(limit));
            assert_eq!(children.len(), reference_words.len());
            assert!(children.iter().all(|child| child.is_null()));
        }
    }

    #[test]
    fn fixed_compiler_frames_keep_reference_roots_without_a_bitmap_allocation() {
        let _runtime = isolated_runtime();
        for words in [16, 64, 1024] {
            let frame = allocate(descriptor(words, words, 1, &[RESULT_WORD, words - 1]));
            // SAFETY: The retained exact payload has a live GC header.
            let object = unsafe { crate::gc::GcHeader::live_descriptor(frame.load()) };
            assert_eq!(
                object.type_id,
                if words <= 64 {
                    0
                } else {
                    u64::from(willow_abi::GC_BITMAP_FRAME_TYPE_ID)
                }
            );
            // SAFETY: Both objects are rooted before any subsequent collection.
            let leaf = GcRootHandle::new(unsafe { crate::gc::willow_alloc_object(0, 8) });
            // SAFETY: The descriptor marks both slots as references. The owner
            // is fixed; each barrier precedes its atomic reference store.
            unsafe {
                assert!(trace_state(frame.load()).is_none());
                leaf.load().cast::<u64>().write(42);
                for index in [RESULT_WORD, words - 1] {
                    crate::gc::willow_gc_write_barrier(
                        frame.load(),
                        std::ptr::null_mut(),
                        leaf.load(),
                        crate::gc::GcStoreDestination::AsyncFrameSlot as i64,
                    );
                    crate::gc::store_gc_reference(
                        frame.load().add(index * WORD_BYTES).cast(),
                        leaf.load(),
                    );
                }
            }
            drop(leaf);
            willow_gc_collect();
            // SAFETY: The frame retains its result until the reader roots it.
            let result = GcRootHandle::new(unsafe {
                crate::gc::load_gc_reference(frame.load().add(RESULT_WORD * WORD_BYTES).cast())
            });
            // SAFETY: The result is consumed/rooted and no borrow remains.
            unsafe { willow_compiler_frame_retire(frame.load()) };
            for index in [RESULT_WORD, words - 1] {
                assert!(
                    // SAFETY: Fixed reference slots remain valid, cleared words.
                    unsafe {
                        crate::gc::load_gc_reference(frame.load().add(index * WORD_BYTES).cast())
                    }
                    .is_null()
                );
            }
            drop(frame);
            willow_gc_collect();
            // SAFETY: The reader owns the result across retirement and collection.
            assert_eq!(unsafe { result.load().cast::<u64>().read() }, 42);
        }
    }

    #[test]
    fn compiler_frame_trace_contention_returns_retry_without_partial_children() {
        let _runtime = isolated_runtime();
        let frame = allocate(descriptor(16, 32, 1, &[RESULT_WORD, PREFIX_WORDS]));
        // SAFETY: Root retains this owner's sidecar throughout the test.
        let state = unsafe { trace_state(frame.load()) }.expect("reserved tail owns a bitmap");
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let guard = state.active.lock().unwrap();
        let mut children = Vec::new();
        assert!(matches!(
            // SAFETY: The live owner's bitmap is deliberately held; trace must try-lock.
            unsafe { trace_slice(frame.load(), 0, 32, &mut children) },
            TraceSliceProgress::Retry
        ));
        assert!(children.is_empty());
        drop(guard);
        assert!(matches!(
            // SAFETY: Releasing the explicit guard makes this bounded slice available.
            unsafe { trace_slice(frame.load(), 0, 32, &mut children) },
            TraceSliceProgress::Done
        ));
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn poisoned_compiler_frame_bitmap_preserves_both_trace_paths() {
        let _runtime = isolated_runtime();
        let frame = allocate(descriptor(16, 32, 1, &[RESULT_WORD, PREFIX_WORDS]));
        // SAFETY: The root retains this initialized frame and its sidecar.
        let state = unsafe { trace_state(frame.load()) }.unwrap();
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = state.active.lock().unwrap();
                panic!("injected bitmap poison");
            })
            .is_err()
        );
        assert!(state.active.is_poisoned());
        assert_eq!(slots(frame.load()), [3, 14]);
        // SAFETY: The live frame has a reference result in its descriptor.
        assert!(unsafe { result_is_reference(frame.load()) });
        let mut children = Vec::new();
        assert!(matches!(
            // SAFETY: The root keeps the initialized allocation live during tracing.
            unsafe { trace_slice(frame.load(), 0, 32, &mut children) },
            TraceSliceProgress::Done
        ));
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn compiler_frame_sidecar_finalizes_once_for_owner_with_embedded_children() {
        let _runtime = isolated_runtime();
        let frame = allocate(descriptor(16, 32, 1, &[]));
        let probe = Arc::new(AtomicUsize::new(0));
        // SAFETY: The fixture exclusively initializes its test-only drop probe.
        unsafe {
            let state = *prefix_slot(frame.load(), abi::TRACE_SLOT) as *mut TraceState;
            (*state).drop_probe = Some(Arc::clone(&probe));
            willow_compiler_frame_prepare(frame.load(), descriptor(16, 16, 2, &[]).as_ptr());
        }
        willow_gc_collect();
        assert_eq!(probe.load(Ordering::Relaxed), 0);
        drop(frame);
        willow_gc_collect();
        assert_eq!(probe.load(Ordering::Relaxed), 1);
        willow_gc_collect();
        assert_eq!(probe.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn compiler_frame_nested_heap_root_survives_completion_until_result_retirement() {
        let _runtime = isolated_runtime();
        let frame = allocate(descriptor(16, 32, 1, &[RESULT_WORD]));
        let payload = frame.load();
        let probe = Arc::new(AtomicUsize::new(0));
        // SAFETY: The pointer-free result is rooted before any later allocation.
        let result = GcRootHandle::new(unsafe { crate::gc::willow_alloc_object(0, 8) });
        // SAFETY: The fixture initializes the drop probe before collector use,
        // then duplicates the scheduler's exact heap-child root protocol.
        unsafe {
            result.load().cast::<u64>().write(77);
            crate::gc::willow_gc_write_barrier(
                payload,
                std::ptr::null_mut(),
                result.load(),
                crate::gc::GcStoreDestination::AsyncFrameSlot as i64,
            );
            crate::gc::store_gc_reference(
                payload.add(RESULT_WORD * WORD_BYTES).cast(),
                result.load(),
            );
            let state = *prefix_slot(payload, abi::TRACE_SLOT) as *mut TraceState;
            (*state).drop_probe = Some(Arc::clone(&probe));
            crate::gc::add_task_frame_root_in(crate::runtime::current(), payload);
            std::sync::atomic::AtomicI64::from_ptr(prefix_slot(payload, abi::FLAGS_SLOT).cast())
                .fetch_or(abi::NESTED_ROOT, Ordering::Release);
            crate::async_frame::frame_publish_terminal(
                payload.cast(),
                crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
            );
        }
        drop(result);
        drop(frame);
        willow_gc_collect();
        assert_eq!(
            probe.load(Ordering::Relaxed),
            0,
            "completed child still owns its result root"
        );
        let result_reader = GcRootHandle::new(payload);
        // SAFETY: The completed frame retains its initialized result until retirement.
        let returned_result = GcRootHandle::new(unsafe {
            crate::gc::load_gc_reference(payload.add(RESULT_WORD * WORD_BYTES).cast())
        });
        // SAFETY: The runtime root retains the completed frame. Its result has
        // been consumed; repeat retirement before collection checks single release.
        unsafe {
            willow_compiler_frame_retire(payload);
            assert_eq!(
                std::sync::atomic::AtomicI64::from_ptr(
                    prefix_slot(payload, abi::FLAGS_SLOT).cast()
                )
                .load(Ordering::Acquire)
                    & abi::NESTED_ROOT,
                0
            );
            willow_compiler_frame_retire(payload);
        }
        drop(result_reader);
        willow_gc_collect();
        assert_eq!(probe.load(Ordering::Relaxed), 1);
        // SAFETY: The caller's result root remains live after the child frame is collected.
        assert_eq!(unsafe { returned_result.load().cast::<u64>().read() }, 77);
    }

    #[test]
    fn compiler_frame_layout_rejects_invalid_extent_and_scalar_prefix_bits() {
        let valid = descriptor(16, 32, 1, &[]);
        for (word, value) in [
            (descriptor_abi::OWN_BYTES_WORD, 7),
            (descriptor_abi::OWN_BYTES_WORD, u64::MAX),
            (descriptor_abi::BITMAP_WORDS_WORD, 2),
            (descriptor_abi::HEADER_WORDS, 1),
            (
                descriptor_abi::HEADER_WORDS,
                1 << (async_frame::HEADER_WORDS as usize + abi::TASK_ID_SLOT),
            ),
            (
                descriptor_abi::HEADER_WORDS,
                1 << (async_frame::HEADER_WORDS as usize + abi::OWNER_SLOT),
            ),
            (descriptor_abi::HEADER_WORDS, 1 << 16),
            (
                descriptor_abi::HEADER_WORDS + 1 + descriptor_abi::CAPACITY_WORD,
                120,
            ),
            (
                descriptor_abi::HEADER_WORDS + 1 + descriptor_abi::CAPACITY_WORD,
                u64::MAX,
            ),
        ] {
            let mut invalid = valid.to_vec();
            invalid[word] = value;
            assert!(
                std::panic::catch_unwind(|| {
                    // SAFETY: The complete buffer's selected corruption is rejected
                    // before any inconsistent extent is dereferenced.
                    unsafe { Layout::read(invalid.as_ptr()) }
                })
                .is_err(),
                "field {word}, value {value}"
            );
        }
    }
}
