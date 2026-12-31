//! GC-managed growable arrays.
//!
//! An array value is a small fixed **handle** that points at a separately
//! allocated **buffer**, so the array can grow (`push`) without changing the
//! handle pointer that user code holds:
//!
//! ```text
//!   handle payload:  [ len(i64), cap(i64), is_ref(i64), buffer ]   (gc_ref_mask = 0b1000)
//!   buffer payload:  [ traced_prefix(atomic i64), elem0, elem1, ... elem_{cap-1} ]
//! ```
//!
//! Integer and character elements use their native 1/2/4/8-byte widths.
//! Other scalars and reference elements keep the 64-bit word representation.
//! The handle flags retain the scalar width independently of the GC trace bit.
//! The handle traces `buffer` through `gc_ref_mask`; a reference buffer uses a
//! dedicated `type_id` + trace function that scans its published prefix.
//! Ordinary arrays trace their logical length and clear removed slots. Pair
//! arrays retain scalar or interface boxes as stable slot storage, even after pop;
//! their traced prefix is the initialized high-water mark, bounded by capacity.
//! Capacity is kept in the handle. Generated code roots captured buffer owners.
//!
//! Index access is bounds-checked against `len`; out-of-range aborts.
//!
//! NOTE: `willow_array_element_addr` returns a pointer **into the current
//! buffer**. A `push` that grows the array reallocates the buffer, so any
//! element address taken before such a `push` is invalidated.

mod init;
pub use init::willow_array_init;

use std::sync::atomic::{AtomicI64, Ordering};

use crate::gc::{
    GcObjectKind, GcStoreDestination, willow_alloc_with_layout, write_barrier_array_slot,
    write_barrier_object_owner,
};

use willow_abi::runtime_type_ids::ARRAY_REF_TYPE_ID;

use willow_abi::array_layout::{
    BUFFER_HEADER_WORDS, H_BUF, H_CAP, H_IS_REF, H_LEN, HANDLE_MASK, HANDLE_WORDS,
    PAIR_STORAGE_EXPOSED, WORD_BYTES, buffer_bytes, element_width, is_reference,
};
const WORD: i64 = WORD_BYTES as i64;

/// Read the published tracing prefix; the buffer remains independently traceable
/// when a captured element reference keeps it alive after handle growth.
unsafe fn buffer_len(buffer: *mut u8) -> i64 {
    // SAFETY: The GC word-aligns the buffer. Its first word is reserved for the length and all
    // concurrent accesses are atomic.
    unsafe { AtomicI64::from_ptr(buffer.cast()).load(Ordering::Acquire) }
}

/// Publish the traced prefix after initializing slots or clearing ordinary slots.
/// The concurrent marker may observe an older prefix; insertion barriers retain
/// every newly stored reference even when its slot is outside that snapshot.
unsafe fn set_buffer_len(buffer: *mut u8, len: i64) {
    // SAFETY: The GC word-aligns the buffer. Its first word is reserved for the length and all
    // concurrent accesses are atomic.
    unsafe { AtomicI64::from_ptr(buffer.cast()).store(len, Ordering::Release) };
}

/// Trace the published prefix (logical length, or initialized pair storage).
///
/// # Safety
/// `payload` must point at a buffer allocated by [`alloc_buffer`].
unsafe fn trace_array_ref(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // SAFETY: The trace hook receives a live reference buffer. Its published length bounds the
    // initialized word slots.
    let len = unsafe { buffer_len(payload) };
    for index in 0..len {
        // SAFETY: The trace hook receives a live reference buffer. Its published length bounds the
        // initialized word slots.
        slots.push(unsafe { buf_slot(payload, index).cast() });
    }
}

/// Visit the built-in array tracer's contiguous slots without allocating a
/// slot vector. Other trace hooks and any inline mask are handled by the caller.
///
/// # Safety
/// For a matching type and hook, `payload` must be a live, word-aligned
/// reference buffer. Its acquire-loaded length covers initialized reference
/// slots. Keep that storage live at the same address until the range has been
/// consumed. Concurrent readers must use atomic slot loads. Rewriting the
/// slots during evacuation requires exclusive access.
pub(crate) unsafe fn minor_reference_range(
    type_id: u32,
    trace: Option<crate::gc::TraceFn>,
    payload: *mut u8,
) -> Option<(*mut *mut u8, usize)> {
    if type_id != ARRAY_REF_TYPE_ID
        || !trace
            .is_some_and(|hook| std::ptr::fn_addr_eq(hook, trace_array_ref as crate::gc::TraceFn))
    {
        return None;
    }
    // SAFETY: The checked layout has a length word even when capacity is zero.
    let len = unsafe { buffer_len(payload) }.max(0) as usize;
    // SAFETY: Index zero addresses the first slot or the end of a header-only
    // buffer. Only indices below the returned length can be visited.
    Some((unsafe { buf_slot(payload, 0).cast() }, len))
}

/// Both length and reference slots use atomic publication for concurrent GC.
unsafe fn snapshot_array_ref(payload: *mut u8, children: &mut Vec<*mut u8>) {
    // SAFETY: The trace hook receives a live reference buffer. Its published length bounds the
    // initialized word slots.
    let len = unsafe { buffer_len(payload) };
    for index in 0..len {
        // SAFETY: The trace hook receives a live reference buffer. Its published length bounds the
        // initialized word slots.
        children.push(unsafe { crate::gc::load_gc_reference(buf_slot(payload, index).cast()) });
    }
}

