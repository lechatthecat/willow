//! Same-task direct await.
//!
//! `await f(args)` runs `f` inside the awaiting task: no task id, no scheduler
//! record, no run-queue entry. The callee's frame is pushed onto a nested
//! frame stack owned by the outermost (scheduler-polled) frame of the task,
//! and that frame's poll drives the stack: it polls only the top entry, so the
//! native stack stays constant in the await depth and every wake costs O(1).
//!
//! Protocol, all on one worker thread inside one poll:
//!
//! 1. The direct-await call site arms the exact callee address
//!    ([`willow_frame_arm`]) immediately before the call instruction.
//! 2. The callee constructor calls [`willow_frame_start`] with its own
//!    address. A match consumes the arm, marks the frame
//!    [`frame_status::NESTED`](willow_abi::frame_status::NESTED) and leaves it
//!    as the pending entry instead of spawning a task. Any other constructor
//!    (a `spawn` inside a closure or a synchronous wrapper) never matches and
//!    spawns as before.
//! 3. The awaiting frame calls [`willow_frame_enter`]. A frame that is itself
//!    nested returns [`RuntimePollResult::Call`] and lets the driver below it
//!    push the pending entry; the outermost frame creates the stack and drives
//!    it. `-1` means the callee did not start nested (it returned an already
//!    spawned task): the caller awaits it as a task.
//! 4. A parked nested frame is resumed through [`willow_frame_resume`].
//! 5. Cancellation of the task unwinds the stack innermost first
//!    ([`willow_frame_unwind`]), running every entry's cleanup exactly once.
//! 6. A callee panic pops its frame and reports `4` (`Panicked`) to the
//!    awaiting frame, which unwinds through its own defers and `recover`
//!    exactly as for a synchronous call. Only a panic leaving the outermost
//!    frame reaches the task panic path.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::Ordering;

use crate::stack_trace::{AsyncTaskTrace, async_trace_snapshot, restore_async_trace};
use crate::task::{RUNTIME_POLL_PANICKED, RUNTIME_POLL_READY, RuntimeCancelFn, RuntimePollFn};

/// Driver-internal poll code: a nested frame was entered and is the new top.
pub const RUNTIME_POLL_CALL: i32 = willow_abi::RuntimePollResult::Call as i32;

