//! Explicit compiler-owned same-task continuation frames.
//! A suspended chain polls only its innermost frame on each wake.

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use willow_abi::async_frame::HEADER_WORDS;

use crate::stack_trace::{AsyncTaskTrace, async_trace_snapshot, restore_async_trace};
use crate::task::{RUNTIME_POLL_PANICKED, RUNTIME_POLL_READY, RuntimeCancelFn, RuntimePollFn};

/// Driver-internal poll code: a nested frame was entered and is the new top.
pub const RUNTIME_POLL_CALL: i32 = willow_abi::RuntimePollResult::Call as i32;

/// One activation on a task's nested frame stack.
#[derive(Clone, Copy)]
pub(super) struct NestedFrame {
    pub(super) poll: RuntimePollFn,
    frame: *mut c_void,
    pub(super) cancel: Option<RuntimeCancelFn>,
    /// The frame's own cleanup needs a native stack.
    pub(super) native_cleanup: bool,
    pub(super) native_poll: bool,
    /// Diagnostics this frame published when it entered its own callee;
    /// republished when that callee returns and rendered in panic chains.
    trace: Option<AsyncTaskTrace>,
}

/// The nested frames of one task, outermost first. Owned by the frame slot of
/// the task's outermost frame at the active direct-await site.
struct NestedStack {
    /// Diagnostics of the outermost (scheduler-polled) frame at this site.
    root: Option<AsyncTaskTrace>,
    frames: Vec<NestedFrame>,
}

/// Poll the innermost activation without retaining a thread-local pointer
/// across callbacks that may park or migrate a native stack.
///
/// # Safety
/// The nonempty slice pairs each live frame with its poll entry.
unsafe fn poll_top(frames: &[NestedFrame]) -> i32 {
    let top = frames[frames.len() - 1];
    if top.native_poll {
        // Native bodies retain their ABI; only erased/explicit task entry
        // lends a stack, which is returned as soon as the body completes.
        // SAFETY: forwarded caller contract pairs the live frame and poll entry.
        let result = unsafe { super::willow_task_stack_enter(top.poll, top.frame) };
        if result == RUNTIME_POLL_READY || result == RUNTIME_POLL_PANICKED {
            super::willow_task_stack_leave();
        }
        result
    } else {
        // SAFETY: forwarded caller contract pairs the live frame and poll entry.
        unsafe { crate::generated_context::invoke(top.poll as *const (), top.frame) }
    }
}

/// Deepest nested stack any worker has driven since the last reset.
#[cfg(test)]
static OBSERVED_MAX_DEPTH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn take_observed_max_depth() -> usize {
    OBSERVED_MAX_DEPTH.swap(0, Ordering::SeqCst)
}

/// Mark `frame` as running inside another task's poll.
///
/// # Safety
/// `frame` must be a live async frame with an initialized status word.
unsafe fn mark_nested(frame: *mut c_void) {
    // SAFETY: the caller guarantees an initialized frame status word.
    let word = unsafe {
        &*(frame as *mut u8)
            .add(crate::async_frame::ASYNC_FRAME_STATUS_OFFSET)
            .cast::<std::sync::atomic::AtomicI64>()
    };
    word.fetch_or(willow_abi::frame_status::NESTED, Ordering::Relaxed);
}

/// # Safety
/// `frame` must be a live async frame with an initialized status word.
unsafe fn is_nested(frame: *mut c_void) -> bool {
    // SAFETY: the caller guarantees an initialized frame status word.
    (unsafe { crate::async_frame::frame_status(frame) }) & willow_abi::frame_status::NESTED != 0
}

/// Root a frame started nested for as long as it is pending or on a stack.
///
/// The constructor initialized its slots without write barriers; the
/// registration owes the same initial scan a spawned task frame owes, so
/// young referents stored there survive minor and concurrent collections.
fn root_nested(frame: *mut c_void) {
    // SAFETY: only initialized compiler frames enter this driver.
    let owner = unsafe { crate::compiler_frame::owner(frame.cast()) };
    if owner == frame.cast() {
        // SAFETY: the compiler prefix is live and belongs to this task.
        let flags = unsafe {
            &*frame
                .cast::<std::sync::atomic::AtomicUsize>()
                .add(HEADER_WORDS as usize + willow_abi::continuation_frame::FLAGS_SLOT)
        };
        let old = flags.fetch_or(
            willow_abi::continuation_frame::NESTED_ROOT as usize,
            Ordering::Relaxed,
        );
        assert_eq!(
            old & willow_abi::continuation_frame::NESTED_ROOT as usize,
            0
        );
        crate::gc::add_task_frame_root_in(crate::runtime::current(), owner);
    }
}