unsafe fn snapshot_array_ref_slice(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> crate::gc::TraceSliceProgress {
    // SAFETY: The trace hook receives a live reference buffer. Its published length bounds the
    // initialized word slots.
    let len = unsafe { buffer_len(payload) }.max(0) as usize;
    let end = cursor.saturating_add(limit).min(len);
    for index in cursor..end {
        children
            // SAFETY: The trace hook receives a live reference buffer. Its published length bounds
            // the initialized word slots.
            .push(unsafe { crate::gc::load_gc_reference(buf_slot(payload, index as i64).cast()) });
    }
    if end < len {
        crate::gc::TraceSliceProgress::Continue(end)
    } else {
        crate::gc::TraceSliceProgress::Done
    }
}

/// Register the ref-buffer trace once per owning collector's registry generation.
/// `willow_gc_init` invalidates registration, so the next allocation reinstalls
/// the hook after a reset; warmed allocations only check the generation.
const ARRAY_REGISTRATION: crate::gc::NativeGcRegistration = crate::gc::NativeGcRegistration::Array;
const ARRAY_GC_TYPES: &[crate::gc::NativeGcType] = &[
    // SAFETY: The buffer ABI initializes capacity and aligned reference slots for this ID.
    // Stopped tracing exposes the slots; snapshots atomically load their values over a
    // bounded index range. Neither callback waits or returns Retry.
    unsafe {
        crate::gc::NativeGcType::new(ARRAY_REF_TYPE_ID, Some(trace_array_ref), None)
            .with_concurrent_trace(snapshot_array_ref)
            .with_mutator_independent_slice(snapshot_array_ref_slice)
    },
];

pub(crate) fn ensure_trace_registered() {
    // SAFETY: This is the complete descriptor set for the reference-array buffer registration
    // group and its constructors.
    unsafe { ARRAY_REGISTRATION.ensure(ARRAY_GC_TYPES) };
}

/// Allocate a buffer with a zero length and `prefix` zero-initialized slots.
/// Capacity beyond the initialized prefix must be written before reading or publication.
fn alloc_buffer(cap: i64, flags: i64, prefix: i64) -> *mut u8 {
    let payload = match buffer_bytes(cap, flags) {
        Some(p) => p,
        None => {
            raise_with(&format!("array capacity too large: {cap}"));
            return std::ptr::null_mut();
        }
    };
    assert!(prefix >= 0 && prefix <= cap);
    let zeroed = buffer_bytes(prefix, flags).expect("prefix fits validated capacity") as usize;
    let buf = if is_reference(flags) {
        ensure_trace_registered();
        // SAFETY: The constructor selects the matching payload layout and initializes its
        // fields before exposing it or reaching a GC point.
        unsafe {
            crate::gc::alloc_with_zeroed_prefix(
                GcObjectKind::ArrayBuffer,
                ARRAY_REF_TYPE_ID,
                payload,
                0,
                zeroed,
            )
        }
    } else {
        // SAFETY: The constructor selects the matching payload layout and initializes its
        // fields before exposing it or reaching a GC point.
        unsafe {
            crate::gc::alloc_with_zeroed_prefix(GcObjectKind::ArrayBuffer, 0, payload, 0, zeroed)
        }
    };
    if buf.is_null() {
        raise_with("array buffer allocation failed");
        return buf;
    }
    // SAFETY: The freshly allocated buffer has a word-aligned length field, even at zero capacity.
    unsafe { set_buffer_len(buf, 0) };
    buf
}

/// Address of element slot `index` in a buffer (unchecked).
///
/// # Safety
/// `buffer` must be a live word-slot buffer and `0 <= index <= capacity`.
/// At capacity the pointer is one past the allocation and cannot be dereferenced.
unsafe fn buf_slot(buffer: *mut u8, index: i64) -> *mut i64 {
    // SAFETY: The caller bounds the index by capacity. The GC word-aligned base and header
    // preserve the element stride's alignment.
    unsafe { (buffer as *mut i64).add(BUFFER_HEADER_WORDS + index as usize) }
}

/// Compute a slot address using the declared width of the live buffer.
///
/// # Safety
/// The flags must match the allocation and `0 <= index <= capacity`.
/// At capacity the result is only an empty range boundary and must not be dereferenced.
unsafe fn element_slot(buffer: *mut u8, index: i64, flags: i64) -> *mut u8 {
    // SAFETY: The caller bounds the index by capacity. The GC word-aligned base and header
    // preserve the element stride's alignment.
    unsafe {
        buffer
            .add(BUFFER_HEADER_WORDS * WORD_BYTES as usize + index as usize * element_width(flags))
    }
}

/// Preserve scalar bits; the compiler sign-extends signed narrow values.
unsafe fn load_buffer_slot(buffer: *mut u8, index: i64, flags: i64) -> i64 {
    // SAFETY: The caller bounds the index by capacity. The GC word-aligned base and header
    // preserve the element stride's alignment.
    let slot = unsafe { element_slot(buffer, index, flags) };
    // SAFETY: The GC word-aligns the buffer and its header. Each in-bounds element offset is a
    // multiple of the selected width.
    unsafe {
        match element_width(flags) {
            1 => i64::from(slot.read()),
            2 => i64::from(slot.cast::<u16>().read()),
            4 => i64::from(slot.cast::<u32>().read()),
            _ => slot.cast::<i64>().read(),
        }
    }
}

unsafe fn store_buffer_slot(buffer: *mut u8, index: i64, value: i64, flags: i64) {
    // SAFETY: The caller supplies a previously initialized slot for replacement.
    unsafe { write_buffer_slot::<true>(buffer, index, value, flags) };
}

unsafe fn initialize_buffer_slot(buffer: *mut u8, index: i64, value: i64, flags: i64) {
    // SAFETY: The caller supplies a virgin slot outside the published prefix.
    unsafe { write_buffer_slot::<false>(buffer, index, value, flags) };
}

unsafe fn write_buffer_slot<const INITIALIZED: bool>(
    buffer: *mut u8,
    index: i64,
    value: i64,
    flags: i64,
) {
    let is_ref = is_reference(flags);
    if is_ref {
        // SAFETY: The caller bounds the index by capacity. The GC word-aligned base and header
        // preserve the element stride's alignment.
        let slot = unsafe { buf_slot(buffer, index) }.cast::<u8>();
        // SAFETY: The element slot belongs to this live reference buffer and the old and
        // incoming words are its managed references.
        unsafe {
            write_barrier_array_slot(
                buffer,
                slot,
                if INITIALIZED {
                    crate::gc::load_gc_reference(slot.cast())
                } else {
                    std::ptr::null_mut()
                },
                value as *mut u8,
            )
        };
    }
    if is_ref {
        // SAFETY: Reference elements occupy full aligned words; the barrier above precedes
        // publication.
        unsafe { crate::gc::store_gc_reference(buf_slot(buffer, index).cast(), value as *mut u8) };
    } else {
        // SAFETY: The caller bounds the index by capacity. The GC word-aligned base and header
        // preserve the element stride's alignment.
        let slot = unsafe { element_slot(buffer, index, flags) };
        // SAFETY: The GC word-aligns the buffer and its header. Each in-bounds element offset is a
        // multiple of the selected width.
        unsafe {
            match element_width(flags) {
                1 => slot.write(value as u8),
                2 => slot.cast::<u16>().write(value as u16),
                4 => slot.cast::<u32>().write(value as u32),
                _ => slot.cast::<i64>().write(value),
            }
        }
    }
}

unsafe fn handle_word(arr: *mut u8, w: usize) -> i64 {
    // SAFETY: The GC word-aligns the handle and the field index selects one of its reserved words.
    unsafe { *((arr as *const i64).add(w)) }
}
unsafe fn set_handle_word(arr: *mut u8, w: usize, v: i64) {
    if w == H_BUF {
        // SAFETY: The GC word-aligns the handle and the field index selects one of its reserved
        // words.
        unsafe { crate::gc::store_gc_reference((arr as *mut i64).add(w).cast(), v as *mut u8) };
    } else {
        // SAFETY: The GC word-aligns the handle and the field index selects one of its reserved
        // words.
        unsafe { *((arr as *mut i64).add(w)) = v };
    }
}
unsafe fn handle_buffer(arr: *mut u8) -> *mut u8 {
    // SAFETY: The GC word-aligns the handle and the field index selects one of its reserved words.
    unsafe { handle_word(arr, H_BUF) as *mut u8 }
}

/// Unchecked scalar slot for runtime-owned parallel chunks. The caller proves
/// the index is in range, the array contains scalar words, and writes are
/// exclusive to this index. Do not retain the pointer across a mapper call or
/// any safepoint; reload the rooted handle first after such a call.
#[inline]
pub(crate) unsafe fn scalar_slot_unchecked(arr: *mut u8, index: i64) -> *mut i64 {
    // SAFETY: The caller supplies a live word array and an index within its buffer.
    unsafe { buf_slot(handle_buffer(arr), index) }
}

/// Allocate an array of `len` elements (all zero). `elem_is_ref` contains the
/// shared storage flags; legacy 0/1 still select scalar/reference word storage.
/// Raises a language panic on a negative length.
///
/// A handle and a buffer that fit a TLAB are bump-allocated young together, with no lock,
/// root registration or old-region work. Only a TLAB miss
/// reaches a GC point, which may move this thread's root-slot referents like
/// any generated allocation; generated code reloads its values after the call.
///
/// # Safety
/// The storage flags must describe a supported array layout. Reference elements
/// always require full pointer-width slots, including when the buffer starts zeroed.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_new(len: i64, elem_is_ref: i64) -> *mut u8 {
    if len < 0 {
        return raise_negative_length(len);
    }
    allocate_array(len, elem_is_ref)
}

