//! Park/wake waits for tasks running on their own native stack.
//!
//! A waiting operation first probes for readiness (the fast path), then
//! registers its wake source (task waiter, channel waiter, timer) and
//! suspends the task's whole native call chain with `RUNTIME_POLL_PENDING`.
//! The scheduler keeps the task parked until that source wakes it, and the
//! operation re-probes. A wake that lands between registration and the
//! suspension is kept by the scheduler's Pending boundary, so it cannot be
//! lost; a stale or duplicate wake only causes one more probe.
//!
//! Parking never drives the scheduler recursively and never blocks the
//! worker thread. Code that runs outside a scheduler-managed native stack
//! (embedding entry points, targets without native task stacks) keeps the
//! documented synchronous fallback of each operation.
//!
//! Every runtime function here can observe cancellation; their ABI rows carry
//! the panic effect so generated code checks the unwind reason after the call
//! and unwinds the caller's chain through its cleanup edges.

use super::*;
use crate::diagnostic_settings::StressKind;

/// Whether the caller runs on a scheduler-managed native task stack.
#[inline]
pub(crate) fn can_park() -> bool {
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
        crate::native_stack::is_active()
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
    {
        false
    }
}

/// Suspend the running native stack with `result`. Returns false (nothing
/// suspended) outside a native task stack. Not inlined: thread-local
/// addresses must be recomputed after the stack resumes, possibly on another
/// worker.
#[inline(never)]
pub(crate) fn park(result: i32) -> bool {
    // This is a language wait, distinct from generated native-stack
    // preemption. Cleanup cannot suspend while its panic is unrecovered.
    // Recovery restores parking permission within the same deferred body.
    if crate::panic_context::panic_cleanup_suspension_forbidden() {
        crate::panic_context::fatal_invariant("suspension attempted from panic-unwinding defer");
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
        crate::native_stack::suspend_with_result(result)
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
    {
        let _ = result;
        false
    }
}

/// Sticky cancellation of the running native stack. Not inlined for the same
/// TLS reason as [`park`].
#[inline(never)]
pub(crate) fn park_cancelled() -> bool {
    crate::preempt::sync_cancelled() != 0
}

/// Wait for task `id` (whose frame is `frame`) to reach a terminal state.
///
/// Returns 1 once the task is terminal; the caller then reads the result
/// through `willow_frame_await_check`. Returns 0 when the waiting task was
/// cancelled while parked: its waiter registration has been removed and the
/// caller's post-call unwind check takes the cancellation edge.
///
/// # Safety
/// A non-null frame must remain live through the call and provide the initialized, naturally
/// aligned async-frame status word for atomic access. Frames do not move.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_join(frame: *mut c_void, id: u64) -> i32 {
    // SAFETY: Forwarded caller contract.
    if unsafe { willow_frame_await(frame, id) } != 0 {
        return 1;
    }
    if !can_park() {
        // Embedding entry: no task stack to park. Drive until the target ends.
        willow_sched_run_until(id);
        return 1;
    }
    // The registration above holds no managed pointer in this frame.
    let _relocation = crate::gc::RelocationSafeScope::enter();
    loop {
        if park_cancelled() {
            willow_sched_unregister_task_waiter(id);
            return 0;
        }
        park(RUNTIME_POLL_PENDING);
        // SAFETY: Forwarded caller contract; the frame is non-moving.
        if unsafe { willow_frame_await(frame, id) } != 0 {
            return 1;
        }
    }
}

/// End a compiler-generated shared array loan without observing the child's
/// result or replacing the parent's panic. Cancellation cannot release the loan
/// until the child is terminal. The normal joined path is one status probe.
///
/// # Safety
/// `frame` is a live, initialized, nonmoving task frame retained by the generated
/// cleanup capture through completion.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_shared_array_finish(frame: *mut c_void) {
    // SAFETY: the generated capture owns this initialized frame.
    let id = unsafe {
        *frame
            .cast::<u8>()
            .add(crate::async_frame::async_frame_slot_offset(
                willow_abi::continuation_frame::TASK_ID_SLOT,
            ))
            .cast::<u64>()
    };
    // Avoid allocating panic-cleanup state for the ordinary completed case.
    // SAFETY: caller retains the frame; this only probes/registers completion.
    if unsafe { willow_frame_await(frame, id) } != 0 {
        return;
    }
    let _cleanup = crate::panic_context::StructuredTaskCleanup::enter();
    // Scope exit ends unjoined work, including CPU loops and parked readers.
    // Cancellation is only a request: retain the loan through terminal cleanup.
    willow_sched_cancel(id);
    // SAFETY: the cleanup capture remains live until the child is terminal.
    let done = unsafe { willow_task_join(frame, id) };
    assert_ne!(done, 0, "shared array cleanup must await completion");
}

