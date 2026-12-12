//! C adapter API. Opaque handles are returned as owned boxes. Clone a token
//! before sharing ownership, and release each box exactly once. Calls borrowing
//! a handle must finish before its owner releases it. Request poll/cancel may
//! race; a result is transferred to at most one poller. Every entry point has a
//! fatal-invariant unwind boundary, while adapter Rust panics are caught by the
//! Rust adapter layer before entering C. No legacy bridge symbol is changed.
use super::*;
use abi::View;

/// Compiler-side trampoline. Runs only on a registered scheduler mutator.
/// It obeys managed root/safepoint rules and contains Rust panics itself. The
/// input borrows native bytes only for the call. The output transfers a box
/// created by value_new, even on an error; null means no output.
pub type Invoke = unsafe extern "C" fn(*mut u8, View, *mut *mut c_void) -> u32;

pub(crate) unsafe fn copy(view: View) -> Result<Value, Status> {
    match view.schema {
        abi::UNIT => Ok(Value::Unit),
        abi::I64 => Ok(Value::I64(view.scalar)),
        abi::STRING | abi::BYTES => {
            if view.len > isize::MAX as usize || (view.len != 0 && view.data.is_null()) {
                return Err(Status::SchemaMismatch);
            }
            let bytes = if view.len == 0 {
                &[]
            } else {
                // SAFETY: the ABI caller lends initialized native bytes for this call.
                unsafe { std::slice::from_raw_parts(view.data, view.len) }
            };
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(bytes.len())
                .map_err(|_| Status::ResourceExhausted)?;
            owned.extend_from_slice(bytes);
            if view.schema == abi::STRING {
                String::from_utf8(owned)
                    .map(Value::String)
                    .map_err(|_| Status::SchemaMismatch)
            } else {
                Ok(Value::Bytes(owned))
            }
        }
        _ => Err(Status::SchemaMismatch),
    }
}
fn view(value: &Value) -> View {
    let bytes = match value {
        Value::String(s) => s.as_bytes(),
        Value::Bytes(b) => b,
        _ => &[],
    };
    View {
        schema: value.schema(),
        scalar: if let Value::I64(n) = value { *n } else { 0 },
        data: bytes.as_ptr(),
        len: bytes.len(),
    }
}

pub(super) unsafe fn invoke_adapter(
    invoke: Invoke,
    environment: &Environment<'_>,
    value: Value,
) -> Result<Value, String> {
    let mut output = std::ptr::null_mut();
    // SAFETY: registration binds the trampoline; native input outlives the call.
    let status = unsafe { invoke(environment.load(), view(&value), &mut output) };
    let result = if output.is_null() {
        Value::Unit
    } else {
        // SAFETY: trampoline transfers exactly one value_new allocation.
        *unsafe { Box::from_raw(output.cast::<Value>()) }
    };
    if status == Status::Accepted as u32 {
        Ok(result)
    } else {
        Err(if let Value::String(message) = result {
            message
        } else {
            "Callback failed".into()
        })
    }
}