/// Allocation-only entry for compiler-proven constant-length array literals.
/// Invalid ABI lengths are fatal; allocation exhaustion uses the runtime's
/// non-recoverable resource failure policy. No language panic can return.
///
/// # Safety
/// The storage flags must describe a supported array layout. Reference elements
/// always require full pointer-width slots, including when the buffer starts zeroed.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_new_literal(len: i64, elem_is_ref: i64) -> *mut u8 {
    if buffer_bytes(len, elem_is_ref).is_none() {
        crate::failure::fatal_invariant("invalid constant array literal length");
    }
    let array = allocate_literal(len, elem_is_ref);
    if array.is_null() {
        crate::failure::resource_exhausted(format_args!("array literal allocation failed"));
    }
    array
}

/// Literals small enough for the generated inline path refill the block that
/// path reads; larger ones share the ordinary array allocation.
fn allocate_literal(len: i64, elem_is_ref: i64) -> *mut u8 {
    let pair =
        crate::gc::array_buffer_layout_with_prefix(len, elem_is_ref, len).and_then(|buffer| {
            crate::gc::alloc_generated_pair_slow(crate::gc::array_handle_layout(), buffer)
        });
    let Some([handle, buffer]) = pair else {
        return allocate_array(len, elem_is_ref);
    };
    if buffer.is_null() {
        return buffer;
    }
    // SAFETY: Both fresh allocations have the requested aligned extents. No collection
    // occurs between the buffer allocation and this initialization.
    unsafe { init_array_with_prefix(handle, buffer, len, elem_is_ref, len) };
    handle
}

// Shared allocation/GC/rooting path. Both callers validate non-negative length;
// the literal entry also proves the old buffer payload cannot overflow.
fn allocate_array(len: i64, elem_is_ref: i64) -> *mut u8 {
    allocate_array_with_prefix(len, elem_is_ref, len)
}

fn try_allocate_array_with_prefix(len: i64, elem_is_ref: i64, prefix: i64) -> Option<*mut u8> {
    let buffer_layout = crate::gc::array_buffer_layout_with_prefix(len, elem_is_ref, prefix)?;
    let handle_layout = crate::gc::array_handle_layout();
    let [handle, buffer] = crate::gc::try_alloc_young([handle_layout, buffer_layout])?;
    // SAFETY: Both fresh allocations have the requested aligned extents. No collection occurs.
    unsafe { init_array_with_prefix(handle, buffer, len, elem_is_ref, prefix) };
    Some(handle)
}

fn allocate_array_with_prefix(len: i64, elem_is_ref: i64, prefix: i64) -> *mut u8 {
    if let Some(handle) = try_allocate_array_with_prefix(len, elem_is_ref, prefix) {
        return handle;
    }
    let Some(buffer_layout) = crate::gc::array_buffer_layout_with_prefix(len, elem_is_ref, prefix)
    else {
        return new_old_array_with_prefix(len, elem_is_ref, prefix);
    };
    let mut handle = crate::gc::alloc_young_layout_slow(crate::gc::array_handle_layout());
    if handle.is_null() {
        return handle;
    }
    // SAFETY: The initialized null slot stays here until popped; collection may rewrite it.
    unsafe { crate::gc::push_root(&raw mut handle) };
    let buffer = match crate::gc::try_alloc_young([buffer_layout]) {
        Some([buffer]) => buffer,
        None => crate::gc::alloc_young_layout_slow(buffer_layout),
    };
    crate::gc::pop_roots(1);
    if buffer.is_null() {
        return buffer;
    }
    // SAFETY: Both fresh allocations are aligned and sized for the requested capacity.
    unsafe { init_array_with_prefix(handle, buffer, len, elem_is_ref, prefix) };
    handle
}

fn raise_negative_length(len: i64) -> *mut u8 {
    raise_with(&format!(
        "cannot create an array with negative length {len}"
    ));
    std::ptr::null_mut()
}

/// Allocate an array in the old generation. Runtime-internal callers use this:
/// it never moves root-slot referents, so their raw managed pointers stay valid.
pub(crate) fn new_old_array(len: i64, elem_is_ref: i64) -> *mut u8 {
    new_old_array_with_prefix(len, elem_is_ref, len)
}