/// One activation on a task's nested frame stack.
#[derive(Clone, Copy)]
struct NestedFrame {
    poll: RuntimePollFn,
    frame: *mut c_void,
    cancel: Option<RuntimeCancelFn>,
    /// The frame's own cleanup needs a native stack.
    native_cleanup: bool,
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

thread_local! {
    /// Constructor address armed by a direct-await call site, or 0.
    static ARMED: Cell<usize> = const { Cell::new(0) };
    /// The frame a matching constructor started nested, awaiting its enter.
    static PENDING: Cell<Option<NestedFrame>> = const { Cell::new(None) };
    /// The same-task frames of the poll running on this thread, read by
    /// panic diagnostics.
    static DRIVING: Cell<Option<Driving>> = const { Cell::new(None) };
}

/// Snapshot of the frames a nested poll runs under: the outermost frame's
/// trace and the stack entries, the running one last.
#[derive(Clone, Copy)]
struct Driving {
    root: Option<AsyncTaskTrace>,
    frames: *const [NestedFrame],
}

/// Poll `frames`' last entry with `root` and `frames` published for panic
/// diagnostics; the previous publication is restored afterwards.
///
/// # Safety
/// `frames` must be non-empty and its last entry a live frame paired with its
/// own poll entry; the poll does not unwind.
unsafe fn poll_top(root: Option<AsyncTaskTrace>, frames: &[NestedFrame]) -> i32 {
    let top = frames[frames.len() - 1];
    let previous = DRIVING.with(|driving| {
        driving.replace(Some(Driving {
            root,
            frames: std::ptr::from_ref(frames),
        }))
    });
    // SAFETY: forwarded caller contract.
    let result = unsafe { crate::generated_context::invoke(top.poll as *const (), top.frame) };
    DRIVING.with(|driving| driving.set(previous));
    result
}

/// Same-task callers kept in a parked task's record: at most this many
/// innermost callers plus the outermost frame, so registering a waiter costs
/// O(1) whatever the await depth.
const SAVED_CALLER_LIMIT: usize = 16;

/// Same-task callers of the frame that is executing now, innermost first and
/// the task's outermost frame last; `elided` callers between them are omitted.
#[derive(Debug, Clone, Default)]
pub(crate) struct NestedCallers {
    callers: Vec<Option<AsyncTaskTrace>>,
    elided: usize,
}

impl NestedCallers {
    /// One rendered line per caller, innermost first.
    pub(crate) fn lines(&self) -> Vec<String> {
        let describe = |trace: &Option<AsyncTaskTrace>| {
            let (name, location) =
                trace.map_or_else(|| ("<async fn>".into(), String::new()), |t| t.describe());
            format!("async {name}{location}")
        };
        let mut lines: Vec<String> = Vec::with_capacity(self.callers.len() + 1);
        let (outermost, inner) = match self.callers.split_last() {
            Some(split) => split,
            None => return lines,
        };
        lines.extend(inner.iter().map(describe));
        if self.elided > 0 {
            lines.push(format!("... {} more same-task async frames", self.elided));
        }
        lines.push(describe(outermost));
        lines
    }
}

/// Same-task callers of the running frame, or `None` outside a nested poll.
/// `limit` bounds the inner callers kept (`usize::MAX` keeps all).
pub(crate) fn nested_callers(limit: usize) -> Option<NestedCallers> {
    let driving = DRIVING.with(Cell::get)?;
    // SAFETY: `poll_top` publishes the slice only while the poll runs on this
    // thread, and the entries are not changed during that poll.
    let frames = unsafe { &*driving.frames };
    let inner = &frames[..frames.len().saturating_sub(1)];
    let kept = inner.len().min(limit);
    let mut callers: Vec<_> = inner
        .iter()
        .rev()
        .take(kept)
        .map(|frame| frame.trace)
        .collect();
    callers.push(driving.root);
    Some(NestedCallers {
        callers,
        elided: inner.len() - kept,
    })
}

/// Bounded copy of [`nested_callers`] for a task record.
pub(crate) fn saved_nested_callers() -> Option<Box<NestedCallers>> {
    nested_callers(SAVED_CALLER_LIMIT - 1).map(Box::new)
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
    crate::gc::add_task_frame_root_in(crate::runtime::current(), frame.cast());
}

/// Drop the registration of [`root_nested`]. The awaiting frame's slot still
/// references the frame, so it stays reachable until the result is read.
fn unroot_nested(frame: *mut c_void) {
    crate::gc::remove_runtime_root_in(crate::runtime::current(), frame.cast());
}

/// Discard a pending entry no direct-await site entered.
fn drop_pending() {
    if let Some(entry) = PENDING.with(Cell::take) {
        unroot_nested(entry.frame);
    }
}

/// Arm the next constructor call to start nested instead of spawning.
/// Emitted immediately before the call instruction of a direct-await callee,
/// with the exact code address that instruction calls.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_frame_arm(target: *const c_void) {
    ARMED.with(|armed| armed.set(target as usize));
}

