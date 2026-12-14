//! Versioned explicit adapter ABI. Pointer arguments are borrowed live native
//! executor/source/subscription handles (or null for validation); outputs are
//! writable. Future identities are generation checked, including after release.
//! Box releases for other handle kinds must not race borrows of those boxes. User factories are emitted by export_future_adapter!;
//! callers must never pass Rust layouts or managed addresses as wire values.
use super::*;
use std::ffi::c_void;
use willow_abi::callback::View;

/// Generated creation entry point. It contains all factory panics, owns a copy
/// of input, and proves the concrete Send bound when advertised by metadata.
pub type Create = unsafe extern "C" fn(*const Executor, View, *mut Token) -> Status;

/// # Safety
/// Executor is live, input readable, out writable; create is a matching generated adapter.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_create_v1(
    executor: *const Executor,
    descriptor: Descriptor,
    create: Create,
    input: View,
    out: *mut Token,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: caller supplies writable output.
    unsafe {
        out.write(Token::default());
    }
    if descriptor.revision != REVISION || !matches!(descriptor.affinity, SEND | LOCAL) {
        return Status::InvalidMetadata;
    }
    if executor.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: matching generated factory and forwarded native pointer contracts.
    let status = unsafe { create(executor, input, out) };
    if status == Status::Ready {
        // SAFETY: successful generated adapter initialized an identity in this executor.
        let id = unsafe { *out };
        // SAFETY: caller retains the executor for this call.
        let executor = unsafe { &*executor };
        let actual = recover_lock(executor.wire_handles.lock())
            .get(&key(id))
            .map(Handle::descriptor);
        if actual != Some(descriptor) {
            let handle = recover_lock(executor.wire_handles.lock()).remove(&key(id));
            drop(handle);
            // SAFETY: writable output, rejected ownership has been released.
            unsafe {
                out.write(Token::default());
            }
            return Status::InvalidMetadata;
        }
    }
    status
}
/// Implementation helper for generated adapters; closure is called only on the owner.
///
/// # Safety
/// Executor is live, input native bytes are readable and out is writable.
pub unsafe fn create(
    executor: *const Executor,
    input: View,
    out: *mut Token,
    factory: impl FnOnce(&Executor, Value) -> Result<Handle, Status>,
) -> Status {
    // Exported adapters are expanded in other crates, which cannot apply the
    // runtime-internal `ffi_boundary` attribute; this call is their boundary.
    // SAFETY: the caller's contract is forwarded unchanged.
    crate::failure::ffi_boundary("willow_future_adapter_create", || unsafe {
        create_unguarded(executor, input, out, factory)
    })
}