fn new_old_array_with_prefix(len: i64, elem_is_ref: i64, prefix: i64) -> *mut u8 {
    if len < 0 {
        return raise_negative_length(len);
    }
    // Allocate the handle first (zero-filled, buffer slot null), root it, then
    // allocate the buffer — so a collection during the buffer allocation cannot
    // free the handle, and the still-null buffer slot traces safely.
    // SAFETY: The constructor selects the matching payload layout and initializes its fields
    // before exposing it or reaching a GC point.
    let handle = unsafe {
        willow_alloc_with_layout(
            GcObjectKind::ArrayHandle,
            0,
            HANDLE_WORDS * WORD,
            HANDLE_MASK,
        )
    };
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    let handle_root = crate::gc::GcRootHandle::new(handle);
    let buffer = alloc_buffer(len, elem_is_ref, prefix);
    if buffer.is_null() {
        return std::ptr::null_mut();
    }
    let handle = handle_root.load();
    // SAFETY: Both fresh allocations are word-aligned and sized for the handle and the requested
    // buffer capacity.
    unsafe { init_array_with_prefix(handle, buffer, len, elem_is_ref, prefix) };
    handle
}

/// Borrow packed byte storage without a safepoint or an element-wise conversion.
///
/// # Safety
/// `array` is null or a live packed Array<u8>. The borrow must end before any GC safepoint,
/// array mutation, or foreign call; native allocation alone is safe.
pub(crate) unsafe fn packed_bytes<'a>(array: *mut u8) -> &'a [u8] {
    if array.is_null() {
        return &[];
    }
    // SAFETY: The caller retains the packed byte array through this borrow. Its length bounds the
    // bytes after the buffer header.
    let flags = unsafe { handle_word(array, H_IS_REF) };
    if flags != willow_abi::array_layout::storage_flags(1, false) {
        crate::failure::fatal_invariant("expected packed Array<u8>");
    }
    // SAFETY: The caller retains the packed byte array through this borrow. Its length bounds the
    // bytes after the buffer header.
    let len = unsafe { handle_word(array, H_LEN) } as usize;
    // SAFETY: The caller retains the packed byte array through this borrow. Its length bounds the
    // bytes after the buffer header.
    unsafe { std::slice::from_raw_parts(element_slot(handle_buffer(array), 0, flags), len) }
}

/// Copy native bytes into packed GC storage in one bulk transfer. The input
/// must be native storage, not an unrooted slice into the moving GC heap.
pub(crate) fn from_native_bytes(bytes: &[u8]) -> *mut u8 {
    let length = i64::try_from(bytes.len()).expect("byte buffer length exceeds i64");
    let flags = willow_abi::array_layout::storage_flags(1, false);
    let array = new_old_array(length, flags);
    if !bytes.is_empty() {
        // SAFETY: The new packed array has space for the entire source slice in a distinct
        // allocation.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                element_slot(handle_buffer(array), 0, flags),
                bytes.len(),
            );
        }
        crate::observation::record(crate::observation::Event::OutputCopies, 1);
    }
    array
}

/// Fill a fresh handle and expose only the initialized buffer prefix.
/// # Safety
/// Both allocations cover `len` slots, with `prefix <= len` initialized slots.
unsafe fn init_array_with_prefix(
    handle: *mut u8,
    buffer: *mut u8,
    len: i64,
    elem_is_ref: i64,
    prefix: i64,
) {
    // SAFETY: Both fresh allocations are word-aligned and sized for the handle and the requested
    // buffer capacity.
    unsafe {
        set_buffer_len(buffer, prefix);
        set_handle_word(handle, H_LEN, len);
        set_handle_word(handle, H_CAP, len);
        set_handle_word(handle, H_IS_REF, elem_is_ref & !PAIR_STORAGE_EXPOSED);
        write_barrier_object_owner(
            handle,
            std::ptr::null_mut(),
            buffer,
            GcStoreDestination::ContainerInternal as i64,
        );
        set_handle_word(handle, H_BUF, buffer as i64);
    }
}

/// Allocate an independent copy of `arr` (same length, element ref-ness, and
/// element words). Backs `Array<T>::freeze()` -> `FrozenArray<T>`:
/// the copy has no mutation API and shares no buffer with the original, so it is
/// safe to treat as immutable. Shallow per the element word (ref elements share
/// their — Sync — referents).
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_copy(arr: *mut u8) -> *mut u8 {
    if arr.is_null() {
        raise_with("cannot freeze a null array");
        return std::ptr::null_mut();
    }
    // SAFETY: The caller supplied the current source handle and null was rejected.
    let len = unsafe { array_len(arr) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let is_ref = unsafe { handle_word(arr, H_IS_REF) };
    let source_root;
    let (arr, copy) = match try_allocate_array_with_prefix(len, is_ref, 0) {
        Some(copy) => (arr, copy),
        None => {
            source_root = crate::gc::GcRootHandle::new(arr);
            let copy = allocate_array_with_prefix(len, is_ref, 0);
            (source_root.load(), copy)
        }
    };
    if copy.is_null() {
        return copy;
    }
    // SAFETY: Allocation is complete; no operation below safepoints. The source remains
    // live and immutable, and the destination prefix has never exposed its slots.
    unsafe {
        let source = handle_buffer(arr);
        let destination = handle_buffer(copy);
        std::ptr::copy_nonoverlapping(
            element_slot(source, 0, is_ref),
            element_slot(destination, 0, is_ref),
            len as usize * element_width(is_ref),
        );
        set_buffer_len(destination, len);
        if is_reference(is_ref) && len != 0 {
            crate::gc::record_array_copy(destination, source);
        }
    }
    copy
}

/// Freeze an array whose element words point to scalar or interface pair boxes. Copy the boxes too: mutable element references must not
/// change the frozen snapshot. Both arrays remain rooted across every allocation.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// The reference buffer must store GC pair boxes with two aligned, initialized words
/// and the element type's tracing layout. Zero slots are allowed.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_copy_scalar_pairs(arr: *mut u8) -> *mut u8 {
    if arr.is_null() {
        raise_with("cannot freeze a null array");
        return std::ptr::null_mut();
    }
    // SAFETY: The source handle is live by the caller contract and passed the null check.
    let len = unsafe { array_len(arr) };
    let arr = crate::gc::GcRootHandle::new(arr);
    let copy = allocate_array(len, 1);
    if copy.is_null() {
        return copy;
    }
    let copy = crate::gc::GcRootHandle::new(copy);
    for index in 0..len {
        // SAFETY: The source holds the declared pair slots and both arrays are reloaded from
        // roots. The new box is stored before another allocation.
        if unsafe { willow_array_get(arr.load(), index) } == 0 {
            continue;
        }
        // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
        let pair = unsafe { copy_scalar_pair(willow_array_get(arr.load(), index) as *const i64) };
        if pair.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: The source holds the declared pair slots and both arrays are reloaded from
        // roots. The new box is stored before another allocation.
        unsafe { willow_array_set(copy.load(), index, pair as i64) };
    }
    copy.load()
}

