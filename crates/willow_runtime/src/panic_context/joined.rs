//! Cold task-owned panic storage. Successful tasks allocate no panic payload.
use super::*;
use std::ffi::c_void;
use willow_abi::{async_frame, continuation_frame as abi, frame_status};

/// # Safety
/// The compiler frame is initialized and exclusively owned before publication.
pub(crate) unsafe fn mark(frame: *mut c_void) {
    // SAFETY: The unpublished frame has the initialized ABI status word.
    unsafe { *frame.cast::<i64>().add(2) |= frame_status::JOIN_PANIC };
}

unsafe fn drop_payload(payload: *mut u8) {
    // SAFETY: The collector exclusively owns this initialized, dead Arc payload.
    unsafe { std::ptr::drop_in_place(payload.cast::<Arc<PanicContext>>()) };
}

const TYPES: &[crate::gc::NativeGcType] = &[
    // SAFETY: The payload owns an Arc; its context retains all PanicInfo roots.
    unsafe {
        crate::gc::NativeGcType::new(
            willow_abi::runtime_type_ids::JOIN_PANIC_TYPE_ID,
            None,
            Some(drop_payload),
        )
    },
];

/// Retain an escaping compiler-task panic before terminal publication.
/// False for native callbacks and main, which keep their unhandled policy.
/// # Safety
/// A non-null frame is the live frame owned by the terminating poll claim.
pub(crate) unsafe fn retain(frame: *mut c_void) -> bool {
    // SAFETY: Every scheduler frame has the atomic ABI header; null is accepted.
    if unsafe { crate::async_frame::frame_status(frame) } & frame_status::JOIN_PANIC == 0 {
        return false;
    }
    let context = require_current_context();
    assert!(context.active(), "panicked task has no language panic");
    // SAFETY: This registration always describes the Arc payload below.
    unsafe { crate::gc::NativeGcRegistration::JoinPanic.ensure(TYPES) };
    // SAFETY: The allocation is initialized before any later collection point.
    let payload = unsafe {
        crate::gc::willow_alloc_with_layout(
            crate::gc::GcObjectKind::Class,
            willow_abi::runtime_type_ids::JOIN_PANIC_TYPE_ID,
            size_of::<Arc<PanicContext>>() as i64,
            0,
        )
    };
    if payload.is_null() {
        fatal_invariant("joined panic allocation failed");
    }
    // SAFETY: The fresh aligned payload has exactly the Arc layout.
    unsafe { payload.cast::<Arc<PanicContext>>().write(context) };
    let rooted = crate::gc::GcRootHandle::new(payload);
    // SAFETY: JOIN_PANIC identifies a compiler frame with a traced panic slot.
    unsafe {
        let slot = frame
            .cast::<*mut u8>()
            .add(async_frame::HEADER_WORDS as usize + abi::PANIC_SLOT);
        let payload = rooted.load();
        crate::gc::willow_gc_write_barrier(
            frame.cast(),
            std::ptr::null_mut(),
            payload,
            crate::gc::GcStoreDestination::AsyncFrameSlot as i64,
        );
        crate::gc::store_gc_reference(slot, payload);
    }
    true
}

/// Raise the task's retained panic in the joining execution context.
/// # Safety
/// The caller acquired terminal status and keeps the compiler frame alive.
pub(crate) unsafe fn propagate(frame: *mut c_void) {
    // SAFETY: The caller holds the initialized ABI header through this load.
    if unsafe { crate::async_frame::frame_status(frame) } & frame_status::JOIN_PANIC == 0 {
        return;
    }
    // SAFETY: The terminal acquire observes the initialized, traced payload slot.
    let source = unsafe {
        let slot = frame
            .cast::<*mut u8>()
            .add(async_frame::HEADER_WORDS as usize + abi::PANIC_SLOT);
        let payload = crate::gc::load_gc_reference(slot);
        assert!(!payload.is_null(), "panicked task has no retained payload");
        Arc::clone(&*payload.cast::<Arc<PanicContext>>())
    };
    let records = source.diagnostic_records();
    // Register before publishing records, without holding a context mutex across GC.
    for record in &records {
        // SAFETY: The source context retains this nonmoving PanicInfo root.
        unsafe { willow_gc_add_runtime_root(record.info as *mut u8) };
    }
    let target = require_current_context();
    let mut state = target.lock();
    let state = state.get_or_insert_with(Box::default);
    state.active.extend(records);
    target
        .active_depth
        .store(state.active.len(), Ordering::Release);
}