/// # Safety
/// `out` is writable; input bytes are readable native storage for this call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_value_new(input: View, out: *mut *mut c_void) -> Status {
    if out.is_null() {
        return Status::SchemaMismatch;
    }
    // SAFETY: writable output provided by caller.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    // SAFETY: forwarded input lifetime contract.
    match unsafe { copy(input) } {
        Ok(value) => {
            // SAFETY: writable output receives uniquely owned box.
            unsafe {
                out.write(Box::into_raw(Box::new(value)).cast());
            }
            Status::Accepted
        }
        Err(status) => status,
    }
}
/// # Safety
/// `value` owns one value_new or successful request-poll result, or is null.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_value_release(value: *mut c_void) {
    if !value.is_null() {
        // SAFETY: consume the transferred box exactly once.
        unsafe {
            drop(Box::from_raw(value.cast::<Value>()));
        }
    }
}
/// # Safety
/// `value` is live and `out` writable. Returned bytes borrow value until release.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_value_view(
    value: *const c_void,
    out: *mut View,
) -> Status {
    if value.is_null() || out.is_null() {
        return Status::SchemaMismatch;
    }
    // SAFETY: the caller retains the value and writable output for this call.
    unsafe {
        out.write(view(&*value.cast::<Value>()));
    }
    Status::Accepted
}
/// # Safety
/// `out` is writable. Call on a registered mutator and retain its scheduler drive.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_scheduler_new(
    capacity: usize,
    out: *mut *mut Scheduler,
) -> Status {
    if out.is_null() {
        return Status::SchemaMismatch;
    }
    // SAFETY: writable output.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    match Scheduler::new(capacity) {
        Ok(scheduler) => {
            // SAFETY: transfer one owned scheduler box.
            unsafe {
                out.write(Box::into_raw(Box::new(scheduler)));
            }
            Status::Accepted
        }
        Err(status) => status,
    }
}
/// # Safety
/// `scheduler` is live and `out` writable.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_descriptor(
    scheduler: *const Scheduler,
    argument: u32,
    result: u32,
    capability: u32,
    out: *mut Descriptor,
) -> Status {
    if scheduler.is_null() || out.is_null() {
        return Status::SchemaMismatch;
    }
    // SAFETY: caller retains the scheduler and output.
    let descriptor = unsafe { (&*scheduler).descriptor(argument, result, capability) };
    if !valid_descriptor(descriptor, descriptor.scheduler) {
        return Status::SchemaMismatch;
    }
    // SAFETY: writable output.
    unsafe {
        out.write(descriptor);
    }
    Status::Accepted
}
/// # Safety
/// Same managed environment/adapter contract as Scheduler::register. All
/// pointers are live for the call; out receives one owned native token.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_register(
    scheduler: *const Scheduler,
    descriptor: Descriptor,
    environment: *mut u8,
    invoke: Invoke,
    out: *mut *mut Token,
) -> Status {
    if scheduler.is_null() || out.is_null() {
        return Status::SchemaMismatch;
    }
    // SAFETY: caller provides writable output and a live scheduler.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    // SAFETY: scheduler is retained throughout registration.
    match unsafe { &*scheduler }.register_inner(descriptor, environment, Invoker::Wire(invoke)) {
        Ok(token) => {
            // SAFETY: transfer owned token to writable output.
            unsafe {
                out.write(Box::into_raw(Box::new(token)));
            }
            Status::Accepted
        }
        Err(status) => status,
    }
}
/// # Safety
/// token is live and out writable; the clone has independent box ownership.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_clone(
    token: *const Token,
    out: *mut *mut Token,
) -> Status {
    if token.is_null() || out.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: borrow input and transfer a fresh owned clone.
    unsafe {
        out.write(Box::into_raw(Box::new((&*token).clone())));
    }
    Status::Accepted
}
/// # Safety
/// token is live; concurrent operations retain independent token ownership.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_close(token: *const Token) -> Status {
    if token.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: caller retains token for this borrow.
    unsafe { &*token }.close()
}
/// # Safety
/// token is a uniquely owned box returned by register/clone, or null.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_release(token: *mut Token) {
    if !token.is_null() {
        // SAFETY: consume unique token box once.
        unsafe {
            drop(Box::from_raw(token));
        }
    }
}
/// # Safety
/// token is live, input bytes readable. Admission copies the bytes.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_notify(token: *const Token, input: View) -> Status {
    if token.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: caller retains input bytes and token for the call.
    match unsafe { copy(input) } {
        // SAFETY: caller retains the token during this admission.
        Ok(value) => unsafe { &*token }.notify(value),
        Err(status) => status,
    }
}
/// # Safety
/// token is live, input bytes readable, out writable. Admission copies bytes.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_request(
    token: *const Token,
    input: View,
    out: *mut *mut Request,
) -> Status {
    if token.is_null() || out.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: caller supplies writable output.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    // SAFETY: caller retains readable input bytes and token.
    let value = match unsafe { copy(input) } {
        Ok(value) => value,
        Err(status) => return status,
    };
    // SAFETY: live borrowed token.
    match unsafe { &*token }.request(value) {
        Ok(request) => {
            // SAFETY: transfer uniquely owned request box.
            unsafe {
                out.write(Box::into_raw(Box::new(request)));
            }
            Status::Accepted
        }
        Err(status) => status,
    }
}
/// # Safety
/// request is live and out writable. Terminal result or error message transfers
/// an owned value box, released by value_release. Pending/Consumed return null.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_poll(
    request: *const Request,
    out: *mut *mut c_void,
) -> Status {
    if request.is_null() || out.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: writable output and live request retained by caller.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    // SAFETY: borrowed request stays live.
    let (status, value) = match unsafe { &*request }.poll() {
        Ok(value) => (Status::Accepted, Some(value)),
        Err(error) => (
            error.status,
            (!error.message.is_empty()).then_some(Value::String(error.message)),
        ),
    };
    if let Some(value) = value {
        // SAFETY: transfer uniquely owned native result.
        unsafe {
            out.write(Box::into_raw(Box::new(value)).cast());
        }
    }
    status
}
/// # Safety
/// request remains live for the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_cancel(request: *const Request) -> Status {
    if request.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: retained request.
    if unsafe { &*request }.cancel() {
        Status::Cancelled
    } else {
        Status::Closed
    }
}
/// # Safety
/// request owns one box returned by callback_request, or is null.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_request_release(request: *mut Request) {
    if !request.is_null() {
        // SAFETY: consume unique request box once, cancelling if necessary.
        unsafe {
            drop(Box::from_raw(request));
        }
    }
}
/// # Safety
/// scheduler is live. Calling on a worker closes admission but returns WouldBlock.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_shutdown(scheduler: *const Scheduler) -> Status {
    if scheduler.is_null() {
        return Status::InvalidCallback;
    }
    // SAFETY: borrowed scheduler stays live.
    unsafe { &*scheduler }.shutdown()
}
/// # Safety
/// scheduler owns one box from scheduler_new, or is null. Drive its scheduler
/// through dispatcher completion before ending the runtime's execution lifetime.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_callback_scheduler_release(scheduler: *mut Scheduler) {
    if !scheduler.is_null() {
        // SAFETY: consume the owned scheduler box once.
        unsafe {
            drop(Box::from_raw(scheduler));
        }
    }
}