/// Read immutable tracing metadata without borrowing mutable header bytes.
/// Pair storage has either no references or a traced first word.
unsafe fn pair_ref_mask(pair: *const i64) -> u64 {
    // SAFETY: the source is a live, unforwarded managed pair.
    unsafe { crate::gc::GcHeader::live_descriptor(pair.cast()).gc_ref_mask }
}

/// Publish the object word through the same SATB/generational barrier used by
/// ordinary array elements; the vtable word is never interpreted as a pointer.
unsafe fn store_pair(pair: *mut i64, first: i64, second: i64, mask: u64) {
    if mask & 1 != 0 {
        // SAFETY: The initialized pair is a GC payload and its reference word and replacement
        // match the pair layout.
        unsafe {
            write_barrier_object_owner(
                pair.cast(),
                crate::gc::load_gc_reference(pair.cast()),
                first as *mut u8,
                GcStoreDestination::ArrayElement as i64,
            )
        };
        // SAFETY: The pair allocation contains two aligned words. Its layout selects reference
        // access for the traced first word.
        unsafe { crate::gc::store_gc_reference(pair.cast(), first as *mut u8) };
    } else {
        // SAFETY: The pair allocation contains two aligned words. Its layout selects reference
        // access for the traced first word.
        unsafe { pair.write(first) };
    }
    // SAFETY: The pair allocation contains two aligned words. Its layout selects reference access
    // for the traced first word.
    unsafe { pair.add(1).write(second) };
}

/// Copy both words and preserve whether word zero is traced. Root an interface
/// object across allocation so a moving collection updates the copied pointer.
/// The caller must publish or root the returned box before another safepoint.
pub(crate) unsafe fn copy_scalar_pair(source: *const i64) -> *mut u8 {
    // SAFETY: The pair allocation contains two aligned words. Its layout selects reference access
    // for the traced first word.
    let mask = unsafe { pair_ref_mask(source) };
    // SAFETY: The pair allocation contains two aligned words. Its layout selects reference access
    // for the traced first word.
    let (first, second) = unsafe { (source.read(), source.add(1).read()) };
    // A successful bump allocation cannot collect: both source words remain
    // valid, and no root registration/old-region indexing is needed. The
    // collecting fallback below retains its existing roots and reloads.
    if let Some([pair]) =
        crate::gc::array_pair_layout(mask).and_then(|layout| crate::gc::try_alloc_young([layout]))
    {
        // SAFETY: The pair allocation contains two aligned words. Its layout selects reference
        // access for the traced first word.
        unsafe { store_pair(pair.cast(), first, second, mask) };
        return pair;
    }
    let object = (mask & 1 != 0).then(|| crate::gc::GcRootHandle::new(first as *mut u8));
    let pair = crate::gc::array_pair_layout(mask).map_or_else(
        // SAFETY: The constructor selects the matching payload layout and initializes its
        // fields before exposing it or reaching a GC point.
        || unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, mask) },
        crate::gc::alloc_young_layout_slow,
    );
    if !pair.is_null() {
        // SAFETY: The pair allocation contains two aligned words. Its layout selects reference
        // access for the traced first word.
        unsafe {
            store_pair(
                pair.cast(),
                object.as_ref().map_or(first, |root| root.load() as i64),
                second,
                mask,
            )
        };
    }
    pair
}

/// Number of elements in `arr`. Raises for a null array and for a malformed
/// negative length: generated length reads guard both on their fast path and
/// call here only to raise, so the call must not return normally for either.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_len(arr: *mut u8) -> i64 {
    // SAFETY: Forwarded caller contract.
    unsafe { array_len(arr) }
}

