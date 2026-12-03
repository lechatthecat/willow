//! Function values that capture nothing.
//!
//! Every Willow function value is a managed object whose word 0 is its code
//! address (bit 0 tags a body that may raise) and followed by init/spawn entries, a capability word and its
//! captures. A named function or a capture-free lambda has no captures, so all
//! its uses can share one permanently rooted, never-moving object, built once
//! per runtime in compiler-owned static storage, as a string literal is.

use std::sync::atomic::AtomicPtr;

use crate::gc::{GcObjectKind, willow_alloc_with_layout};

/// Retrieve the shared function value for `code`, building it on first use.
///
/// # Safety
/// The slot must be valid for atomic reads and writes for the process lifetime,
/// initially null, and dedicated to the same tagged function address in one
/// runtime until quiescent reset. Only initialization and reset may publish
/// values. The function must remain callable for the lifetime of the object.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_function_value_slot(
    slot: *const AtomicPtr<u8>,
    code: *const u8,
    init: *const u8,
    spawn: *const u8,
    capability: u64,
) -> *mut u8 {
    // SAFETY: compiler-generated writable static slot obeys the contract above.
    let slot: &'static AtomicPtr<u8> = unsafe { &*slot };
    let allocate = || {
        let word = willow_abi::storage_word_bytes(std::mem::size_of::<usize>() as u32);
        // Old-space allocation: the object never moves, so the slot may keep
        // its raw address across collections.
        // SAFETY: The requested layout describes the initialized words of this object and its
        // type’s tracing or finalization contract.
        let object = unsafe {
            willow_alloc_with_layout(
                GcObjectKind::Closure,
                0,
                i64::from(word * willow_abi::dispatch_layout::CALLABLE_WORDS),
                0,
            )
        };
        if !object.is_null() {
            // SAFETY: The GC word-aligns the allocation and reserves four words for
            // native, initialization, publication entries and capability.
            unsafe {
                let entries = object as *mut *const u8;
                entries.write(code);
                entries.add(1).write(init);
                entries.add(2).write(spawn);
                object
                    .cast::<u64>()
                    .add(willow_abi::dispatch_layout::CAPABILITY_WORD as usize)
                    .write(capability);
            };
        }
        object
    };
    // SAFETY: This dedicated static slot publishes only the freshly allocated
    // old-space closure for this code word and is cleared at quiescent reset.
    unsafe { crate::string::initialize_rooted_slot(slot, allocate) }
}