/// # Safety
/// Same contract as [`create`].
unsafe fn create_unguarded(
    executor: *const Executor,
    input: View,
    out: *mut Token,
    factory: impl FnOnce(&Executor, Value) -> Result<Handle, Status>,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: initialize the caller's output on every failure path.
    unsafe {
        out.write(Token::default());
    }
    if executor.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: native executor borrowed for this call.
    let executor = unsafe { &*executor };
    if !executor.owner() {
        return Status::InvalidState;
    }
    // SAFETY: input lends only native bytes for this call.
    let Ok(input) = (unsafe { crate::callbacks::wire::copy(input) }) else {
        return Status::InvalidMetadata;
    };
    match factory(executor, input) {
        Ok(handle) => {
            let id = handle.identity();
            recover_lock(executor.wire_handles.lock()).insert(key(id), handle);
            // SAFETY: transfer a generation-checked native identity, never a Rust address.
            unsafe {
                out.write(id);
            }
            Status::Ready
        }
        Err(status) => status,
    }
}
fn output(outcome: Outcome, out: *mut *mut c_void) -> Status {
    let status = outcome.status();
    let value = match outcome {
        Outcome::Ready(value) => Some(value),
        Outcome::Failed(message) => Some(Value::String(message)),
        _ => None,
    };
    // SAFETY: all callers validate their writable output; owned values use the
    // existing callback value view/release ABI and contain no managed pointers.
    unsafe {
        out.write(value.map_or(std::ptr::null_mut(), |v| Box::into_raw(Box::new(v)).cast()));
    }
    status
}
/// # Safety
/// Executor and handle are live; output is writable and receives an owned value.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_poll_v1(
    executor: *const Executor,
    handle: Token,
    out: *mut *mut c_void,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    if executor.is_null() {
        return output(Outcome::InvalidHandle, out);
    }
    // SAFETY: borrowed live executor. Identity validation precedes future access.
    output(unsafe { (&*executor).poll_id(handle) }, out)
}
/// # Safety
/// Executor is live, identity/output writable. Pending with a zero identity means idle.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_drive_v1(
    executor: *const Executor,
    identity: *mut Token,
    out: *mut *mut c_void,
) -> Status {
    if executor.is_null() || identity.is_null() || out.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: caller lends the executor and writable identity.
    unsafe {
        identity.write(Token::default());
    }
    // SAFETY: live native executor.
    let executor = unsafe { &*executor };
    if !executor.owner() || executor.active.get() || NOTIFYING.get() {
        return output(Outcome::InvalidState, out);
    }
    if let Some((id, result)) = executor.drive_one() {
        // SAFETY: writable identity.
        unsafe {
            identity.write(id);
        }
        output(result, out)
    } else {
        output(Outcome::Pending, out)
    }
}
/// # Safety
/// executor is live for this call; handle is a copied native identity.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_cancel_v1(
    executor: *const Executor,
    handle: Token,
) -> Status {
    if executor.is_null() {
        return Status::InvalidHandle;
    }
    // SAFETY: only the executor's thread-safe lease registry is accessed here.
    let executor = unsafe { &*executor };
    let lease = recover_lock(executor.wire_handles.lock())
        .get(&key(handle))
        .cloned();
    let Some(lease) = lease else {
        return Status::InvalidHandle;
    };
    lease.cancel();
    Status::Ready
}
/// # Safety
/// executor is live. Release invalidates this identity; repeated releases reject.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_release_v1(
    executor: *const Executor,
    handle: Token,
) -> Status {
    if executor.is_null() {
        return Status::InvalidHandle;
    }
    // SAFETY: only the executor's thread-safe lease registry is accessed here.
    let executor = unsafe { &*executor };
    let lease = {
        let mut handles = recover_lock(executor.wire_handles.lock());
        let lease = handles.remove(&key(handle));
        storage::compact(&mut handles);
        lease
    };
    if lease.is_none() {
        return Status::InvalidHandle;
    }
    executor.core.signal(handle, true, true);
    drop(lease);
    Status::Ready
}
/// # Safety
/// out is writable; notification obeys its native retain/release contract and
/// only schedules owner work. A retained context outlives racing notifications.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_executor_v1(
    notification: willow_abi::future_task::Notification,
    out: *mut *mut Executor,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    (notification.retain)(notification.context);
    let notification = Arc::new(ForeignWake(notification));
    // SAFETY: transfer one owner-thread executor allocation. The retained native
    // context also survives a wake already in flight during owner shutdown.
    unsafe {
        out.write(Box::into_raw(Box::new(Executor::new(move || {
            notification.wake_by_ref()
        }))));
    }
    Status::Ready
}
/// # Safety
/// executor is owned and called on its owner, with no active borrowed calls.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_future_executor_release_v1(executor: *mut Executor) -> Status {
    if executor.is_null() {
        return Status::InvalidHandle;
    }
    // SAFETY: inspect owner/reentrancy before consuming the caller's executor.
    let owner = unsafe { &*executor };
    if !owner.owner() || owner.active.get() || NOTIFYING.get() {
        return Status::InvalidState;
    }
    let status = owner
        .shutdown()
        .map_or_else(|status| status, |()| Status::Ready);
    // SAFETY: caller transfers ownership on the verified owner thread; shutdown
    // already drained all futures, including after a recoverable destructor panic.
    unsafe {
        drop(Box::from_raw(executor));
    }
    status
}
/// # Safety
/// source is live, input readable; error is 0 for a value, 1 for a string failure.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_complete_v1(
    source: *const CompletionSource,
    input: View,
    error: u32,
) -> Status {
    if source.is_null() {
        return Status::InvalidHandle;
    }
    // SAFETY: caller lends native input.
    let Ok(value) = (unsafe { crate::callbacks::wire::copy(input) }) else {
        return Status::InvalidMetadata;
    };
    let result = match (error, value) {
        (0, value) => Ok(value),
        (1, Value::String(error)) => Err(error),
        _ => return Status::InvalidMetadata,
    };
    // SAFETY: live completion source, thread-safe publication.
    unsafe { (&*source).complete(result) }.map_or_else(|s| s, |()| Status::Ready)
}