/// Start an initialized async frame: nested in the current task when the
/// call site armed this constructor (`this` is the constructor's own address),
/// otherwise as a new scheduler task. Returns the task id, 0 when nested.
///
/// # Safety
/// `poll` and a non-null `cancel` must accept `frame`, an initialized nonmoving managed
/// task frame, and remain callable until it retires.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_start(
    this: *const c_void,
    poll: RuntimePollFn,
    frame: *mut c_void,
    cancel: *const c_void,
    needs_stack: i32,
) -> i64 {
    // SAFETY: a non-null cancel entry has the cancellation callback ABI.
    let cancel: Option<RuntimeCancelFn> = (!cancel.is_null())
        .then(|| unsafe { std::mem::transmute::<*const c_void, RuntimeCancelFn>(cancel) });
    let armed = ARMED.with(|armed| armed.replace(0));
    if armed != 0 && armed == this as usize && super::current_task_id().is_some() {
        // SAFETY: the constructor passes its freshly initialized frame.
        unsafe { mark_nested(frame) };
        root_nested(frame);
        drop_pending();
        PENDING.with(|pending| {
            pending.set(Some(NestedFrame {
                poll,
                frame,
                cancel,
                native_cleanup: cancel.is_some() && needs_stack != 0,
                trace: None,
            }))
        });
        return 0;
    }
    // SAFETY: forwarded constructor contract.
    let id = unsafe { super::willow_sched_spawn_cooperative(poll, frame) };
    if let Some(cancel) = cancel {
        // SAFETY: forwarded constructor contract.
        unsafe { super::willow_sched_set_cancel_fn_cooperative(id as u64, cancel, needs_stack) };
    }
    id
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
        let result = unsafe { poll_top(stack.root, &stack.frames) };
        match result {
            RUNTIME_POLL_CALL => {
                let entry = PENDING
                    .with(Cell::take)
                    .expect("nested frame returned Call without entering a callee");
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
                unroot_nested(top.frame);
                let Some(caller) = stack.frames.last() else {
                    restore_async_trace(stack.root);
                    return RUNTIME_POLL_PANICKED;
                };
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
                unroot_nested(top.frame);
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

/// Enter the callee frame of a direct await.
///
/// Returns `-1` when `callee` did not start nested (await it as a task),
/// [`RUNTIME_POLL_CALL`] from a nested awaiting frame (the driver below
/// continues with the callee), otherwise the result of driving the new stack
/// from the outermost frame: `1` when the callee completed, `4` when the
/// callee panicked (the caller unwinds as for a synchronous panic), or the
/// poll code the caller must return after recording its resume state.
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
    ARMED.with(|armed| armed.set(0));
    let Some(entry) = PENDING
        .with(Cell::get)
        .filter(|entry| entry.frame == callee)
    else {
        drop_pending();
        return -1;
    };
    // SAFETY: the caller passes its own live frame.
    if unsafe { is_nested(this) } {
        return RUNTIME_POLL_CALL;
    }
    PENDING.with(|pending| pending.set(None));
    let root = async_trace_snapshot();
    // A callee that finishes in its first poll never needs a stack, so the
    // common synchronous-completion case allocates nothing.
    // SAFETY: the entry pairs its poll entry with its live frame; the poll
    // does not unwind.
    let first = unsafe { poll_top(root, std::slice::from_ref(&entry)) };
    if first == RUNTIME_POLL_READY {
        restore_async_trace(root);
        // SAFETY: the completed frame is still referenced by the caller's slot.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                entry.frame,
                crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
            );
        }
        unroot_nested(entry.frame);
        return RUNTIME_POLL_READY;
    }
    if first == RUNTIME_POLL_PANICKED {
        restore_async_trace(root);
        // SAFETY: the frame is still referenced by the caller's slot.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                entry.frame,
                crate::async_frame::WILLOW_FRAME_STATUS_PANICKED,
            );
        }
        unroot_nested(entry.frame);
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
        PENDING
            .with(Cell::take)
            .expect("nested frame returned Call without entering a callee"),
    );
    // SAFETY: the slot is the caller's live frame word.
    unsafe { *slot = Box::into_raw(stack) };
    // SAFETY: the slot now holds the stack created above.
    unsafe { drive_slot(slot) }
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
            RUNTIME_POLL_PANICKED
        } else {
            RUNTIME_POLL_READY
        };
    }
    // SAFETY: the slot holds a stack created by `willow_frame_enter`.
    unsafe { drive_slot(slot) }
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
        unroot_nested(entry.frame);
    }
}

#[cfg(test)]
#[path = "nested_await_tests.rs"]
mod tests;