/// [`willow_array_len`] for runtime callers, which are already inside an FFI
/// boundary: entering a nested one per length read would repeat the
/// native-frame bookkeeping and unwind guard on every call.
///
/// # Safety
/// Same contract as [`willow_array_len`].
pub(crate) unsafe fn array_len(arr: *mut u8) -> i64 {
    if arr.is_null() {
        raise_with("cannot take the length of a null array");
        return 0;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let len = unsafe { handle_word(arr, H_LEN) };
    if len < 0 {
        raise_with(&format!("malformed array: negative length {len}"));
        return 0;
    }
    len
}

/// Read scalar bits at `index`, zero-extending narrow storage. Callers interpret
/// the bits according to the element type, including signed narrow integers.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// For reference elements this operation also writes the handle's exposure flags.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_get(arr: *mut u8, index: i64) -> i64 {
    if !check_bounds(arr, index) {
        return 0;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { expose_pair_storage(arr) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { load_buffer_slot(handle_buffer(arr), index, handle_word(arr, H_IS_REF)) }
}

/// Write the low element-width bits of `value` at `index`.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// For reference elements, `value` must be null or a current GC payload of the element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_set(arr: *mut u8, index: i64, value: i64) {
    if !check_bounds(arr, index) {
        return;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { expose_pair_storage(arr) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let flags = unsafe { handle_word(arr, H_IS_REF) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let buffer = unsafe { handle_buffer(arr) };
    // SAFETY: The GC word-aligns this live buffer. The index and element width select storage
    // within its capacity.
    unsafe { store_buffer_slot(buffer, index, value, flags) };
}

/// Return the address of the element-width slot at `index`.
///
/// Used by compiler-generated `&xs[i]` / `&mut xs[i]` reference calls. NOTE: the
/// returned address points into the current buffer; a `push` that grows the
/// array reallocates the buffer and invalidates any address taken earlier.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// Use the result only at the element width while the same buffer stays live and stationary.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_element_addr(arr: *mut u8, index: i64) -> *mut u8 {
    if !check_bounds(arr, index) {
        return std::ptr::null_mut();
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { expose_pair_storage(arr) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { element_slot(handle_buffer(arr), index, handle_word(arr, H_IS_REF)) }
}

/// Capture the allocation that currently owns an indexed reference. Unlike
/// the array handle, this allocation remains the same owner after a resize.
/// Generated code roots the returned base and keeps the original index, then
/// recomputes the interior address after any moving collection or suspension.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// Root the returned owner and reload it after collection before computing a slot address.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_reference_owner(arr: *mut u8, index: i64) -> *mut u8 {
    if !check_bounds(arr, index) {
        return std::ptr::null_mut();
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { expose_pair_storage(arr) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { handle_buffer(arr) }
}

/// Exposing a reference slot or accepting externally owned storage forbids
/// transferring pair boxes on the next growth. It does not affect scalar arrays.
unsafe fn expose_pair_storage(arr: *mut u8) {
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let flags = unsafe { handle_word(arr, H_IS_REF) };
    if is_reference(flags) {
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        unsafe { set_handle_word(arr, H_IS_REF, flags | PAIR_STORAGE_EXPOSED) };
    }
}

/// Change allocated logical storage while retaining the stable array handle.
/// `pair_mask` is -1 for word elements, or the GC mask of a two-word slot.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// A nonnegative pair mask requires pair storage with that mask and live boxes in
/// the slots to be popped. Use -1 for ordinary elements.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_resize(arr: *mut u8, length: i64, pair_mask: i64) {
    if arr.is_null() || length < 0 || !(-1..=1).contains(&pair_mask) {
        raise_with("invalid array storage resize");
        return;
    }
    // `Array.push` lowers here once per element: a stack root keeps that path
    // free of the root registry and of a heap-allocated handle.
    let mut root = arr;
    let slot = &raw mut root;
    // SAFETY: The slot storage stays live and stationary through the matching pop, including
    // during collection.
    unsafe { crate::gc::push_root(slot) };
    // SAFETY: This initialized slot stays registered and live until the pop below.
    unsafe { resize_rooted(slot, length, pair_mask) };
    // The removed shadow-stack entry belongs to this operation.
    crate::gc::pop_roots(1);
}

/// # Safety
/// `root` must point to a registered, writable slot holding a live array
/// handle throughout this call. A moving collector can rewrite it at GC points.
unsafe fn resize_rooted(root: *mut *mut u8, length: i64, pair_mask: i64) {
    // SAFETY: The slot stays initialized. Each load runs while the mutator
    // owns the slot and reads the handle left by the most recent collection.
    let arr = || unsafe { std::ptr::read_volatile(root) };
    // Reject impossible requests before incremental growth can allocate or
    // mutate the array. Generated scalar in-capacity resizes stay inline;
    // this check belongs only to their runtime fallback.
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    if buffer_bytes(length, unsafe { handle_word(arr(), H_IS_REF) }).is_none() {
        raise_with(&format!("array capacity too large: {length}"));
        return;
    }
    // SAFETY: Each call reads the current handle from the registered root slot.
    let current_len = || unsafe { array_len(arr()) };
    while current_len() < length {
        let value = if pair_mask < 0 {
            0
        } else {
            // SAFETY: The constructor selects the matching payload layout and initializes its
            // fields before exposing it or reaching a GC point.
            let pair =
                unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, pair_mask as u64) };
            if pair.is_null() {
                return;
            }
            pair as i64
        };
        let previous = current_len();
        array_push(arr(), value, pair_mask >= 0, true);
        if current_len() == previous {
            return;
        }
    }
    while current_len() > length {
        if pair_mask < 0 {
            // SAFETY: arr() reloads the registered handle after any collection. The resize
            // caller supplies the matching element representation.
            unsafe { willow_array_pop(arr()) };
        } else {
            let mut words = [0_i64; 2];
            // SAFETY: The root supplies the current pair array; words is a disjoint two-i64
            // stack array.
            unsafe { willow_array_pop_scalar_pair_into(arr(), words.as_mut_ptr()) };
        }
    }
}

/// Append `value`, growing the buffer (doubling, min 4) when full.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// For reference elements, `value` must be null or a current GC payload of the element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_push(arr: *mut u8, value: i64) {
    array_push(arr, value, false, false);
}

/// Pair boxes are mutable element storage, not shared referents. A captured
/// element reference belongs to the old buffer, so growth copies each pair's
/// bits into independent storage in the new buffer.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// The reference buffer must store GC pair boxes with two aligned, initialized words
/// and the element type's tracing layout. The incoming word must point to such a box.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_push_scalar_pairs(arr: *mut u8, value: i64) {
    array_push(arr, value, true, false);
}

/// Compiler-only ownership transfer: `value` is a freshly boxed inline pair
/// with no storage alias outside this call. Captured element references still
/// force independent copies on growth; the ordinary public entry remains conservative.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// The reference buffer must store GC pair boxes with two aligned, initialized words
/// and the element type's tracing layout. The incoming word must transfer a freshly allocated
/// box of that layout with no other storage aliases.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_push_owned_pair(arr: *mut u8, value: i64) {
    array_push(arr, value, true, true);
}

/// Allocate the grown buffer of `array_push` on the allocation slow path,
/// which may collect. A TLAB-sized buffer stays young like the fast path:
/// a TLAB miss is not survival evidence, and allocating it old would leave
/// only a major cycle to reclaim it. Returns the reloaded handle and value
/// with the buffer, or `None` after raising.
fn grow_rooted(
    mut arr: *mut u8,
    mut value: i64,
    len: i64,
    new_cap: i64,
    flags: i64,
    copy_pairs: bool,
) -> Option<(*mut u8, i64, *mut u8)> {
    // Root the handle and the (possibly reference) value across the buffer
    // allocation, which may trigger a collection. The old buffer stays
    // reachable through the rooted handle. Only root the pushed value when
    // it is a GC pointer — rooting a scalar word (e.g. an i64 like 42) would
    // make the collector treat it as an object pointer and crash. Use the
    // updated root slots after allocation in case the collector moves them.
    let arr_root = crate::gc::GcRootHandle::new(arr);
    let value_root = is_reference(flags).then(|| crate::gc::GcRootHandle::new(value as *mut u8));
    let mut new_buf = match crate::gc::array_buffer_layout_with_prefix(new_cap, flags, 0) {
        Some(layout) => {
            let buffer = crate::gc::alloc_young_layout_slow(layout);
            if buffer.is_null() {
                raise_with("array buffer allocation failed");
            } else {
                // SAFETY: The fresh buffer has a word-aligned length field.
                unsafe { set_buffer_len(buffer, 0) };
            }
            buffer
        }
        None => alloc_buffer(new_cap, flags, 0),
    };
    if new_buf.is_null() {
        return None;
    }
    arr = arr_root.load();
    if copy_pairs {
        let buffer_root = crate::gc::GcRootHandle::new(new_buf);
        for index in 0..len {
            // Reload through the rooted handle on every iteration: cloning
            // can move both buffers and all still-live boxes.
            // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
            let source = unsafe { *buf_slot(handle_buffer(arr), index) };
            let pair = if source == 0 {
                std::ptr::null_mut()
            } else {
                // SAFETY: The managed pair reserves two words at the GC allocator's word
                // alignment.
                let pair = unsafe { copy_scalar_pair(source as *const i64) };
                if pair.is_null() {
                    return None;
                }
                pair
            };
            arr = arr_root.load();
            new_buf = buffer_root.load();
            // SAFETY: The rooted handle owns the source buffer. The destination has capacity for
            // the live elements and the appended slot.
            unsafe {
                initialize_buffer_slot(new_buf, index, pair as i64, 1);
                // Keep each initialized pair visible to GC during the next
                // allocation, while leaving the old buffer unchanged.
                set_buffer_len(new_buf, index + 1);
            }
        }
    }
    if let Some(root) = value_root {
        value = root.load() as i64;
    }
    Some((arr, value, new_buf))
}