/// `sleep(ms)`: park the running task on a monotonic timer. A non-positive
/// duration is a cooperative yield. Cancellation ends the wait early; the
/// caller's unwind check then takes the cancellation edge.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_task_sleep(millis: i64) {
    if millis <= 0 {
        willow_task_yield();
        return;
    }
    crate::future::WillowFutureVoid::sleep_after_millis(millis).block_until_ready();
}

/// `yield()`: requeue the running task behind other runnable work.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_task_yield() {
    if !can_park() {
        // Embedding entry: let ready tasks run once.
        willow_sched_run_until_deadline(willow_monotonic_millis());
        return;
    }
    let _relocation = crate::gc::RelocationSafeScope::enter();
    if park_cancelled() {
        return;
    }
    // The Yield poll code itself requeues the task; no task-table flag needed.
    crate::gc::stress_collect(StressKind::Await);
    park(RUNTIME_POLL_YIELD);
}

/// Wait step of a `select` with no ready case and no `default`.
///
/// The case probes have already registered this task on every channel and task
/// case. On a native task stack this arms the earliest timeout (`deadline_ms`,
/// `i64::MAX` for none) and parks until any registration wakes the task; it
/// answers 0 so the generated code re-probes every case. Cancellation returns
/// at once and the caller's unwind check takes the cancellation edge; the
/// task's terminal cleanup releases the channel registrations.
///
/// Outside a task stack `quiescent` selects the synchronous fallback: drive the
/// scheduler once and report quiescence, or (after a quiescent drive and a
/// re-probe) wait for a wake or diagnose a select that can never complete.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_select_park(deadline_ms: i64, quiescent: i8) -> i8 {
    if can_park() {
        let _relocation = crate::gc::RelocationSafeScope::enter();
        if park_cancelled() {
            return 0;
        }
        if deadline_ms != i64::MAX {
            let remaining = deadline_ms.saturating_sub(willow_monotonic_millis());
            if remaining <= 0 {
                return 0;
            }
            set_global_wake_after_millis(remaining);
        }
        record_current_wait_site();
        park(RUNTIME_POLL_PENDING);
        return 0;
    }
    let timed = deadline_ms != i64::MAX;
    if quiescent == 0 {
        if timed {
            willow_sched_run_until_deadline(deadline_ms);
        } else {
            willow_sched_run();
        }
        return willow_select_drive_is_quiescent();
    }
    if timed {
        willow_select_wait_until(deadline_ms);
    } else {
        willow_select_idle_wait();
    }
    0
}

/// Lock kind passed to [`willow_task_lock_park`]: a plain `Mutex`.
pub const TASK_LOCK_MUTEX: i32 = 0;
/// Lock kind passed to [`willow_task_lock_park`]: an `RwLock` read or write.
pub const TASK_LOCK_RWLOCK: i32 = 1;
/// Lock kind passed to [`willow_task_lock_park`]: a multi-lock group.
pub const TASK_LOCK_GROUP: i32 = 2;

/// Wait step of a contended `lock` acquisition.
///
/// The acquire or poll call that answered `Pending` has registered this task
/// as a waiter. On a native task stack this parks until the lock owner hands
/// the lock over (or a stale wake arrives); the generated code then polls
/// again. When the task is cancelled, before or while parked, the waiter
/// registration is reconciled here (a lock handed over in the meantime is
/// released or passed on, a group descriptor is retired) and the call
/// returns; the caller's unwind check then takes the cancellation edge.
///
/// Outside a task stack the scheduler runs ready work once instead, so the
/// owner can make progress before the next poll.
///
/// # Safety
/// For [`TASK_LOCK_GROUP`], `group` must be the calling task's live group
/// descriptor from `willow_lock_group_new`; it is retired on cancellation and
/// must not be used afterwards. Other kinds ignore `group`.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_lock_park(kind: i32, group: *mut c_void) {
    if !can_park() {
        willow_sched_run_until_deadline(willow_monotonic_millis());
        return;
    }
    {
        // The lock state lives in the caller's non-moving lock frame.
        let _relocation = crate::gc::RelocationSafeScope::enter();
        if !park_cancelled() {
            park(RUNTIME_POLL_PENDING);
        }
    }
    if !park_cancelled() {
        return;
    }
    match kind {
        TASK_LOCK_GROUP => {
            // SAFETY: Forwarded caller contract.
            unsafe { crate::lock_group::willow_lock_group_cancel(group) };
        }
        TASK_LOCK_RWLOCK => {
            crate::async_rwlock::willow_async_rwlock_cancel();
        }
        _ => {
            crate::async_mutex::willow_async_mutex_cancel();
        }
    }
}
