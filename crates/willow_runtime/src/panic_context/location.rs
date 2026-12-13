//! Source metadata supplied only after a generated call actually raises.
use super::*;

/// Fill the innermost unlocated panic before generated cleanup can recover it.
/// Explicit panic locations and locations supplied by deeper callees win.
///
/// # Safety
/// `file` must name `file_len` immutable readable UTF-8 bytes for this call. The
/// compiler passes static UTF-8 data; it need not be a managed Willow string.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_panic_locate(
    file: *const u8,
    file_len: i64,
    line: i64,
    column: i64,
) {
    if file.is_null() || file_len <= 0 {
        return;
    }
    let context = require_current_context();
    let info = {
        let state = context.lock();
        let Some(record) = state.as_ref().and_then(|state| state.active.last()) else {
            return;
        };
        let info = record.info as *mut u8;
        // SAFETY: active records retain their initialized PanicInfo as runtime roots.
        if !unsafe { panic_info_file(info) }.is_empty() {
            return;
        }
        crate::gc::GcRootHandle::new(info)
    };
    // SAFETY: the ABI caller provides this immutable byte range through the copy.
    let filename = unsafe { willow_string_alloc(file, file_len) };
    let info = info.load();
    // SAFETY: info is a rooted PanicInfo; filename is a newly allocated String.
    // No allocation intervenes before its traced-field publication.
    unsafe {
        let fields = info.cast::<PanicInfoPayload>();
        crate::gc::willow_gc_write_barrier(
            info,
            (*fields).file,
            filename,
            crate::gc::GcStoreDestination::ObjectField as i64,
        );
        crate::gc::store_gc_reference(&raw mut (*fields).file, filename);
        (*fields).line = line.max(0);
        (*fields).column = column.max(0);
    }
    // Render once at the originating fault, before cleanup/propagation removes
    // its task frames. Callers subsequently see a located record and return.
    // SAFETY: the rooted record owns its filename throughout this non-GC work.
    let filename = unsafe { panic_info_file(info) };
    let call_stack = crate::stack_trace::panic_call_stack_text(
        filename,
        line.max(0) as usize,
        column.max(0) as usize,
    );
    let async_stack = crate::scheduler::async_chain_text();
    if let Some(record) = context
        .lock()
        .as_mut()
        .and_then(|state| state.active.last_mut())
    {
        record.call_stack = call_stack.into();
        record.async_stack = async_stack.into();
    }
}