/// Load an initialized compiler frame's explicit continuation entries.
///
/// # Safety
/// `frame` has the compiler continuation prefix and entries matching its layout.
pub(super) unsafe fn entry_of(frame: *mut c_void) -> NestedFrame {
    use willow_abi::continuation_frame as abi;
    // SAFETY: The caller guarantees this initialized compiler frame layout.
    let read = |slot| unsafe { *frame.cast::<usize>().add(HEADER_WORDS as usize + slot) };
    let poll = read(abi::POLL_SLOT);
    let cancel = read(abi::CANCEL_SLOT);
    NestedFrame {
        // SAFETY: The prefix contains the poll entry paired with this frame.
        poll: unsafe { std::mem::transmute::<usize, RuntimePollFn>(poll) },
        frame,
        // SAFETY: Nonzero cancellation entries have the paired cleanup ABI.
        cancel: (cancel != 0)
            .then(|| unsafe { std::mem::transmute::<usize, RuntimeCancelFn>(cancel) }),
        native_cleanup: cancel != 0 && read(abi::FLAGS_SLOT) & abi::NATIVE_CLEANUP as usize != 0,
        native_poll: read(abi::FLAGS_SLOT) & abi::NATIVE_POLL as usize != 0,
        trace: None,
    }
}

/// Publish an explicitly spawned, fully initialized compiler frame.
///
/// # Safety
/// `frame` is a live initialized compiler continuation frame. Its entries remain callable.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_spawn(frame: *mut c_void) -> i64 {
    // SAFETY: Forwarded compiler frame contract.
    let entry = unsafe { entry_of(frame) };
    // SAFETY: The initialized frame is exclusively owned before publication.
    unsafe { crate::panic_context::joined::mark(frame) };
    // SAFETY: The initialized prefix pairs both callbacks with the live frame.
    unsafe {
        super::task_api::spawn_compiler_frame(
            entry.poll,
            frame,
            entry.cancel,
            entry.native_cleanup,
            entry.native_poll,
        ) as i64
    }
}

/// # Safety
/// `caller` just returned Call with its initialized child recorded in the prefix.
unsafe fn child_entry(caller: *mut c_void) -> NestedFrame {
    // SAFETY: Forwarded explicit Call protocol.
    let child = unsafe {
        *caller
            .cast::<usize>()
            .add(HEADER_WORDS as usize + willow_abi::continuation_frame::CHILD_SLOT)
    };
    assert_ne!(child, 0, "Call without an initialized child frame");
    // SAFETY: The child is rooted by the explicit enter operation.
    unsafe { entry_of(child as *mut c_void) }
}

/// Count `entry` in (`+1`) or out (`-1`) of the current task's frames whose
/// cleanup needs a native stack. Only such frames touch the task record, and
/// only when they join or leave a parked stack: a callee that completes in
/// its first poll is never pushed.
fn count_native_cleanup(entry: &NestedFrame, delta: i32) {
    if !entry.native_cleanup {
        return;
    }
    if let Some(id) = super::current_task_id() {
        super::global_task_table().with_mut(id, |task| {
            task.nested_native_cleanups = task.nested_native_cleanups.saturating_add_signed(delta);
        });
    }
}

/// Push `entry` onto a parked stack.
fn push_entry(stack: &mut NestedStack, entry: NestedFrame) {
    count_native_cleanup(&entry, 1);
    stack.frames.push(entry);
}

/// Pop the top entry of `stack`.
fn pop_entry(stack: &mut NestedStack) -> Option<NestedFrame> {
    let entry = stack.frames.pop()?;
    count_native_cleanup(&entry, -1);
    Some(entry)
}