fn array_push(mut arr: *mut u8, mut value: i64, copy_pairs: bool, owned_pair: bool) {
    if arr.is_null() {
        raise_with("cannot push to a null array");
        return;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let len = unsafe { handle_word(arr, H_LEN) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let cap = unsafe { handle_word(arr, H_CAP) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let flags = unsafe { handle_word(arr, H_IS_REF) };
    let is_ref = is_reference(flags);

    if len == cap {
        let clone_pairs =
            // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
            copy_pairs && unsafe { handle_word(arr, H_IS_REF) } & PAIR_STORAGE_EXPOSED != 0;
        let new_cap = if cap == 0 { 4 } else { cap.saturating_mul(2) };
        // A buffer that fits the TLAB is bump-allocated young without a GC
        // point, so `arr` and `value` stay valid and need no roots. Cloning
        // exposed pairs can allocate per element and requires the rooted path.
        let young = (!clone_pairs)
            .then(|| crate::gc::array_buffer_layout_with_prefix(new_cap, flags, 0))
            .flatten()
            .and_then(|layout| crate::gc::try_alloc_young([layout]));
        let new_buf = match young {
            Some([buffer]) => buffer,
            None => {
                let Some((moved_arr, moved_value, buffer)) =
                    grow_rooted(arr, value, len, new_cap, flags, clone_pairs)
                else {
                    return;
                };
                (arr, value) = (moved_arr, moved_value);
                buffer
            }
        };
        // SAFETY: The handle owns the old buffer and is current after either allocation path.
        // The new buffer has the same storage flags and room for the old elements plus one.
        unsafe {
            let old_buf = handle_buffer(arr);
            if is_ref && !clone_pairs {
                // The source buffer remains owned by arr throughout this
                // non-safepoint copy. The handle barrier below publishes its
                // deletion to SATB, retaining every copied old edge. A fresh
                // destination has no deleted edges of its own; one young edge
                // per remembered card suffices: a small destination is
                // remembered whole, a large old one per card.
                let mut young_card = None;
                for i in 0..len {
                    let value = crate::gc::load_gc_reference(buf_slot(old_buf, i).cast());
                    crate::gc::store_gc_reference(buf_slot(new_buf, i).cast(), value);
                    let card = i as usize / crate::gc::ARRAY_CARD_SLOTS;
                    if young_card != Some(card) && !value.is_null() {
                        // The loaded edge points to a live object; this copy cannot safepoint.
                        if crate::gc::GcHeader::live_generation(value)
                            == willow_abi::gc_header::GENERATION_YOUNG
                        {
                            young_card = Some(card);
                            write_barrier_array_slot(
                                new_buf,
                                buf_slot(new_buf, i).cast(),
                                std::ptr::null_mut(),
                                value,
                            );
                        }
                    }
                }
            } else if !is_ref && len != 0 {
                // Both buffers have a first element here. Copy the initialized scalar bytes
                // between distinct allocations, with no safepoint before the copy finishes.
                std::ptr::copy_nonoverlapping(
                    element_slot(old_buf, 0, flags),
                    element_slot(new_buf, 0, flags),
                    len as usize * element_width(flags),
                );
            }
            set_buffer_len(new_buf, len);
            write_barrier_object_owner(
                arr,
                old_buf,
                new_buf,
                GcStoreDestination::ContainerInternal as i64,
            );
            set_handle_word(arr, H_BUF, new_buf as i64);
            set_handle_word(arr, H_CAP, new_cap);
            // The old captured buffer keeps its own cloned storage. No view
            // has observed the new buffer yet.
            set_handle_word(arr, H_IS_REF, flags & !PAIR_STORAGE_EXPOSED);
        }
    }
    // SAFETY: Spare capacity and successful young growth reach no safepoint.
    // grow_rooted reloads the handle and any reference value after its last allocation.
    // The current buffer has room at len, and the barriers and stores below cannot safepoint.
    unsafe {
        if !owned_pair {
            expose_pair_storage(arr);
        }
        let buffer = handle_buffer(arr);
        let initialized = buffer_len(buffer);
        let existing = if copy_pairs && len < initialized {
            *buf_slot(buffer, len)
        } else {
            0
        };
        if existing != 0 {
            // Pair pushes supply a GC-aligned box with two initialized words
            // (resize supplies a zeroed two-word box). Pair pop clears both words
            // but keeps the box in the buffer's traced prefix. Thus the nonzero
            // slot still owns live, aligned storage of the same pair layout.
            // Reusing it preserves outstanding element references.
            let source = value as *const i64;
            let target = existing as *mut i64;
            let mask = pair_ref_mask(target);
            debug_assert_eq!(
                mask,
                pair_ref_mask(source),
                "array pair layout must be stable"
            );
            store_pair(target, source.read(), source.add(1).read(), mask);
        } else if len < initialized {
            store_buffer_slot(buffer, len, value, flags);
        } else {
            initialize_buffer_slot(buffer, len, value, flags);
        }
        // The traced prefix is a high-water mark (see `willow_array_pop`).
        set_buffer_len(buffer, initialized.max(len + 1));
        set_handle_word(arr, H_LEN, len + 1);
    }
}

/// Remove and return the last element. Aborts on an empty array. The freed slot
/// is nulled so a popped reference can be reclaimed.
///
/// The buffer's traced prefix is not shrunk: it is a high-water mark of
/// initialized slots. A `&mut` element reference keeps the buffer alive as its
/// cell base and may store into the slot after the pop; the
/// store's barrier only remembers the buffer, so the slot must stay inside the
/// traced prefix for its referent to be kept and relocated. Tracing costs
/// O(high-water) <= capacity, and a value stored through such a reference is
/// retained until the slot is overwritten or the buffer dies.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_pop(arr: *mut u8) -> i64 {
    if arr.is_null() {
        raise_with("cannot pop from a null array");
        return 0;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let len = unsafe { handle_word(arr, H_LEN) };
    if len == 0 {
        raise_with("cannot pop from an empty array");
        return 0;
    }
    let last = len - 1;
    // SAFETY: The checked positive length selects an initialized last slot in the handle's live
    // buffer.
    unsafe {
        let buffer = handle_buffer(arr);
        let flags = handle_word(arr, H_IS_REF);
        let value = load_buffer_slot(buffer, last, flags);
        store_buffer_slot(buffer, last, 0, flags); // allow the GC to reclaim it
        set_handle_word(arr, H_LEN, last);
        value
    }
}

/// Pop pair words into caller-owned storage without returning an alias to
/// mutable element storage. The box stays in its buffer slot and remains traced
/// until that buffer dies, so references captured before later arguments (or
/// already held by a callee) survive removal and observe a subsequent push.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// The reference buffer must store GC pair boxes with two aligned, initialized words
/// and the element type's tracing layout. A populated last slot must contain a non-null box.
/// Even for an empty or null array, `out` must exclusively address two consecutive,
/// aligned writable i64 words disjoint from the array and its elements.
///
/// ```compile_fail,E0133
/// let mut words = [0_i64; 2];
/// willow_runtime::array::willow_array_pop_scalar_pair_into(std::ptr::null_mut(), words.as_mut_ptr());
/// ```
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_pop_scalar_pair_into(arr: *mut u8, out: *mut i64) {
    // SAFETY: The caller lends two consecutive writable i64 words even on the error path.
    unsafe {
        out.write(0);
        out.add(1).write(0);
    }
    if arr.is_null() {
        raise_with("cannot pop from a null array");
        return;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let len = unsafe { handle_word(arr, H_LEN) };
    if len == 0 {
        raise_with("cannot pop from an empty array");
        return;
    }
    // SAFETY: The last slot owns a live two-word GC pair of the declared layout. Both
    // initialized words can be copied to the disjoint output before the box is cleared.
    unsafe {
        let pair = *buf_slot(handle_buffer(arr), len - 1) as *mut i64;
        out.write(pair.read());
        out.add(1).write(pair.add(1).read());
        // Match ordinary slot clearing, while retaining the slot's allocation.
        store_pair(pair, 0, 0, pair_ref_mask(pair));
        set_handle_word(arr, H_LEN, len - 1);
    }
}

fn check_bounds(arr: *mut u8, index: i64) -> bool {
    crate::observation::record(crate::observation::Event::ArrayBoundsChecks, 1);
    if arr.is_null() {
        raise_with("cannot index a null array");
        return false;
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let len = unsafe { handle_word(arr, H_LEN) };
    if index < 0 || index >= len {
        raise_with(&format!(
            "array index out of bounds: the length is {len} but the index is {index}"
        ));
        return false;
    }
    true
}

/// Raise a recoverable language fault and let the generated caller branch
/// before observing the neutral return value.
fn raise_with(message: &str) {
    crate::panic_context::raise_language_message(message);
}

/// # Safety
/// For the string kind, a nonzero word must denote a current immutable WillowString.
pub(crate) unsafe fn element_word_to_string(word: i64, kind: i64) -> String {
    use willow_abi::collection_element as element;
    match kind {
        element::I8 => (word as i8).to_string(),
        element::I16 => (word as i16).to_string(),
        element::I32 => (word as i32).to_string(),
        element::U8 => (word as u8).to_string(),
        element::U16 => (word as u16).to_string(),
        element::U32 => (word as u32).to_string(),
        element::U64 => (word as u64).to_string(),
        element::CHAR => u32::try_from(word)
            .ok()
            .and_then(char::from_u32)
            .unwrap_or_else(|| crate::failure::fatal_invariant("invalid collection character"))
            .to_string(),
        element::F64 => crate::math::format_f64_shortest(f64::from_bits(word as u64)),
        element::BOOL => if word != 0 { "true" } else { "false" }.to_string(),
        element::STRING => {
            // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
            let s = unsafe { crate::string::willow_string_as_str(word as *const u8) };
            format!("{s:?}")
        }
        _ => word.to_string(),
    }
}

/// Debug display of a whole array: `[1, 2, 3]` (strings quoted, f64 shortest
/// round-trip). `elem_kind` uses the shared `collection_element` tags.
/// Returns a newly allocated WillowString.
///
/// # Safety
/// A non-null `arr` must be a current, live Willow array handle with its initialized
/// backing buffer. Exclude conflicting accesses for the duration of this operation.
/// `elem_kind` must match the stored words. String elements must be null or live WillowStrings.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_to_string(arr: *mut u8, elem_kind: i64) -> *mut u8 {
    if arr.is_null() {
        raise_with("cannot convert a null array to String");
        return std::ptr::null_mut();
    }
    // SAFETY: The caller supplies a live array with this element kind.
    let len = unsafe { array_len(arr) };
    let mut out = String::from("[");
    for index in 0..len {
        if index > 0 {
            out.push_str(", ");
        }
        // SAFETY: No GC point intervenes while formatting. The word read at this
        // index has the declared kind, including a live or null string pointer.
        unsafe {
            out.push_str(&element_word_to_string(
                willow_array_get(arr, index),
                elem_kind,
            ))
        };
    }
    out.push(']');
    crate::string::willow_string_from_str(&out)
}

#[cfg(test)]
#[path = "array/packed_tests.rs"]
mod packed_tests;

/// Read an initialized display element without exposing or allocating storage.
/// # Safety
/// The handle and index must be live and in bounds, with preemption excluded.
pub(crate) unsafe fn display_word(arr: *mut u8, index: i64) -> i64 {
    // SAFETY: Caller supplies a live in-bounds handle under a no-poll guard.
    unsafe { load_buffer_slot(handle_buffer(arr), index, handle_word(arr, H_IS_REF)) }
}

#[cfg(test)]
mod tests;