/// Native subscription handle serializes C pollers without blocking a worker.
pub struct Subscription(Mutex<TaskFuture>);
struct ForeignWake(willow_abi::future_task::Notification);
impl Wake for ForeignWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        (self.0.wake)(self.0.context);
    }
}
impl Drop for ForeignWake {
    fn drop(&mut self) {
        (self.0.release)(self.0.context);
    }
}
/// # Safety
/// out is writable. Exclusive cancellation must enqueue cancellation of task;
/// the function is nonblocking and remains valid for the source lifetime.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_source_v1(
    exclusive: u32,
    task: u64,
    cancel: extern "C" fn(u64),
    out: *mut *mut CompletionSource,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: clear writable output even on metadata rejection.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    let source = match exclusive {
        0 => CompletionSource::shared(),
        1 => CompletionSource::exclusive(move || cancel(task)),
        _ => return Status::InvalidMetadata,
    };
    // SAFETY: transfer native owned source.
    unsafe {
        out.write(Box::into_raw(Box::new(source)));
    }
    Status::Ready
}
/// # Safety
/// source is live, out writable. Each successful call transfers one subscription.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_subscribe_v1(
    source: *const CompletionSource,
    out: *mut *mut Subscription,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    // SAFETY: writable output.
    unsafe {
        out.write(std::ptr::null_mut());
    }
    if source.is_null() {
        return Status::InvalidHandle;
    }
    // SAFETY: live source; registration is serialized internally.
    match unsafe { (&*source).subscribe() } {
        Ok(future) => {
            // SAFETY: transfer native subscription.
            unsafe {
                out.write(Box::into_raw(Box::new(Subscription(Mutex::new(future)))));
            }
            Status::Ready
        }
        Err(status) => status,
    }
}
/// # Safety
/// subscription is live, out writable, and notification obeys its native ownership contract.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_poll_v1(
    subscription: *const Subscription,
    notification: willow_abi::future_task::Notification,
    out: *mut *mut c_void,
) -> Status {
    if out.is_null() {
        return Status::InvalidState;
    }
    if subscription.is_null() {
        return output(Outcome::InvalidHandle, out);
    }
    (notification.retain)(notification.context);
    let waker = Waker::from(Arc::new(ForeignWake(notification)));
    // SAFETY: live subscription; no wait for another poller's ownership.
    let Some(mut future) =
        willow_abi::sync::recover_try_lock(unsafe { &*subscription }.0.try_lock())
    else {
        return output(Outcome::InvalidState, out);
    };
    if future.consumed {
        return output(Outcome::InvalidState, out);
    }
    let outcome = match Pin::new(&mut *future).poll(&mut Context::from_waker(&waker)) {
        Poll::Pending => Outcome::Pending,
        Poll::Ready(Ok(value)) => Outcome::Ready(value),
        Poll::Ready(Err(error)) => Outcome::Failed(error),
    };
    output(outcome, out)
}
/// # Safety
/// source owns one source allocation (or null); no active borrowed calls remain.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_source_release_v1(source: *mut CompletionSource) {
    if !source.is_null() {
        // SAFETY: consume this source box once, closing retained subscriptions.
        unsafe {
            drop(Box::from_raw(source));
        }
    }
}
/// # Safety
/// subscription owns one allocation (or null); no active borrowed calls remain.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_release_v1(subscription: *mut Subscription) {
    if !subscription.is_null() {
        // SAFETY: consume once; only exclusive pending subscriptions cancel.
        unsafe {
            drop(Box::from_raw(subscription));
        }
    }
}