/// Poll the top of `stack` until it is empty or a frame suspends.
///
/// # Safety
/// Every entry must be a live frame paired with its own poll entry.
unsafe fn drive(stack: &mut NestedStack) -> i32 {
    loop {
        #[cfg(test)]
        OBSERVED_MAX_DEPTH.fetch_max(stack.frames.len(), Ordering::SeqCst);
        let Some(top) = stack.frames.last().copied() else {
            restore_async_trace(stack.root);
            return RUNTIME_POLL_READY;
        };
        // SAFETY: the entry pairs its poll entry with its live frame; the
        // poll does not unwind.
        let result = unsafe { poll_top(&stack.frames) };
        match result {
            RUNTIME_POLL_CALL => {
                // SAFETY: Call is returned only after the caller publishes its child slot.
                let entry = unsafe { child_entry(top.frame) };
                if let Some(caller) = stack.frames.last_mut() {
                    caller.trace = async_trace_snapshot();
                }
                push_entry(stack, entry);
            }
            RUNTIME_POLL_PANICKED => {
                // The panic stays active in the task's panic context; the
                // caller continues it from its direct-await site.
                // SAFETY: the frame is still referenced by its caller's slot.
                unsafe {
                    crate::async_frame::frame_publish_terminal(
                        top.frame,
                        crate::async_frame::WILLOW_FRAME_STATUS_PANICKED,
                    );
                }
                pop_entry(stack);
                let Some(caller) = stack.frames.last() else {
                    crate::panic_context::append_continuation_caller(stack.root);
                    restore_async_trace(stack.root);
                    return RUNTIME_POLL_PANICKED;
                };
                crate::panic_context::append_continuation_caller(caller.trace);
                // The caller reads the panic back from the callee frame's
                // terminal status in its `willow_frame_resume`.
                restore_async_trace(caller.trace);
            }
            RUNTIME_POLL_READY => {
                // Same task: the awaiting frame reads the result slot directly,
                // so no publication or waiter wake is needed.
                // SAFETY: the completed frame is still referenced by its caller's slot.
                unsafe {
                    crate::async_frame::frame_publish_terminal(
                        top.frame,
                        crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
                    );
                }
                pop_entry(stack);
                // The caller retires this activation after consuming its result/status.
                // The caller continues where it entered the callee.
                if let Some(caller) = stack.frames.last() {
                    restore_async_trace(caller.trace);
                }
            }
            other => return other,
        }
    }
}

/// Drive the stack held in `slot`; free it once it runs empty.
///
/// # Safety
/// `slot` must hold null or a stack created by [`willow_frame_enter`].
unsafe fn drive_slot(slot: *mut *mut NestedStack) -> i32 {
    // SAFETY: the slot holds a stack box this module created.
    let stack = unsafe { &mut **slot };
    // SAFETY: entries were pushed by the start/enter protocol.
    let result = unsafe { drive(stack) };
    if result == RUNTIME_POLL_READY || result == RUNTIME_POLL_PANICKED {
        // SAFETY: the box was leaked by `willow_frame_enter` and is released once.
        drop(unsafe { Box::from_raw(*slot) });
        // SAFETY: the slot is the caller's live frame word.
        unsafe { *slot = std::ptr::null_mut() };
    }
    result
}

/// Enter the initialized callee in the caller's task. Nested calls return
/// Call to the outer driver; no constructor matching or implicit spawn exists.
///
/// # Safety
/// `this` and `callee` must be live async frames; `slot` must point to the
/// caller's null, non-GC stack word for this site.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_enter(
    this: *mut c_void,
    slot: *mut *mut c_void,
    callee: *mut c_void,
) -> i32 {
    let slot = slot.cast::<*mut NestedStack>();
    // SAFETY: Caller and callee carry initialized compiler prefixes.
    let entry = unsafe { entry_of(callee) };
    // Root before any poll or publication can reach a collection.
    root_nested(callee);
    // SAFETY: This is the explicit same-task entry, never a spawn probe.
    unsafe {
        mark_nested(callee);
        *this
            .cast::<usize>()
            .add(HEADER_WORDS as usize + willow_abi::continuation_frame::CHILD_SLOT) =
            callee as usize;
    }
    // SAFETY: the caller passes its own live frame.
    if unsafe { is_nested(this) } {
        return RUNTIME_POLL_CALL;
    }
    let root = async_trace_snapshot();
    // A callee that finishes in its first poll never needs a stack, so the
    // common synchronous-completion case allocates nothing.
    // SAFETY: the entry pairs its poll entry with its live frame; the poll
    // does not unwind.
    let first = unsafe { poll_top(std::slice::from_ref(&entry)) };
    if first == RUNTIME_POLL_READY {
        restore_async_trace(root);
        // SAFETY: the completed frame is still referenced by the caller's slot.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                entry.frame,
                crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
            );
        }
        return RUNTIME_POLL_READY;
    }
    if first == RUNTIME_POLL_PANICKED {
        crate::panic_context::append_continuation_caller(root);
        restore_async_trace(root);
        // SAFETY: the frame is still referenced by the caller's slot.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                entry.frame,
                crate::async_frame::WILLOW_FRAME_STATUS_PANICKED,
            );
        }
        // SAFETY: failed activation cleanup finished; the parent reads only status.
        unsafe { crate::compiler_frame::willow_compiler_frame_retire(entry.frame.cast()) };
        return RUNTIME_POLL_PANICKED;
    }
    let mut stack = Box::new(NestedStack {
        root,
        frames: Vec::with_capacity(2),
    });
    push_entry(&mut stack, entry);
    if first != RUNTIME_POLL_CALL {
        // SAFETY: the slot is the caller's live frame word.
        unsafe { *slot = Box::into_raw(stack) };
        return first;
    }
    stack.frames[0].trace = async_trace_snapshot();
    push_entry(
        &mut stack,
        // SAFETY: The first poll returned Call after publishing its explicit child.
        unsafe { child_entry(entry.frame) },
    );
    // SAFETY: the slot is the caller's live frame word.
    unsafe { *slot = Box::into_raw(stack) };
    // SAFETY: the slot now holds the stack created above.
    let result = unsafe { drive_slot(slot) };
    if result == RUNTIME_POLL_PANICKED {
        // SAFETY: the outer caller consumes no result on this failure path.
        unsafe { crate::compiler_frame::willow_compiler_frame_retire(callee.cast()) };
    }
    result
}

/// Resume a direct await after the awaiting frame was re-polled.
///
/// The outermost frame drives its stack; a nested frame is polled again only
/// after its callee was popped, so it reports completion (`1`) or the
/// callee's panic (`4`), read from `callee`'s published terminal status. The
/// panic lives in the frame, not in worker state, so the answer survives a
/// migration between the pop and this resume.
///
/// # Safety
/// `slot` must point to the caller's stack word for this site and `callee`
/// must be the live frame entered there.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_resume(slot: *mut *mut c_void, callee: *mut c_void) -> i32 {
    let slot = slot.cast::<*mut NestedStack>();
    // SAFETY: the slot is the caller's live frame word.
    if unsafe { (*slot).is_null() } {
        // SAFETY: the caller passes the live callee frame of this site.
        let status = unsafe { crate::async_frame::frame_terminal_status(callee) };
        return if status == crate::async_frame::WILLOW_FRAME_STATUS_PANICKED {
            // SAFETY: the status was consumed and no result is read.
            unsafe { crate::compiler_frame::willow_compiler_frame_retire(callee.cast()) };
            RUNTIME_POLL_PANICKED
        } else {
            RUNTIME_POLL_READY
        };
    }
    // SAFETY: the slot holds a stack created by `willow_frame_enter`.
    let result = unsafe { drive_slot(slot) };
    if result == RUNTIME_POLL_PANICKED {
        // SAFETY: failure consumes only the status, never the result.
        unsafe { crate::compiler_frame::willow_compiler_frame_retire(callee.cast()) };
    }
    result
}

/// Cancel every nested frame of the stack in `slot`, innermost first.
///
/// Each entry is popped and marked cancelled before its cleanup runs, so a
/// cleanup panic or a repeated cancellation never runs a cleanup twice. Called
/// by the outermost frame's cancellation entry before its own cleanup.
///
/// # Safety
/// `slot` must point to the caller's stack word for this site.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_unwind(slot: *mut *mut c_void) {
    let slot = slot.cast::<*mut NestedStack>();
    // SAFETY: the slot is the caller's live frame word.
    let raw = unsafe { std::ptr::replace(slot, std::ptr::null_mut()) };
    if raw.is_null() {
        return;
    }
    // SAFETY: the box was leaked by `willow_frame_enter`; the slot was cleared
    // above, so it is released exactly once.
    let mut stack = unsafe { Box::from_raw(raw) };
    purge_cancelled_channel_waits();
    while let Some(entry) = pop_entry(&mut stack) {
        // SAFETY: the entry's frame is still referenced by its caller's slot.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                entry.frame,
                crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED,
            );
        }
        if let Some(cancel) = entry.cancel {
            // SAFETY: the cleanup entry belongs to this frame and does not unwind.
            unsafe { crate::generated_context::invoke(cancel as *const (), entry.frame) };
        }
        // SAFETY: cancellation cleanup finished before retiring its references.
        unsafe { crate::compiler_frame::willow_compiler_frame_retire(entry.frame.cast()) };
    }
}

/// Drop the cancelled task's channel registrations before its nested frames
/// retire. Retiring clears a frame's references, so a channel held only by a
/// nested activation's local can be collected before the task's terminal
/// cleanup runs; that cleanup would then follow a stale core address. Lock
/// waits need no step here: each frame's cancel callback purges its own.
fn purge_cancelled_channel_waits() {
    let task = crate::scheduler::willow_sched_current_task();
    if task != 0 {
        crate::channel::purge_task(task);
    }
}

#[cfg(test)]
#[path = "continuation_tests.rs"]
mod tests;

/// Drive an ordinary call beneath a native callback or cleanup boundary.
/// This keeps the current task identity and parks its existing lent stack.
///
/// # Safety
/// The compiler initialized and roots `frame`. Task-owned callers use a supported
/// native task stack; synchronous root callers must be able to drive the scheduler.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_call(frame: *mut c_void) -> i32 {
    if super::current_task_id().is_none() {
        // Static initializers and synchronous foreign entries have no enclosing
        // task to park. Establish a pinned root before executing user code; its
        // caller retains a root through result extraction. Task-owned native
        // callbacks continue down the same-task path below, never nested drives.
        // SAFETY: forwarded initialized frame contract.
        let id = unsafe { super::local_executor::publish_owner_frame(frame, None) };
        super::willow_sched_run_until(id);
        // SAFETY: the caller's root retains the completed frame through return.
        return if unsafe { crate::async_frame::willow_frame_is_cancelled(frame) } != 0 {
            willow_abi::RuntimePollResult::Preempted as i32
        } else {
            RUNTIME_POLL_READY
        };
    }
    // SAFETY: Forwarded initialized compiler frame contract.
    let entry = unsafe { entry_of(frame) };
    root_nested(frame);
    // SAFETY: This activation is an ordinary call, not a scheduler task.
    unsafe { mark_nested(frame) };
    let mut stack = NestedStack {
        root: async_trace_snapshot(),
        frames: Vec::new(),
    };
    push_entry(&mut stack, entry);
    loop {
        // SAFETY: All entries belong to initialized, rooted compiler frames.
        let result = unsafe { drive(&mut stack) };
        if result == RUNTIME_POLL_READY || result == RUNTIME_POLL_PANICKED {
            return result;
        }
        // A scheduling budget check is not a language wait. A cleanup may
        // execute a conservative waiting helper whose selected path is ready.
        if result != willow_abi::RuntimePollResult::Preempted as i32
            && crate::panic_context::panic_cleanup_suspension_forbidden()
        {
            crate::panic_context::fatal_invariant(
                "suspension attempted from panic-unwinding defer",
            );
        }
        #[cfg(any(
            all(
                target_os = "linux",
                target_env = "gnu",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(
                target_os = "macos",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "windows", target_env = "msvc", target_arch = "x86_64")
        ))]
        {
            assert!(
                crate::native_stack::suspend_with_result(result),
                "ordinary native adapter requires a task stack"
            );
            if crate::native_stack::cancelled() != 0 {
                purge_cancelled_channel_waits();
                while let Some(entry) = pop_entry(&mut stack) {
                    // SAFETY: Pop transfers this rooted activation's cleanup ownership exactly once.
                    unsafe {
                        crate::async_frame::frame_publish_terminal(
                            entry.frame,
                            crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED,
                        );
                        if let Some(cancel) = entry.cancel {
                            crate::generated_context::invoke(cancel as *const (), entry.frame);
                        }
                        crate::compiler_frame::willow_compiler_frame_retire(entry.frame.cast());
                    }
                }
                return willow_abi::RuntimePollResult::Preempted as i32;
            }
        }
        #[cfg(not(any(
            all(
                target_os = "linux",
                target_env = "gnu",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(
                target_os = "macos",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "windows", target_env = "msvc", target_arch = "x86_64")
        )))]
        panic!("native continuation adapters are unsupported on this target");
    }
}
