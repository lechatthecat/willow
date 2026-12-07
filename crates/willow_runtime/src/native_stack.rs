//! Native stacks lent to tasks at native execution and cleanup boundaries.
//! A synchronous safepoint suspends the native call chain; the scheduler can
//! run another task without recursive re-entry. Compiler polls need no stack.
//!
//! Context objects and stack mappings stay at stable addresses. No TLS borrow,
//! scheduler lock, or GC registry lock crosses a context switch. Implicit
//! safepoints retain worker affinity: source locals need not be Send. Completed
//! cooperative polls can migrate after a source suspension, once this native
//! stack has returned and the compiler has checked the surviving frame.

#[cfg(unix)]
use corosensei::stack::Stack;
use corosensei::{Coroutine, CoroutineResult, Yielder};
use std::cell::Cell;
use std::ffi::c_void;

use crate::stack_trace::RuntimeStackTrace;
use crate::task::{RUNTIME_POLL_PREEMPTED, RuntimeCancelFn, RuntimePollFn};

thread_local! {
    static CURRENT: Cell<*mut NativeStack> = const { Cell::new(std::ptr::null_mut()) };
    // NativeStack and the coroutine stack retain stable addresses across cache moves.
    #[allow(clippy::vec_box, reason = "Native stacks need stable addresses across cache moves")]
    static IDLE_STACKS: std::cell::RefCell<Vec<Box<NativeStack>>> = const { std::cell::RefCell::new(Vec::new()) };
}

use crate::worker_affinity::{WorkerAffinity, acquire_in};

/// Idle task stacks each worker thread keeps for reuse.
const IDLE_STACK_LIMIT: usize = 256;
#[cfg(test)]
pub(crate) use crate::worker_affinity::{affinity_counts_for_test, required_workers};

pub(crate) struct NativeStack {
    context: crate::generated_context::Context,
    pub(crate) worker: usize,
    affinity: Option<WorkerAffinity<'static>>,
    owner_thread: std::thread::ThreadId,
    native_frames: usize,
    coroutine: Coroutine<(), (), ()>,
    yielder: *const Yielder<(), ()>,
    #[cfg(unix)]
    guard: (usize, usize),
    poll: RuntimePollFn,
    cancel_entry: Option<RuntimeCancelFn>,
    frame: *mut c_void,
    result: i32,
    suspended: bool,
    cancelled: bool,
    cleanup_depth: u32,
    /// Set once cancellation cleanup has started on this stack. A panic raised
    /// from that cleanup then unwinds through the remaining panic-cleanup
    /// defers (which may recover it) without the cancellation cutting them
    /// short; panic cleanup that a later cancellation interrupts is unaffected.
    cancel_unwinding: bool,
    /// Countdown that generated synchronous safepoints decrement inline; they
    /// enter `willow_sync_safepoint` only when it reaches zero. Generated code
    /// reaches it through the stable pointer from `willow_sync_poll_counter`.
    poll_countdown: i32,
    /// Safepoints granted by the last `willow_sync_safepoint` refill.
    poll_granted: i32,
    /// Countdown/debt before the outermost no-preempt region.
    poll_saved: (i32, i32),
    entry_panic_depth: i32,
    root_depth: usize,
    parked_roots: Option<u64>,
    trace: RuntimeStackTrace,
    overflow_helper: crate::stack_overflow::TaskHelper,
    reference_context: crate::reference_debug::ReferenceCallState,
}

impl std::fmt::Debug for NativeStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeStack")
            .field("suspended", &self.suspended)
            .finish_non_exhaustive()
    }
}

// SAFETY: the allocation has a stable address and is owned by one task.
// Scheduler claims honor required_worker before resuming or cancelling a live
// stack, and resume independently verifies its OS-thread owner. Thus moving a
// suspended allocation through the shared task table never executes or drops
// its thread-bound frames on another worker. Completed stacks contain only the
// idle trampoline; roots, trace and reference state are restored before entry.
unsafe impl Send for NativeStack {}

impl NativeStack {
    pub(crate) fn acquire(poll: RuntimePollFn, frame: *mut c_void) -> Box<Self> {
        Self::acquire_in(crate::runtime::current(), poll, frame)
    }

    pub(crate) fn acquire_in(
        owner: &crate::runtime::Runtime,
        poll: RuntimePollFn,
        frame: *mut c_void,
    ) -> Box<Self> {
        if let Some(mut stack) = IDLE_STACKS.with(|pool| pool.borrow_mut().pop()) {
            stack.affinity = Some(acquire_in(owner, stack.worker));
            stack.context.clear_helper();
            stack.context.publish_gates(owner);
            stack.native_frames = 0;
            stack.poll = poll;
            stack.cancel_entry = None;
            stack.frame = frame;
            let snapshot = cancel_snapshot();
            stack.cancelled = snapshot.cancelled;
            stack.context.cancel_epoch.set(snapshot.epoch);
            stack.context.cancel_epoch_source.set(snapshot.source);
            stack.cleanup_depth = 0;
            stack.cancel_unwinding = false;
            stack.poll_countdown = 0;
            stack.poll_granted = 0;
            stack.entry_panic_depth = crate::panic_context::willow_panic_depth();
            stack.trace = RuntimeStackTrace::default();
            stack.overflow_helper = Some(b"<unknown>");
            stack.reference_context = Default::default();
            stack
        } else {
            Self::new_in(owner, poll, frame)
        }
    }

    pub(crate) fn required_worker(&self) -> usize {
        self.worker
    }

    pub(crate) fn entry_panic_depth(&self) -> i32 {
        self.entry_panic_depth
    }

    pub(crate) fn acquire_cleanup_in(
        owner: &crate::runtime::Runtime,
        cancel: RuntimeCancelFn,
        frame: *mut c_void,
    ) -> Box<Self> {
        #[willow_runtime_macros::ffi_boundary]
        unsafe extern "C" fn unused_poll(_: *mut c_void) -> i32 {
            unreachable!()
        }
        let mut stack = Self::acquire_in(owner, unused_poll, frame);
        stack.cancel_entry = Some(cancel);
        stack.cancelled = true;
        stack.cleanup_depth = 1;
        stack.cancel_unwinding = true;
        stack
    }

    pub(crate) fn recycle(mut stack: Box<Self>) {
        assert!(!stack.suspended);
        stack.affinity = None;
        // Keep enough stacks for spawn/finish churn, but not the resident
        // pages of a past burst of live tasks for the thread's lifetime: a
        // stack beyond the cap is unmapped, outside the pool borrow.
        let surplus = IDLE_STACKS.with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < IDLE_STACK_LIMIT {
                pool.push(stack);
                None
            } else {
                Some(stack)
            }
        });
        drop(surplus);
    }

    #[cfg(test)]
    pub(crate) fn new(poll: RuntimePollFn, frame: *mut c_void) -> Box<Self> {
        Self::new_in(crate::runtime::current(), poll, frame)
    }

    fn new_in(
        owner: &crate::runtime::Runtime,
        poll: RuntimePollFn,
        frame: *mut c_void,
    ) -> Box<Self> {
        // Windows stacks inherit the current thread's overflow guarantee.
        crate::stack_overflow::protect_current_thread();
        let storage = corosensei::stack::DefaultStack::new(crate::task_stack_config::bytes())
            .unwrap_or_else(|_| {
                crate::failure::resource_exhausted(format_args!(
                    "cannot allocate task native stack"
                ))
            });
        #[cfg(unix)]
        let guard = {
            let lower = storage.limit().get();
            // SAFETY: sysconf reads the page-size selector without buffer arguments.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            (lower, lower + page)
        };
        let snapshot = cancel_snapshot();
        let context = crate::generated_context::Context::for_runtime(owner);
        context.cancel_epoch.set(snapshot.epoch);
        context.cancel_epoch_source.set(snapshot.source);
        Box::new(Self {
            context,
            worker: crate::scheduler::current_worker(),
            affinity: Some(acquire_in(owner, crate::scheduler::current_worker())),
            owner_thread: std::thread::current().id(),
            native_frames: 0,
            coroutine: Coroutine::with_stack(storage, |yielder, ()| trampoline(yielder)),
            yielder: std::ptr::null(),
            #[cfg(unix)]
            guard,
            poll,
            cancel_entry: None,
            frame,
            result: 0,
            suspended: false,
            cancelled: snapshot.cancelled,
            cleanup_depth: 0,
            cancel_unwinding: false,
            poll_countdown: 0,
            poll_granted: 0,
            poll_saved: (0, 0),
            entry_panic_depth: crate::panic_context::willow_panic_depth(),
            root_depth: 0,
            parked_roots: None,
            trace: RuntimeStackTrace::default(),
            overflow_helper: Some(b"<unknown>"),
            reference_context: Default::default(),
        })
    }

    pub(crate) fn is_cleanup(&self) -> bool {
        self.cancel_entry.is_some()
    }

    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended
    }
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// The lifecycle grants exclusive stack ownership, but no Rust reference
    /// spans the context switch: generated code and safepoint hooks access CURRENT via
    /// raw pointers while the scheduler's Rust activation is suspended.
    pub(crate) unsafe fn resume(stack: *mut Self) -> i32 {
        // Ensure per-thread overflow protection before entering a task stack.
        crate::stack_overflow::protect_current_thread();
        // SAFETY: The scheduler owns the pinned stack exclusively for this resume and keeps it
        // allocated until control returns.
        unsafe {
            assert_eq!(
                (*stack).owner_thread,
                std::thread::current().id(),
                "thread-bound native task stack resumed on a different OS worker"
            );
            // Every scheduler resume starts a fresh quantum, including a
            // return from a blocking runtime operation or an async poll. Old
            // inline debt belongs to the completed quantum, not the new one.
            // Zero forces the next sync safepoint to obtain a current grant.
            (*stack).poll_countdown = 0;
            (*stack).poll_granted = 0;
            let previous = CURRENT.with(|slot| slot.replace(stack));
            // A suspended stack swaps its own diagnostics in; a fresh one starts
            // from a copy of the caller's.
            let (outer_trace, outer_reference) = if (*stack).suspended {
                (
                    crate::stack_trace::replace_current(std::mem::take(&mut (*stack).trace)),
                    crate::reference_debug::replace_current(std::mem::take(
                        &mut (*stack).reference_context,
                    )),
                )
            } else {
                (
                    crate::stack_trace::snapshot_current(),
                    crate::reference_debug::snapshot_current(),
                )
            };
            (*stack).root_depth = crate::gc::gc_thread_root_depth();
            let outer_base = crate::gc::replace_root_base((*stack).root_depth);
            let outer_relocation = crate::gc::set_relocation_safe(false);
            let context = std::ptr::addr_of!((*stack).context);
            let outer_context = crate::generated_context::replace(context);
            if (*stack).suspended
                && let Some(token) = (*stack).parked_roots.take()
            {
                crate::gc::resume_parked_roots(token);
            }
            #[cfg(unix)]
            let guard = crate::stack_overflow::replace_guard((*stack).guard.0, (*stack).guard.1);
            let outer_helper = crate::stack_overflow::replace_task_helper((*stack).overflow_helper);
            // Borrow only the coroutine field: user code accesses the other
            // fields through CURRENT while this activation is suspended.
            if (*stack).cancelled {
                (*stack).context.force_cancel_check();
            }
            (*stack).context.refresh();
            let outer_diagnostic = crate::stack_overflow::replace_generated_context(context);
            let switched = (*std::ptr::addr_of_mut!((*stack).coroutine)).resume(());
            (*stack).overflow_helper = crate::stack_overflow::replace_task_helper(outer_helper);
            crate::stack_overflow::replace_generated_context(outer_diagnostic);
            crate::generated_context::replace(outer_context);
            #[cfg(unix)]
            crate::stack_overflow::replace_guard(guard.0, guard.1);
            assert!(matches!(switched, CoroutineResult::Yield(())));
            (*stack).trace = crate::stack_trace::replace_current(outer_trace);
            (*stack).reference_context = crate::reference_debug::replace_current(outer_reference);
            crate::gc::replace_root_base(outer_base);
            crate::gc::set_relocation_safe(outer_relocation);
            CURRENT.with(|slot| slot.set(previous));
            (*stack).result
        }
    }
}

impl Drop for NativeStack {
    fn drop(&mut self) {
        // A live synchronous frame must first run generated cancellation cleanup.
        assert!(!self.suspended, "dropping a suspended task native stack");
        assert!(self.parked_roots.is_none());
        // Only the idle trampoline remains; no generated frames or roots are
        // live. Finish it without unwinding through runtime TLS during teardown.
        // SAFETY: the trampoline holds only raw pointers and trivial values at
        // its idle yield, and all user calls have returned (asserted above).
        unsafe { self.coroutine.force_reset() };
    }
}

// The trampoline itself can outlive many migrations and cache reuses. Keep
// every TLS access behind a call on its current side of the migrating callback.
#[inline(never)]
fn trampoline_current() -> *mut NativeStack {
    CURRENT.with(Cell::get)
}

#[inline(never)]
fn settle_completed_quantum() {
    let pending = poll_pending();
    if pending != 0 {
        crate::preempt::charge_safepoints(pending);
        poll_refill(0);
    }
}

fn trampoline(yielder: &Yielder<(), ()>) {
    loop {
        let stack = trampoline_current();
        assert!(!stack.is_null());
        // SAFETY: Only the currently executing coroutine accesses its pinned stack state here. Its
        // owner retains the allocation across yields.
        unsafe {
            (*stack).yielder = yielder;
        }
        // Do not keep an exclusive reference across the user poll: safepoints
        // access this same allocation through CURRENT while the poll is active.
        let (poll, cancel, frame) =
            // SAFETY: Only the currently executing coroutine accesses its pinned stack state here.
            // Its owner retains the allocation across yields.
            unsafe { ((*stack).poll, (*stack).cancel_entry, (*stack).frame) };
        let result = if let Some(cancel) = cancel {
            // SAFETY: Only the currently executing coroutine accesses its pinned stack state here.
            // Its owner retains the allocation across yields.
            unsafe {
                crate::generated_context::invoke(cancel as *const (), frame);
                (*stack).cleanup_depth = 0;
            }
            if crate::panic_context::willow_panic_active() != 0 {
                crate::task::RUNTIME_POLL_PANICKED
            } else {
                crate::task::RUNTIME_POLL_READY
            }
        } else {
            // SAFETY: Only the currently executing coroutine accesses its pinned stack state here.
            // Its owner retains the allocation across yields.
            unsafe { crate::generated_context::invoke(poll as *const (), frame) }
        };
        // A completed helper can return to a cooperative poll on the worker
        // stack in the SAME quantum. Settle its partial inline grant before
        // resume restores CURRENT and leave recycles this stack. This is not
        // another safepoint: charge only work already executed, and do not
        // suspend a callback that has finished its result/cleanup handling.
        settle_completed_quantum();
        // SAFETY: Only the currently executing coroutine accesses its pinned stack state here. Its
        // owner retains the allocation across yields.
        unsafe {
            (*stack).result = result;
            (*stack).suspended = false;
            yielder.suspend(());
        }
    }
}

#[cfg(test)]
/// Yield the active task's native call chain after a tripped quantum check.
/// Returns false outside task stacks (ordinary synchronous entry code).
pub(crate) fn suspend() -> bool {
    suspend_with_result(RUNTIME_POLL_PREEMPTED)
}

/// Suspend a synchronous runtime operation on its existing task stack. The
/// scheduler must preserve the wait reason rather than immediately requeue it.
pub(crate) fn suspend_with_result(result: i32) -> bool {
    suspend_impl(result)
}

/// A generated safepoint is not a source suspension. Synchronous locals
/// (including non-Send values) stay on their original worker until return.
pub(crate) fn suspend_generated() -> bool {
    suspend_impl(RUNTIME_POLL_PREEMPTED)
}

fn suspend_impl(result: i32) -> bool {
    let stack = CURRENT.with(Cell::get);
    if stack.is_null() {
        return false;
    }
    // SAFETY: The owning thread parks its live shadow stack at a valid depth and keeps the slots
    // alive until discharge.
    unsafe {
        (*stack).parked_roots = Some(crate::gc::park_current_roots((*stack).root_depth));
        (*stack).result = result;
        (*stack).suspended = true;
        (*(*stack).yielder).suspend(());
    }
    true
}

/// Tracks native callback nesting by stack identity: a nested scheduler can
/// temporarily replace CURRENT. Both native and generated extents stay affine.
pub(crate) struct NativeFrameGuard(*mut NativeStack);

impl NativeFrameGuard {
    pub(crate) fn enter() -> Self {
        let stack = CURRENT.with(Cell::get);
        if !stack.is_null() {
            // SAFETY: Only the currently executing coroutine accesses its pinned stack state here.
            // Its owner retains the allocation across yields.
            unsafe { (*stack).native_frames += 1 };
        }
        Self(stack)
    }
}

impl Drop for NativeFrameGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Only the currently executing coroutine accesses its pinned stack state here.
            // Its owner retains the allocation across yields.
            unsafe { (*self.0).native_frames -= 1 };
        }
    }
}

/// Whether the current invocation owns a scheduler-managed native stack.
pub(crate) fn is_active() -> bool {
    CURRENT.with(|current| !current.get().is_null())
}

/// Address of the active stack's inline safepoint countdown, or null outside
/// task stacks. The `NativeStack` allocation is stable while generated frames
/// run on it, so the pointer is invocation-constant for the caller.
pub(crate) fn poll_counter() -> *mut i32 {
    let stack = CURRENT.with(Cell::get);
    if stack.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
    // running stack's poll.
    unsafe { std::ptr::addr_of_mut!((*stack).poll_countdown) }
}

/// Safepoints executed since the last refill, including the current one. A
/// generated caller arrives with the countdown at zero (the whole grant); a
/// direct runtime caller leaves it untouched and accounts for one safepoint.
pub(crate) fn poll_consumed() -> u64 {
    poll_pending().max(1)
}

/// Uncharged generated sync safepoints, excluding the caller's own async or
/// runtime check. Zero is significant: a new async check must not charge a
/// phantom sync safepoint when there was no intervening generated work.
pub(crate) fn poll_pending() -> u64 {
    let stack = CURRENT.with(Cell::get);
    if stack.is_null() {
        return 0;
    }
    // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
    // running stack's poll.
    unsafe {
        let consumed = i64::from((*stack).poll_granted) - i64::from((*stack).poll_countdown);
        consumed.max(0) as u64
    }
}

/// Grant the next batch of inline safepoints to the active stack.
pub(crate) fn poll_refill(grant: i32) {
    let stack = CURRENT.with(Cell::get);
    if !stack.is_null() {
        // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
        // running stack's poll.
        unsafe {
            (*stack).poll_granted = grant;
            (*stack).poll_countdown = grant;
        }
    }
}

/// Isolate inline polls inside an outermost no-preempt region. The quantum
/// owns nesting; the saved grant belongs to this stable native stack.
pub(crate) fn poll_no_preempt(enter: bool) {
    let stack = CURRENT.with(Cell::get);
    if !stack.is_null() {
        // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
        // running stack's poll.
        unsafe {
            if enter {
                (*stack).poll_saved = ((*stack).poll_countdown, (*stack).poll_granted);
                (*stack).poll_countdown = 0;
                (*stack).poll_granted = 0;
            } else {
                let (countdown, granted) = (*stack).poll_saved;
                (*stack).poll_countdown = countdown;
                (*stack).poll_granted = granted;
            }
        }
    }
}

/// Cleanup must finish even after the task has received cancellation.
pub(crate) fn cancellation_suppressed() -> bool {
    let stack = CURRENT.with(Cell::get);
    // SAFETY: CURRENT belongs to this thread and remains live through the call.
    !stack.is_null() && unsafe { (*stack).cleanup_depth != 0 }
}

/// Sticky task cancellation, suppressed while generated defer cleanup executes.
pub(crate) fn cancelled() -> i32 {
    let stack = CURRENT.with(Cell::get);
    if stack.is_null() {
        return 0;
    }
    // SAFETY: Only the currently executing coroutine accesses its pinned stack state here. Its
    // owner retains the allocation across yields.
    unsafe {
        if (*stack).cleanup_depth != 0 {
            return 0;
        }
        if !(*stack).cancelled {
            // Load the epoch BEFORE the state: a request that lands after this
            // load advances the epoch again, so the next call looks.
            let epoch = (*(*stack).context.cancel_epoch_source.get()).load();
            if epoch != (*stack).context.cancel_epoch.get() {
                let task = crate::scheduler::willow_sched_current_task();
                (*stack).cancelled = crate::scheduler::willow_sched_is_cancelled(task) != 0;
                if (*stack).cancelled {
                    (*stack).context.force_cancel_check();
                } else {
                    (*stack).context.cancel_epoch.set(epoch);
                }
            }
        }
        // A panic raised by cancellation cleanup continues through the
        // remaining panic-cleanup defers (which may recover it) before the
        // sticky cancellation is observed again.
        let unwinding = (*stack).cancel_unwinding;
        i32::from(
            (*stack).cancelled
                && !(unwinding && crate::panic_context::panic_unwind_cleanup_active()),
        )
    }
}

/// Without a claim snapshot, epoch 0 forces the first look in the task table
/// of the runtime this thread serves.
fn cancel_snapshot() -> crate::scheduler::CancelSnapshot {
    crate::scheduler::current_cancel_snapshot().unwrap_or_else(|| {
        crate::scheduler::CancelSnapshot {
            source: crate::scheduler::current_cancel_epoch(),
            epoch: 0,
            cancelled: false,
        }
    })
}

pub(crate) fn cleanup_enter() {
    let stack = CURRENT.with(Cell::get);
    if !stack.is_null() {
        // SAFETY: Only the currently executing coroutine accesses its pinned stack state here. Its
        // owner retains the allocation across yields.
        unsafe {
            (*stack).cleanup_depth += 1;
            (*stack).cancel_unwinding = true;
        }
    }
}

pub(crate) fn cleanup_leave() {
    let stack = CURRENT.with(Cell::get);
    if !stack.is_null() {
        // SAFETY: Only the currently executing coroutine accesses its pinned stack state here. Its
        // owner retains the allocation across yields.
        unsafe {
            (*stack).cleanup_depth = (*stack).cleanup_depth.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preempt::{PreemptConfig, begin_quantum, willow_preempt_end, willow_sync_safepoint};
    use crate::task::RUNTIME_POLL_READY;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn generated_stack_keeps_affinity_across_implicit_preemption() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        unsafe extern "C" fn helper(_: *mut c_void) -> i32 {
            // A runtime entry may hold !Send state and call generated code.
            // Its guard pins the entire extent, including nested callbacks.
            crate::failure::ffi_boundary("native_callback", || {
                let local = std::rc::Rc::new(17);
                let original = std::thread::current().id();
                crate::failure::ffi_boundary("nested_callback", || {
                    willow_sync_safepoint();
                    assert_eq!(std::thread::current().id(), original);
                    assert_eq!(*local, 17);
                });
            });
            willow_sync_safepoint();
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let mut stack = NativeStack::new(helper, std::ptr::null_mut());
        for expected_owner in [stack.worker, stack.worker] {
            // SAFETY: A null flag binds no storage and is explicitly supported.
            unsafe {
                begin_quantum(
                    PreemptConfig::from_env_values(Some("1"), Some("100000")),
                    std::ptr::null(),
                )
            };
            assert_eq!(
                // SAFETY: The driver owns the pinned stack exclusively through this resume.
                unsafe { NativeStack::resume(&mut *stack) },
                RUNTIME_POLL_PREEMPTED
            );
            willow_preempt_end();
            assert_eq!(stack.required_worker(), expected_owner);
        }
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("1"), Some("100000")),
                std::ptr::null(),
            )
        };
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        willow_preempt_end();
        assert_eq!(stack.native_frames, 0);
    }

    #[test]
    fn blocking_work_parks_without_stalling_the_scheduler() {
        use crate::scheduler::*;
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;
        static GATE: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);
        static COMPLETED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        unsafe extern "C" fn blocked(_: *mut c_void) -> i32 {
            let gate = GATE.lock().unwrap().take().unwrap();
            let result = crate::blocking::run_owned(move || {
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
                73
            });
            COMPLETED.store(result.unwrap_or(0), std::sync::atomic::Ordering::SeqCst);
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let _watchdog =
            crate::test_sync::Watchdog::new("blocking_work_parks_without_stalling_the_scheduler");
        let clock = crate::test_sync::SchedulerClock::new();
        for cancel in [false, true] {
            reset_global_scheduler_for_test();
            COMPLETED.store(999, std::sync::atomic::Ordering::SeqCst);
            let (send, receive) = mpsc::channel();
            *GATE.lock().unwrap() = Some(receive);
            // SAFETY: The callback accepts a null frame and uses no frame storage.
            let task = unsafe { willow_sched_spawn(blocked, std::ptr::null_mut()) };
            crate::test_sync::drive_until("owned job parked", &clock, || {
                willow_sched_task_state(task) == 7
            });
            assert_eq!(willow_sched_task_state(task), 7);
            assert_eq!(COMPLETED.load(std::sync::atomic::Ordering::SeqCst), 999);
            if cancel {
                willow_sched_cancel(task);
                willow_sched_run_until(task);
                assert_eq!(COMPLETED.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
            send.send(()).unwrap();
            if !cancel {
                willow_sched_run_until(task);
                assert_eq!(COMPLETED.load(std::sync::atomic::Ordering::SeqCst), 73);
            }
            crate::blocking::test_support::wait_until("owned job completes", || {
                crate::blocking::willow_blocking_active_jobs() == 0
                    && crate::blocking::willow_blocking_queued_jobs() == 0
            });
        }
        reset_global_scheduler_for_test();
    }

    #[test]
    fn owned_work_backpressure_cancellation_drops_unsubmitted_jobs() {
        use crate::blocking::test_support::*;
        use crate::scheduler::*;
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        static RAN: AtomicUsize = AtomicUsize::new(0);
        struct Owned;
        impl Drop for Owned {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
            }
        }
        unsafe extern "C" fn blocked(_: *mut c_void) -> i32 {
            let owned = Owned;
            assert!(
                crate::blocking::run_owned(move || {
                    RAN.fetch_add(1, Ordering::SeqCst);
                    drop(owned);
                })
                .is_none()
            );
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new(
            "owned_work_backpressure_cancellation_drops_unsubmitted_jobs",
        );
        let clock = crate::test_sync::SchedulerClock::new();
        for count in [1, 16, 64] {
            reset_global_scheduler_for_test();
            DROPS.store(0, Ordering::SeqCst);
            RAN.store(0, Ordering::SeqCst);
            let mut stalled = stall_pool_threads();
            stalled.fill_queue_gated(crate::blocking::willow_blocking_queue_capacity() as usize);
            let ids: Vec<_> = (0..count)
                // SAFETY: The callback accepts a null frame and uses no frame storage.
                .map(|_| unsafe { willow_sched_spawn(blocked, std::ptr::null_mut()) })
                .collect();
            crate::test_sync::drive_until("all owned jobs wait for slots", &clock, || {
                crate::blocking::willow_blocking_slot_waiters() == count
                    && ids.iter().all(|&id| willow_sched_task_state(id) == 7)
            });
            assert_eq!(crate::blocking::willow_blocking_slot_waiters(), count);
            for &id in ids.iter().rev() {
                willow_sched_cancel(id);
            }
            for &id in &ids {
                willow_sched_run_until(id);
            }
            assert_eq!(DROPS.load(Ordering::SeqCst), count as usize);
            assert_eq!(RAN.load(Ordering::SeqCst), 0);
            assert_eq!(crate::blocking::willow_blocking_slot_waiters(), 0);
            println!(
                "owned-backpressure tasks={count} drops={count} jobs_run=0 remaining_waiters=0"
            );
            stalled.release_all();
            wait_until("pool drains", || {
                crate::blocking::willow_blocking_queued_jobs() == 0
                    && crate::blocking::willow_blocking_active_jobs() == 0
            });
        }
        reset_global_scheduler_for_test();
    }

    #[test]
    fn legacy_timer_wait_completes_through_cooperative_boundary() {
        use crate::scheduler::*;
        unsafe extern "C" fn sleep(_: *mut c_void) -> i32 {
            let future = crate::future::LegacyFutureOwner::new(
                crate::future::WillowFutureVoid::sleep_after_millis(5),
            );
            future.get().block_until_ready();
            assert!(future.get().is_ready());
            future.get().block_until_ready();
            RUNTIME_POLL_READY
        }
        unsafe extern "C" fn poll(_: *mut c_void) -> i32 {
            // SAFETY: The supplied callback matches this frame layout; the frame storage
            // remains live across scheduling and callback execution.
            let result = unsafe { willow_task_stack_enter(sleep, std::ptr::null_mut()) };
            willow_task_stack_leave();
            assert!(result == crate::task::RUNTIME_POLL_PENDING || result == RUNTIME_POLL_READY);
            result
        }
        let _guard = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("legacy cooperative timer completion");
        let clock = crate::test_sync::SchedulerClock::new();
        reset_global_scheduler_for_test();
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let task = (unsafe { willow_sched_spawn_cooperative(poll, std::ptr::null_mut()) }) as u64;
        crate::test_sync::drive_until("cooperative legacy timer parked", &clock, || {
            willow_sched_task_state(task) == 2
        });
        assert_eq!(willow_sched_task_state(task), 2);
        clock.advance(std::time::Duration::from_millis(4));
        willow_sched_run_until(task);
        reset_global_scheduler_for_test();
    }

    #[test]
    fn legacy_timer_wait_parks_and_cancels_without_sleeping_worker() {
        use crate::scheduler::*;
        unsafe extern "C" fn sleeper(_: *mut c_void) -> i32 {
            let future = crate::future::LegacyFutureOwner::new(
                crate::future::WillowFutureVoid::sleep_after_millis(30),
            );
            future.get().block_until_ready();
            assert_ne!(cancelled(), 0);
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new(
            "legacy_timer_wait_parks_and_cancels_without_sleeping_worker",
        );
        let clock = crate::test_sync::SchedulerClock::new();
        reset_global_scheduler_for_test();
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let task = unsafe { willow_sched_spawn(sleeper, std::ptr::null_mut()) };
        crate::test_sync::drive_until("native timer parked", &clock, || {
            willow_sched_task_state(task) == 2
        });
        assert_eq!(willow_sched_task_state(task), 2);
        willow_sched_cancel(task);
        willow_sched_run_until(task);
        reset_global_scheduler_for_test();
    }

    /// `sleep(ms)` keeps one absolute deadline: early wakes re-park the task for
    /// the remaining time and never restart the full duration.
    #[test]
    fn task_sleep_rechecks_its_deadline_after_early_wakes() {
        use crate::scheduler::*;
        static DONE: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn sleeper(_: *mut c_void) -> i32 {
            willow_task_sleep(8);
            DONE.fetch_add(1, Ordering::SeqCst);
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let _watchdog =
            crate::test_sync::Watchdog::new("task_sleep_rechecks_its_deadline_after_early_wakes");
        let clock = crate::test_sync::SchedulerClock::new();
        reset_global_scheduler_for_test();
        DONE.store(0, Ordering::SeqCst);
        let sleeps = crate::test_sync::count("legacy_future_sleep_await");
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let task = unsafe { willow_sched_spawn(sleeper, std::ptr::null_mut()) };
        crate::test_sync::drive_until("sleeper parked", &clock, || {
            willow_sched_task_state(task) == 2
        });
        // Each `drive_until` advances the virtual clock by 1 ms after its
        // observation, so these early wakes land at 1..=7 ms, all before the
        // 8 ms deadline, and each must re-park.
        for wake in 1..=7 {
            willow_sched_wake(task);
            crate::test_sync::drive_until("sleeper re-parked after an early wake", &clock, || {
                willow_sched_task_state(task) == 2
            });
            assert_eq!(DONE.load(Ordering::SeqCst), 0, "woke early at wake {wake}");
        }
        willow_sched_run_until(task);
        assert_eq!(DONE.load(Ordering::SeqCst), 1);
        assert_eq!(
            crate::test_sync::count("legacy_future_sleep_await"),
            sleeps + 1,
            "one sleep call, one deadline"
        );
        reset_global_scheduler_for_test();
    }

    #[test]
    fn sleep_past_the_instant_range_does_not_panic() {
        let future = crate::future::WillowFutureVoid::sleep_after_millis(i64::MAX);
        assert!(!future.is_ready());
    }

    #[test]
    fn timer_value_wait_parks_and_cancels_without_sleeping_worker() {
        use crate::scheduler::*;
        unsafe extern "C" fn sleeper(_: *mut c_void) -> i32 {
            let value = crate::timer::willow_timer_value_sleep(30);
            crate::timer::willow_timer_value_await(value);
            assert_ne!(cancelled(), 0);
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new(
            "timer_value_wait_parks_and_cancels_without_sleeping_worker",
        );
        let clock = crate::test_sync::SchedulerClock::new();
        reset_global_scheduler_for_test();
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let task = unsafe { willow_sched_spawn(sleeper, std::ptr::null_mut()) };
        crate::test_sync::drive_until("native timer parked", &clock, || {
            willow_sched_task_state(task) == 2
        });
        assert_eq!(willow_sched_task_state(task), 2);
        willow_sched_cancel(task);
        willow_sched_run_until(task);
        reset_global_scheduler_for_test();
    }

    #[test]
    fn affinity_lease_is_released_by_recycle_and_drop() {
        let _guard = crate::gc::isolated_runtime();
        crate::scheduler::reset_global_scheduler_for_test();
        unsafe extern "C" fn ready(_: *mut c_void) -> i32 {
            RUNTIME_POLL_READY
        }
        assert_eq!(required_workers(), 0);
        let stack = NativeStack::acquire(ready, std::ptr::null_mut());
        assert_eq!(required_workers(), stack.worker + 1);
        NativeStack::recycle(stack);
        assert_eq!(required_workers(), 0);
        let stack = NativeStack::acquire_cleanup_in(
            crate::runtime::current(),
            cleanup_noop,
            std::ptr::null_mut(),
        );
        assert_eq!(required_workers(), stack.worker + 1);
        drop(stack);
        assert_eq!(required_workers(), 0);

        unsafe extern "C" fn cleanup_noop(_: *mut c_void) {}
    }

    /// A burst of live tasks must not pin its stacks to the worker forever;
    /// the pool keeps at most its cap and reuses what it keeps.
    #[test]
    fn idle_stack_pool_keeps_at_most_its_cap() {
        let _guard = crate::gc::isolated_runtime();
        crate::scheduler::reset_global_scheduler_for_test();
        unsafe extern "C" fn ready(_: *mut c_void) -> i32 {
            RUNTIME_POLL_READY
        }
        IDLE_STACKS.with(|pool| pool.borrow_mut().clear());
        let burst: Vec<_> = (0..IDLE_STACK_LIMIT + 8)
            .map(|_| NativeStack::acquire(ready, std::ptr::null_mut()))
            .collect();
        let kept: std::collections::HashSet<usize> = burst
            .iter()
            .take(IDLE_STACK_LIMIT)
            .map(|stack| &**stack as *const NativeStack as usize)
            .collect();
        burst.into_iter().for_each(NativeStack::recycle);
        assert_eq!(
            IDLE_STACKS.with(|pool| pool.borrow().len()),
            IDLE_STACK_LIMIT
        );
        assert_eq!(required_workers(), 0);
        let reused = NativeStack::acquire(ready, std::ptr::null_mut());
        assert!(kept.contains(&(&*reused as *const NativeStack as usize)));
        NativeStack::recycle(reused);
        IDLE_STACKS.with(|pool| pool.borrow_mut().clear());
    }

    #[test]
    fn native_stack_overflow_reports_the_runtime_diagnostic() {
        const CHILD: &str = "WILLOW_TASK_STACK_OVERFLOW_CHILD";
        if std::env::var_os(CHILD).is_some() {
            #[inline(never)]
            fn recurse(depth: usize) -> usize {
                let padding = [1u8; 8192];
                std::hint::black_box(&padding);
                if std::hint::black_box(depth) == 0 {
                    return 0;
                }
                recurse(depth - 1).wrapping_add(std::hint::black_box(padding[0]) as usize)
            }
            unsafe extern "C" fn overflow(_: *mut c_void) -> i32 {
                // SAFETY: The nonempty diagnostic names are byte literals with process
                // lifetime and the supplied lengths fit those literals.
                if std::env::var(CHILD).as_deref() == Ok("named") {
                    // SAFETY: The literal has process lifetime and the length matches it.
                    unsafe {
                        crate::stack_overflow::willow_stack_helper_set(b"recurse".as_ptr(), 7)
                    };
                }
                std::hint::black_box(recurse(1_000_000));
                RUNTIME_POLL_READY
            }
            let mut stack = NativeStack::new(overflow, std::ptr::null_mut());
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) };
            panic!("task stack exhaustion was not fatal");
        }
        for (mode, name) in [("named", "recurse"), ("unknown", "<unknown>")] {
            for size in [None, Some("1048576"), Some("1048577"), Some("16777216")] {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "native_stack::tests::native_stack_overflow_reports_the_runtime_diagnostic",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env(CHILD, mode)
                    .env_remove("WILLOW_TASK_STACK_BYTES");
                if let Some(size) = size {
                    command.env("WILLOW_TASK_STACK_BYTES", size);
                }
                let output = command.output().unwrap();
                assert_eq!(output.status.code(), Some(101), "size={size:?}: {output:?}");
                let bytes = size.unwrap_or("8388608");
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr),
                    format!(
                        "Willow runtime error: task stack overflow while executing function {name}; reduce recursion depth or use an iterative algorithm\nHint: increase WILLOW_TASK_STACK_BYTES (current: {bytes} bytes; valid range: 1048576..1073741824 bytes).\n"
                    ),
                    "size={size:?}: {output:?}"
                );
            }
        }
    }

    #[test]
    fn recycled_stack_preserves_float_locals_and_uses_the_new_frame() {
        let _guard = crate::gc::isolated_runtime();
        unsafe extern "C" fn poll(frame: *mut c_void) -> i32 {
            // SAFETY: The test passes its appropriately typed, aligned state as the callback frame
            // and retains it through suspension.
            let initial = unsafe { *frame.cast::<f64>() };
            let locals = std::array::from_fn::<_, 32, _>(|i| initial + i as f64 * 0.25);
            for _ in 0..20 {
                std::hint::black_box(&locals);
                assert!(suspend());
                for (i, value) in locals.iter().enumerate() {
                    assert_eq!(*value, initial + i as f64 * 0.25);
                }
            }
            // SAFETY: The test passes its appropriately typed, aligned state as the callback frame
            // and retains it through suspension.
            unsafe { *frame.cast::<f64>() = locals.iter().sum() };
            RUNTIME_POLL_READY
        }
        let mut address = None;
        for initial in [1.25, 7.5, -4.0] {
            let mut output = initial;
            let mut stack = NativeStack::acquire(poll, (&mut output as *mut f64).cast());
            let current = std::ptr::from_ref(&*stack);
            assert_eq!(*address.get_or_insert(current), current);
            for _ in 0..20 {
                assert_eq!(
                    // SAFETY: The driver owns the pinned stack exclusively through this resume.
                    unsafe { NativeStack::resume(&mut *stack) },
                    RUNTIME_POLL_PREEMPTED
                );
            }
            assert_eq!(
                // SAFETY: The driver owns the pinned stack exclusively through this resume.
                unsafe { NativeStack::resume(&mut *stack) },
                RUNTIME_POLL_READY
            );
            assert_eq!(
                output,
                (0..32).map(|i| initial + i as f64 * 0.25).sum::<f64>()
            );
            NativeStack::recycle(stack);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_switch_updates_and_restores_thread_stack_bounds() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
        }
        fn bounds() -> (usize, usize) {
            let (mut low, mut high) = (0, 0);
            // SAFETY: The Windows API writes the current thread's bounds to two live usize
            // outputs.
            unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
            let marker = 0u8;
            let address = std::ptr::from_ref(&marker) as usize;
            assert!(low <= address && address < high);
            (low, high)
        }
        unsafe extern "C" fn poll(frame: *mut c_void) -> i32 {
            let task_bounds = bounds();
            // SAFETY: The test passes its appropriately typed, aligned state as the callback frame
            // and retains it through suspension.
            unsafe { *frame.cast::<(usize, usize)>() = task_bounds };
            assert!(suspend());
            // StackLimit may grow as pages are committed; StackBase is fixed.
            assert_eq!(bounds().1, task_bounds.1);
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        let parent = bounds();
        let mut task_bounds = (0usize, 0usize);
        let mut stack = NativeStack::new(poll, std::ptr::from_mut(&mut task_bounds).cast());
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_PREEMPTED
        );
        assert_ne!(task_bounds.1, parent.1);
        assert_eq!(bounds().1, parent.1);
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        assert_eq!(bounds().1, parent.1);
    }

    fn quantum() {
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("1"), Some("10000")),
                std::ptr::null(),
            )
        };
    }

    unsafe extern "C" fn recursive_poll(frame: *mut c_void) -> i32 {
        fn recurse(depth: u64) -> u64 {
            let local = depth + 1;
            if depth == 0 {
                return 1;
            }
            assert_eq!(willow_sync_safepoint(), 0);
            std::hint::black_box(local) + recurse(depth - 1)
        }
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            *frame.cast::<u64>() = recurse(100);
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn native_recursion_resumes_values_without_growing_scheduler_stack() {
        let _guard = crate::gc::isolated_runtime();
        let mut output = 0u64;
        let mut stack = NativeStack::new(recursive_poll, (&mut output as *mut u64).cast());
        let mut yields = 0;
        loop {
            quantum();
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            let result = unsafe { NativeStack::resume(&mut *stack) };
            willow_preempt_end();
            if result == RUNTIME_POLL_READY {
                break;
            }
            assert_eq!(result, RUNTIME_POLL_PREEMPTED);
            yields += 1;
        }
        assert_eq!(yields, 100);
        assert_eq!(output, 5151);
    }

    /// Models generated synchronous safepoints: decrement
    /// the inline countdown, enter the runtime only once it runs out.
    struct CountedLoop {
        safepoints: u64,
        runtime_calls: u64,
        resumes: u64,
        trips: Vec<u64>,
    }

    unsafe extern "C" fn counted_poll(frame: *mut c_void) -> i32 {
        let state = frame.cast::<CountedLoop>();
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        assert!(!counter.is_null());
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            for index in 1..=(*state).safepoints {
                *counter -= 1;
                if *counter <= 0 {
                    (*state).runtime_calls += 1;
                    let before = (*state).resumes;
                    assert_eq!(willow_sync_safepoint(), 0);
                    if (*state).resumes != before {
                        (*state).trips.push(index);
                    }
                }
            }
        }
        RUNTIME_POLL_READY
    }

    fn run_counted(budget: u64, safepoints: u64) -> CountedLoop {
        let mut state = CountedLoop {
            safepoints,
            runtime_calls: 0,
            resumes: 0,
            trips: Vec::new(),
        };
        let config = PreemptConfig::from_env_values(Some(&budget.to_string()), Some("100000"));
        let mut stack = NativeStack::new(counted_poll, std::ptr::from_mut(&mut state).cast());
        loop {
            // SAFETY: A null flag binds no storage and is explicitly supported.
            unsafe { begin_quantum(config, std::ptr::null()) };
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            let result = unsafe { NativeStack::resume(&mut *stack) };
            willow_preempt_end();
            if result == RUNTIME_POLL_READY {
                break;
            }
            assert_eq!(result, RUNTIME_POLL_PREEMPTED);
            state.resumes += 1;
        }
        state
    }

    #[test]
    fn inline_countdown_bounds_runtime_calls_and_keeps_budget_trip_points() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        use crate::preempt::{SYNC_POLL_STRIDE, SYNC_POLL_STRIDE_MAX};
        let _guard = crate::gc::isolated_runtime();
        for (budget, safepoints) in [(1000, 10_000), (1000, 100_000), (1, 50), (64, 640)] {
            let state = run_counted(budget, safepoints);
            // Unbatched checks trip at exactly every `budget`-th safepoint.
            let expected: Vec<u64> = (1..=safepoints / budget).map(|k| k * budget).collect();
            assert_eq!(state.trips, expected, "budget {budget}");
            assert_eq!(state.resumes, safepoints / budget);
            // The first call charges one safepoint, then each quantum is
            // covered by grants of between SYNC_POLL_STRIDE and
            // SYNC_POLL_STRIDE_MAX safepoints; the stride adapts to the clock.
            let quanta = safepoints / budget;
            let calls = |stride: u64| {
                1 + (budget - 1).div_ceil(stride) + (quanta - 1) * budget.div_ceil(stride)
            };
            assert!(
                (calls(SYNC_POLL_STRIDE_MAX)..=calls(SYNC_POLL_STRIDE))
                    .contains(&state.runtime_calls),
                "budget {budget}, safepoints {safepoints}: {}",
                state.runtime_calls
            );
            assert!(state.runtime_calls <= safepoints / SYNC_POLL_STRIDE + 2 * quanta);
        }
    }

    struct BoundaryBudget {
        budget: u64,
        async_prefix: u64,
        helpers: u64,
        polls_per_helper: u64,
        poll_entries: u64,
        completed_helpers: u64,
        async_checks_until_trip: u64,
    }

    /// The task frame is a real managed async frame (spawn publishes its
    /// reference slots); its scalar slot 0 points at the test's state.
    fn boundary_budget_frame(state: &mut BoundaryBudget) -> *mut c_void {
        let frame = crate::async_frame::willow_async_frame_alloc(1, 0);
        assert!(!frame.is_null());
        // SAFETY: the fresh frame holds one scalar word slot after its header.
        unsafe { *boundary_budget_slot(frame) = std::ptr::from_mut(state) };
        frame
    }

    fn boundary_budget_slot(frame: *mut c_void) -> *mut *mut BoundaryBudget {
        // SAFETY: frames from `boundary_budget_frame` hold slot 0.
        unsafe {
            frame
                .cast::<u8>()
                .add(crate::async_frame::async_frame_slot_offset(0))
                .cast()
        }
    }

    fn boundary_budget_state(frame: *mut c_void) -> *mut BoundaryBudget {
        // SAFETY: slot 0 was written before the task was spawned.
        unsafe { *boundary_budget_slot(frame) }
    }

    unsafe extern "C" fn boundary_budget_helper(frame: *mut c_void) -> i32 {
        let state = boundary_budget_state(frame);
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            for _ in 0..(*state).polls_per_helper {
                *counter -= 1;
                if *counter <= 0 {
                    willow_sync_safepoint();
                }
            }
        }
        RUNTIME_POLL_READY
    }

    unsafe extern "C" fn boundary_budget_cooperative_poll(frame: *mut c_void) -> i32 {
        let _clock = crate::preempt::test_clock::TestClock::new();
        use crate::scheduler::{willow_task_stack_enter, willow_task_stack_leave};
        let state = boundary_budget_state(frame);
        // Keep the real cooperative task/ABI boundary but use deterministic,
        // per-test configuration instead of changing process-global env.
        let config = PreemptConfig::from_env_values(
            // SAFETY: The test passes its appropriately typed, aligned state as the callback frame
            // and retains it through suspension.
            Some(&unsafe { (*state).budget }.to_string()),
            Some("100000"),
        );
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe { begin_quantum(config, std::ptr::null()) };
        assert!(crate::preempt::willow_sync_poll_counter().is_null());
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            if (*state).poll_entries == 0 {
                for _ in 0..(*state).async_prefix {
                    assert_eq!(crate::preempt::willow_preempt_check(), 0);
                }
            }
            (*state).poll_entries += 1;
            while (*state).completed_helpers < (*state).helpers {
                let result = willow_task_stack_enter(boundary_budget_helper, frame);
                // CURRENT is restored already; leave recycles only a finished
                // helper and preserves a suspended helper for the next poll.
                assert!(crate::preempt::willow_sync_poll_counter().is_null());
                willow_task_stack_leave();
                if result == RUNTIME_POLL_PREEMPTED {
                    return result;
                }
                assert_eq!(result, RUNTIME_POLL_READY);
                (*state).completed_helpers += 1;
            }
            for count in 1..=(*state).budget {
                if crate::preempt::willow_preempt_check() != 0 {
                    (*state).async_checks_until_trip = count;
                    break;
                }
            }
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn cooperative_helper_return_settles_exact_sync_budget() {
        use crate::scheduler::{
            reset_global_scheduler_for_test, willow_sched_run_until, willow_sched_spawn_cooperative,
        };
        let _guard = crate::gc::isolated_runtime();
        for (budget, async_prefix, helpers, polls_per_helper) in [
            (8, 0, 1, 3), // Reviewer reproducer: five checks, not seven.
            (8, 2, 1, 3), // Async -> sync -> async in one quantum.
            (8, 0, 2, 3), // Recycled stack must settle every invocation once.
            (8, 0, 1, 0), // No phantom charge for a bounded helper.
            (8, 0, 1, 1), // Already charged, no pending debt.
            (65, 0, 1, 63),
            (65, 0, 1, 64),
            (1024, 2, 1, 65),  // Exactly exhausted inline batch.
            (1024, 2, 1, 129), // Multiple charged batches, no double charge.
            (1024, 0, 4, 3),
            (1024, 0, 16, 3), // Repeated short helpers do not escape accounting.
            (1024, 0, 256, 3),
            (8, 0, 1, 8),  // Helper completes just after resuming an exhausted quantum.
            (8, 0, 1, 11), // Partial final grant after a suspension.
            (8, 2, 4, 3),  // Resume/recycle boundaries between short helpers.
        ] {
            reset_global_scheduler_for_test();
            let mut state = BoundaryBudget {
                budget,
                async_prefix,
                helpers,
                polls_per_helper,
                poll_entries: 0,
                completed_helpers: 0,
                async_checks_until_trip: 0,
            };
            // SAFETY: The supplied callback matches this frame layout; the frame storage
            // remains live across scheduling and callback execution.
            let id = (unsafe {
                willow_sched_spawn_cooperative(
                    boundary_budget_cooperative_poll,
                    boundary_budget_frame(&mut state),
                )
            }) as u64;
            willow_sched_run_until(id);
            assert_eq!(
                state.async_checks_until_trip,
                budget - (async_prefix + helpers * polls_per_helper) % budget,
                "budget={budget} prefix={async_prefix} helpers={helpers} polls={polls_per_helper}"
            );
            assert_eq!(
                state.poll_entries,
                1 + (async_prefix + helpers * polls_per_helper) / budget
            );
            assert_eq!(state.completed_helpers, helpers);
        }
        reset_global_scheduler_for_test();
    }

    struct MixedPolls {
        total: u64,
        sync_run: u64,
        trips: Vec<u64>,
        resumes: u64,
    }

    // Mirrors the generated async fast path; the last point is charged by
    // the existing hook rather than decrementing it twice.
    unsafe fn batched_async_check(counter: *mut i32) -> i32 {
        // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
        // running stack's poll.
        unsafe {
            if *counter > 1 {
                *counter -= 1;
                0
            } else {
                crate::preempt::willow_preempt_check()
            }
        }
    }

    unsafe extern "C" fn batched_mixed_poll(frame: *mut c_void) -> i32 {
        let state = frame.cast::<MixedPolls>();
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            for index in 1..=(*state).total {
                let before = (*state).resumes;
                if index % ((*state).sync_run + 1) == 0 {
                    if batched_async_check(counter) != 0 {
                        suspend();
                    }
                } else {
                    *counter -= 1;
                    if *counter <= 0 {
                        willow_sync_safepoint();
                    }
                }
                if before != (*state).resumes {
                    (*state).trips.push(index);
                }
            }
        }
        RUNTIME_POLL_READY
    }

    unsafe extern "C" fn suppressed_batched_native_poll(frame: *mut c_void) -> i32 {
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        let (prefix, suppressed, nested) = unsafe { *frame.cast::<(u64, u64, bool)>() };
        let counter = crate::preempt::willow_async_poll_counter();
        for _ in 0..prefix {
            // SAFETY: The active task owns the countdown word. The pointer stays valid throughout
            // the running stack's poll.
            assert_eq!(unsafe { batched_async_check(counter) }, 0);
        }
        crate::preempt::willow_preempt_enter_no_preempt();
        for _ in 0..suppressed {
            // SAFETY: The active task owns the countdown word. The pointer stays valid throughout
            // the running stack's poll.
            assert_eq!(unsafe { batched_async_check(counter) }, 0);
        }
        if nested {
            crate::preempt::willow_preempt_enter_no_preempt();
            for _ in 0..130 {
                // SAFETY: The active task owns the countdown word. The pointer stays valid
                // throughout the running stack's poll.
                assert_eq!(unsafe { batched_async_check(counter) }, 0);
            }
            crate::preempt::willow_preempt_leave_no_preempt();
            for _ in 0..suppressed {
                // SAFETY: The active task owns the countdown word. The pointer stays valid
                // throughout the running stack's poll.
                assert_eq!(unsafe { batched_async_check(counter) }, 0);
            }
        }
        crate::preempt::willow_preempt_leave_no_preempt();
        for n in 1..=100 - prefix {
            assert_eq!(
                // SAFETY: The active task owns the countdown word. The pointer stays valid
                // throughout the running stack's poll.
                unsafe { batched_async_check(counter) },
                i32::from(n == 100 - prefix),
                "prefix={prefix} suppressed={suppressed} nested={nested} remaining point={n}"
            );
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn native_batched_no_preempt_preserves_partial_debt() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        for prefix in [0u64, 1, 20, 63, 64, 65, 99] {
            for suppressed in [0u64, 5, 63, 64, 65, 200] {
                for nested in [false, true] {
                    let mut state = (prefix, suppressed, nested);
                    let mut stack = NativeStack::new(
                        suppressed_batched_native_poll,
                        std::ptr::from_mut(&mut state).cast(),
                    );
                    // SAFETY: A null flag binds no storage and is explicitly supported.
                    unsafe {
                        begin_quantum(
                            PreemptConfig::from_env_values(Some("100"), Some("100000")),
                            std::ptr::null(),
                        )
                    };
                    assert_eq!(
                        // SAFETY: The driver owns the pinned stack exclusively through this
                        // resume.
                        unsafe { NativeStack::resume(&mut *stack) },
                        RUNTIME_POLL_READY
                    );
                    willow_preempt_end();
                }
            }
        }
    }

    #[test]
    fn batched_async_and_sync_share_exact_budget() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        for budget in [1u64, 2, 3, 63, 64, 65, 127, 1024] {
            for sync_run in [0, 1, 2, 7, 63, 64, 100] {
                let mut state = MixedPolls {
                    total: budget * 10,
                    sync_run,
                    trips: Vec::new(),
                    resumes: 0,
                };
                let config =
                    PreemptConfig::from_env_values(Some(&budget.to_string()), Some("100000"));
                let mut stack =
                    NativeStack::new(batched_mixed_poll, std::ptr::from_mut(&mut state).cast());
                loop {
                    // SAFETY: A null flag binds no storage and is explicitly supported.
                    unsafe { begin_quantum(config, std::ptr::null()) };
                    // SAFETY: The driver owns the pinned stack exclusively through this resume.
                    let result = unsafe { NativeStack::resume(&mut *stack) };
                    willow_preempt_end();
                    if result == RUNTIME_POLL_READY {
                        break;
                    }
                    assert_eq!(result, RUNTIME_POLL_PREEMPTED);
                    state.resumes += 1;
                }
                assert_eq!(
                    state.trips,
                    (1..=10).map(|n| n * budget).collect::<Vec<_>>(),
                    "budget={budget} sync_run={sync_run}"
                );
            }
        }
    }

    unsafe extern "C" fn mixed_poll(frame: *mut c_void) -> i32 {
        let state = frame.cast::<MixedPolls>();
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            for index in 1..=(*state).total {
                let before = (*state).resumes;
                if index % ((*state).sync_run + 1) == 0 {
                    if crate::preempt::willow_preempt_check() != 0 {
                        suspend();
                    }
                } else {
                    *counter -= 1;
                    if *counter <= 0 {
                        willow_sync_safepoint();
                    }
                }
                if before != (*state).resumes {
                    (*state).trips.push(index);
                }
            }
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn mixed_sync_async_safepoints_share_exact_budget() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        for budget in [1u64, 3, 8, 64, 65, 1024] {
            for sync_run in [0, 1, 2, 7, 63, 64, 100] {
                let mut state = MixedPolls {
                    total: budget * 10,
                    sync_run,
                    trips: Vec::new(),
                    resumes: 0,
                };
                let config =
                    PreemptConfig::from_env_values(Some(&budget.to_string()), Some("100000"));
                let mut stack = NativeStack::new(mixed_poll, std::ptr::from_mut(&mut state).cast());
                loop {
                    // SAFETY: A null flag binds no storage and is explicitly supported.
                    unsafe { begin_quantum(config, std::ptr::null()) };
                    // SAFETY: The driver owns the pinned stack exclusively through this resume.
                    let result = unsafe { NativeStack::resume(&mut *stack) };
                    willow_preempt_end();
                    if result == RUNTIME_POLL_READY {
                        break;
                    }
                    assert_eq!(result, RUNTIME_POLL_PREEMPTED);
                    state.resumes += 1;
                }
                let expected: Vec<_> = (1..=10).map(|n| n * budget).collect();
                assert_eq!(state.trips, expected, "budget={budget} sync_run={sync_run}");
            }
        }
    }

    unsafe extern "C" fn partial_grant_across_wait(frame: *mut c_void) -> i32 {
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
        // running stack's poll.
        unsafe {
            // Charge one, then consume only part of a 64-poll grant.
            *counter -= 1;
            willow_sync_safepoint();
            *counter -= 2;
            suspend_with_result(crate::task::RUNTIME_POLL_PENDING);
            // The scheduler resumes with a smaller budget. A stale grant
            // would incorrectly let this first new safepoint keep running.
            *counter -= 1;
            if *counter <= 0 {
                willow_sync_safepoint();
            }
            *frame.cast::<bool>() = true;
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn sync_inline_grant_is_invalidated_after_runtime_wait() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        let mut finished = false;
        let mut stack = NativeStack::new(
            partial_grant_across_wait,
            std::ptr::from_mut(&mut finished).cast(),
        );
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("1024"), Some("100000")),
                std::ptr::null(),
            )
        };
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            crate::task::RUNTIME_POLL_PENDING
        );
        willow_preempt_end();
        quantum();
        // SAFETY: The driver owns the pinned stack exclusively through this resume.
        let result = unsafe { NativeStack::resume(&mut *stack) };
        willow_preempt_end();
        // Drain the stack before asserting so a regression cannot panic in
        // NativeStack::drop while a generated activation remains suspended.
        let finished_before_resume = finished;
        if result == RUNTIME_POLL_PREEMPTED {
            quantum();
            assert_eq!(
                // SAFETY: The driver owns the pinned stack exclusively through this resume.
                unsafe { NativeStack::resume(&mut *stack) },
                RUNTIME_POLL_READY
            );
            willow_preempt_end();
        }
        assert_eq!(result, RUNTIME_POLL_PREEMPTED);
        assert!(!finished_before_resume);
        assert!(finished);
    }

    unsafe extern "C" fn partial_grant_across_nested_quantum(frame: *mut c_void) -> i32 {
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        // SAFETY: The active task owns the countdown word. The pointer stays valid throughout the
        // running stack's poll.
        unsafe {
            *counter -= 1;
            willow_sync_safepoint();
            *counter -= 2;
            // SchedulerDriveGuard restores the outer task with a fresh
            // quantum, without a NativeStack::resume for that outer task.
            quantum();
            *counter -= 1;
            if *counter <= 0 {
                willow_sync_safepoint();
            }
            *frame.cast::<bool>() = true;
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn sync_inline_grant_is_invalidated_after_nested_quantum() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        let mut finished = false;
        let mut stack = NativeStack::new(
            partial_grant_across_nested_quantum,
            std::ptr::from_mut(&mut finished).cast(),
        );
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("1024"), Some("100000")),
                std::ptr::null(),
            )
        };
        // SAFETY: The driver owns the pinned stack exclusively through this resume.
        let result = unsafe { NativeStack::resume(&mut *stack) };
        willow_preempt_end();
        let finished_before_resume = finished;
        if result == RUNTIME_POLL_PREEMPTED {
            quantum();
            assert_eq!(
                // SAFETY: The driver owns the pinned stack exclusively through this resume.
                unsafe { NativeStack::resume(&mut *stack) },
                RUNTIME_POLL_READY
            );
            willow_preempt_end();
        }
        assert_eq!(result, RUNTIME_POLL_PREEMPTED);
        assert!(!finished_before_resume);
        assert!(finished);
    }

    unsafe extern "C" fn suppressed_mixed_poll(frame: *mut c_void) -> i32 {
        use crate::preempt::{
            willow_preempt_check, willow_preempt_enter_no_preempt, willow_preempt_leave_no_preempt,
        };
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        willow_preempt_enter_no_preempt();
        willow_preempt_enter_no_preempt();
        for _ in 0..100 {
            // SAFETY: The active task owns the countdown word. The pointer stays valid throughout
            // the running stack's poll.
            unsafe {
                *counter -= 1;
            }
            // SAFETY: The active task owns the countdown word. The pointer stays valid throughout
            // the running stack's poll.
            if unsafe { *counter } <= 0 {
                willow_sync_safepoint();
            }
            assert_eq!(willow_preempt_check(), 0);
        }
        willow_preempt_leave_no_preempt();
        assert_eq!(willow_preempt_check(), 0);
        willow_preempt_leave_no_preempt();
        // The region did not consume either of the shared budget's two units.
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            *frame.cast::<[i32; 2]>() = [willow_preempt_check(), willow_preempt_check()];
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn mixed_sync_async_no_preempt_region_preserves_budget() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        let mut checks = [-1; 2];
        let mut stack = NativeStack::new(
            suppressed_mixed_poll,
            std::ptr::from_mut(&mut checks).cast(),
        );
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("2"), Some("100000")),
                std::ptr::null(),
            )
        };
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        willow_preempt_end();
        assert_eq!(checks, [0, 1]);
    }

    struct MixedDeadline {
        sync_last: bool,
        expires: bool,
        reached_end: bool,
    }

    unsafe extern "C" fn mixed_deadline_poll(frame: *mut c_void) -> i32 {
        let state = frame.cast::<MixedDeadline>();
        crate::preempt::test_clock::TestClock::advance(std::time::Duration::from_millis(6));
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        if unsafe { (*state).sync_last } {
            crate::preempt::willow_preempt_check();
        } else {
            willow_sync_safepoint();
        }
        // Crossing the original 10ms deadline must trip even though the first
        // check ran 6ms into the quantum; rearming there would incorrectly wait.
        // SAFETY: The fixture retains this typed state through suspension.
        let remaining = if unsafe { (*state).expires } { 4 } else { 3 };
        crate::preempt::test_clock::TestClock::advance(std::time::Duration::from_millis(remaining));
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        if unsafe { (*state).sync_last } {
            willow_sync_safepoint();
        } else if crate::preempt::willow_preempt_check() != 0 {
            suspend();
        }
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            (*state).reached_end = true;
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn mixed_sync_async_share_deadline_without_rearming() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        let _guard = crate::gc::isolated_runtime();
        for sync_last in [false, true] {
            for expires in [false, true] {
                let mut state = MixedDeadline {
                    sync_last,
                    expires,
                    reached_end: false,
                };
                let config = PreemptConfig::from_env_values(Some("1000000000000"), Some("10"));
                let mut stack =
                    NativeStack::new(mixed_deadline_poll, std::ptr::from_mut(&mut state).cast());
                // SAFETY: A null flag binds no storage and is explicitly supported.
                unsafe { begin_quantum(config, std::ptr::null()) };
                // SAFETY: The driver owns the pinned stack exclusively through this resume.
                let result = unsafe { NativeStack::resume(&mut *stack) };
                willow_preempt_end();
                let reached_end = state.reached_end;
                // Drain even an unexpected early suspension before asserting.
                let mut resumed = result;
                while resumed != RUNTIME_POLL_READY {
                    // SAFETY: A null flag binds no storage and is explicitly supported.
                    unsafe { begin_quantum(config, std::ptr::null()) };
                    // SAFETY: The driver owns the pinned stack exclusively through this resume.
                    resumed = unsafe { NativeStack::resume(&mut *stack) };
                    willow_preempt_end();
                }
                if expires {
                    assert_eq!(result, RUNTIME_POLL_PREEMPTED);
                    assert!(!reached_end);
                } else {
                    assert_eq!(result, RUNTIME_POLL_READY);
                    assert!(reached_end);
                }
            }
        }
    }

    unsafe extern "C" fn timed_poll(frame: *mut c_void) -> i32 {
        let state = frame.cast::<CountedLoop>();
        let (counter, stop) = crate::generated_context::published_sync_gates();
        assert_eq!(counter, crate::preempt::willow_sync_poll_counter());
        assert_eq!(stop, crate::gc::willow_gc_stop_flag());
        // SAFETY: The test passes its appropriately typed, aligned state as the callback frame and
        // retains it through suspension.
        unsafe {
            // Fifty virtual 20us steps reach the deadline. Even the largest
            // inline grant must check within one further batch. A missing
            // time check returns READY and fails rather than hanging the test.
            let limit = 50 + crate::preempt::SYNC_POLL_STRIDE_MAX;
            while (*state).resumes == 0 && (*state).safepoints < limit {
                (*state).safepoints += 1;
                crate::preempt::test_clock::TestClock::advance(std::time::Duration::from_micros(
                    20,
                ));
                *counter -= 1;
                if *counter <= 0 {
                    (*state).runtime_calls += 1;
                    assert_eq!(willow_sync_safepoint(), 0);
                }
            }
        }
        RUNTIME_POLL_READY
    }

    #[test]
    fn inline_countdown_still_honors_the_time_quantum() {
        let _clock = crate::preempt::test_clock::TestClock::new();
        use crate::preempt::SYNC_POLL_STRIDE;
        let _guard = crate::gc::isolated_runtime();
        let mut state = CountedLoop {
            safepoints: 0,
            runtime_calls: 0,
            resumes: 0,
            trips: Vec::new(),
        };
        let mut stack = NativeStack::new(timed_poll, std::ptr::from_mut(&mut state).cast());
        // A budget that cannot trip: only the 1ms time quantum preempts.
        let config = PreemptConfig::from_env_values(Some("1000000000000"), Some("1"));
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe { begin_quantum(config, std::ptr::null()) };
        // SAFETY: The driver owns the pinned stack exclusively through this resume.
        let result = unsafe { NativeStack::resume(&mut *stack) };
        willow_preempt_end();
        assert_eq!(result, RUNTIME_POLL_PREEMPTED);
        state.resumes += 1;
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe { begin_quantum(config, std::ptr::null()) };
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        willow_preempt_end();
        assert!(state.runtime_calls <= state.safepoints.div_ceil(SYNC_POLL_STRIDE) + 1);
    }

    fn set_reference(name: &str) {
        let ptr = crate::string::willow_string_from_str(name);
        // SAFETY: The fixture supplies Willow strings allocated in the isolated heap and kept
        // live through this call.
        unsafe {
            crate::reference_debug::willow_debug_reference_call(
                ptr, 1, 1, ptr, ptr, ptr, ptr, ptr, ptr,
            )
        };
    }

    unsafe extern "C" fn reference_poll(_: *mut c_void) -> i32 {
        crate::reference_debug::willow_debug_reference_call_scope_push();
        set_reference("outer-task-call");
        crate::reference_debug::willow_debug_reference_call_scope_push();
        set_reference("inner-task-call");
        assert!(suspend());
        assert_eq!(
            crate::reference_debug::current_reference_call()
                .unwrap()
                .callee,
            "inner-task-call"
        );
        crate::reference_debug::clear_current_reference_call();
        assert_eq!(
            crate::reference_debug::current_reference_call()
                .unwrap()
                .callee,
            "outer-task-call"
        );
        crate::reference_debug::clear_current_reference_call();
        RUNTIME_POLL_READY
    }

    #[test]
    fn suspended_stack_keeps_nested_reference_context_private() {
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::willow_gc_init() };
        let saved = crate::reference_debug::replace_current(Default::default());
        let mut stack = NativeStack::new(reference_poll, std::ptr::null_mut());
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_PREEMPTED
        );
        assert!(crate::reference_debug::current_reference_call().is_none());
        set_reference("scheduler-context");
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        assert_eq!(
            crate::reference_debug::current_reference_call()
                .unwrap()
                .callee,
            "scheduler-context"
        );
        crate::reference_debug::replace_current(saved);
    }

    #[test]
    fn task_overflow_names_survive_suspend_peers_and_recycling() {
        let _guard = crate::gc::isolated_runtime();
        const NAMES: [&[u8]; 3] = [b"first", b"second_longer", b"third"];
        unsafe extern "C" fn poll(frame: *mut c_void) -> i32 {
            let name = NAMES[frame as usize % NAMES.len()];
            // SAFETY: The nonempty diagnostic names are byte literals with process lifetime
            // and the supplied lengths fit those literals.
            unsafe {
                crate::stack_overflow::willow_stack_helper_set(name.as_ptr(), name.len() as i64)
            };
            assert!(suspend());
            assert_eq!(
                crate::stack_overflow::replace_task_helper(Some(name)),
                Some(name)
            );
            RUNTIME_POLL_READY
        }
        unsafe extern "C" fn ready(_: *mut c_void) -> i32 {
            RUNTIME_POLL_READY
        }
        for count in [1, 8, 64] {
            let mut stacks: Vec<_> = (0..count)
                .map(|index| NativeStack::acquire(poll, index as *mut c_void))
                .collect();
            for (index, stack) in stacks.iter_mut().enumerate() {
                assert_eq!(
                    // SAFETY: The driver owns the pinned stack exclusively through this resume.
                    unsafe { NativeStack::resume(&mut **stack) },
                    RUNTIME_POLL_PREEMPTED
                );
                assert_eq!(crate::stack_overflow::replace_task_helper(None), None);
                assert_eq!(stack.overflow_helper, Some(NAMES[index % NAMES.len()]));
            }
            for mut stack in stacks {
                assert_eq!(
                    // SAFETY: The driver owns the pinned stack exclusively through this resume.
                    unsafe { NativeStack::resume(&mut *stack) },
                    RUNTIME_POLL_READY
                );
                NativeStack::recycle(stack);
            }
            let mut recycled = NativeStack::acquire(ready, std::ptr::null_mut());
            assert_eq!(recycled.overflow_helper, Some(&b"<unknown>"[..]));
            assert_eq!(
                // SAFETY: The driver owns the pinned stack exclusively through this resume.
                unsafe { NativeStack::resume(&mut *recycled) },
                RUNTIME_POLL_READY
            );
            assert_eq!(crate::stack_overflow::replace_task_helper(None), None);
            NativeStack::recycle(recycled);
        }
    }

    unsafe extern "C" fn trace_poll(_: *mut c_void) -> i32 {
        let name = b"native_helper";
        // SAFETY: The absent name is accepted and the name is a process-lifetime literal.
        unsafe {
            crate::stack_trace::willow_callstack_push(
                name.as_ptr(),
                name.len() as i64,
                std::ptr::null(),
                0,
                1,
                1,
            )
        };
        assert!(suspend());
        assert!(crate::stack_trace::current_call_stack_text().contains("native_helper"));
        crate::stack_trace::willow_callstack_pop();
        RUNTIME_POLL_READY
    }

    #[test]
    fn suspended_stack_keeps_trace_private_on_its_owner_thread() {
        let _guard = crate::gc::isolated_runtime();
        let mut stack = NativeStack::new(trace_poll, std::ptr::null_mut());
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_PREEMPTED
        );
        assert!(!crate::stack_trace::current_call_stack_text().contains("native_helper"));
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        assert!(!crate::stack_trace::current_call_stack_text().contains("native_helper"));
    }

    unsafe extern "C" fn rooted_poll(_: *mut c_void) -> i32 {
        let mut object = crate::gc::willow_alloc(8);
        // SAFETY: The rooted GC object reserves an aligned word for the value across suspension.
        unsafe {
            *object.cast::<u64>() = 0x1234_abcd;
        }
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { crate::gc::willow_push_root(&raw mut object) };
        assert!(suspend());
        // SAFETY: The rooted GC object reserves an aligned word for the value across suspension.
        assert_eq!(unsafe { *object.cast::<u64>() }, 0x1234_abcd);
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { crate::gc::willow_pop_root() };
        RUNTIME_POLL_READY
    }

    #[test]
    fn parked_native_slots_survive_collection_and_leave_no_thread_roots() {
        let _guard = crate::gc::isolated_runtime();
        let depth = crate::gc::gc_thread_root_depth();
        let mut stack = NativeStack::new(rooted_poll, std::ptr::null_mut());
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_PREEMPTED
        );
        assert_eq!(crate::gc::gc_thread_root_depth(), depth);
        crate::gc::willow_gc_collect();
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        assert_eq!(crate::gc::gc_thread_root_depth(), depth);
    }
    #[test]
    fn cancellation_epoch_return_gate_tracks_requests_and_reuse() {
        use crate::generated_context::published_cancel_check_required as pending;
        use crate::task_state::{AtomicTaskState, CancelEpoch};
        let _guard = crate::gc::isolated_runtime();
        unsafe extern "C" fn poll(_: *mut c_void) -> i32 {
            assert_eq!(cancelled(), 0);
            assert!(!pending());
            let stack = CURRENT.get();
            // SAFETY: This poll exclusively owns its active native context.
            let epoch = unsafe { &*(*stack).context.cancel_epoch_source.get() };
            let other = CancelEpoch::new();
            let state = AtomicTaskState::new();
            state.request_cancel(&other);
            assert!(
                !pending(),
                "another runtime's epoch cannot invalidate this gate"
            );
            // Advance this runtime's epoch on another thread, as a cancellation
            // request does. Join is the observation boundary; no timed waits.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        AtomicTaskState::new().request_cancel(epoch);
                    })
                    .join()
                    .unwrap();
            });
            assert!(pending());
            assert_eq!(cancelled(), 0, "this task was not cancelled");
            assert!(!pending(), "the runtime refreshed the same shared cache");
            RUNTIME_POLL_READY
        }
        assert!(!pending(), "thread context has no native cancellation");
        let mut stack = NativeStack::acquire(poll, std::ptr::null_mut());
        for _ in 0..2 {
            assert_eq!(
                // SAFETY: The test owns this stack and the poll accepts a null frame.
                unsafe { NativeStack::resume(&mut *stack) },
                RUNTIME_POLL_READY
            );
            assert!(!pending(), "return restored the outer context");
            NativeStack::recycle(stack);
            stack = NativeStack::acquire(poll, std::ptr::null_mut());
        }
        drop(stack);
    }

    #[test]
    fn unwind_reason_distinguishes_cancel_panic_and_cleanup_suppression() {
        use crate::generated_context::published_cancel_check_required as pending;
        use crate::panic_context::*;
        use willow_abi::unwind_reason::{CANCEL, NONE, PANIC};
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::willow_gc_init() };
        let saved = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(901))));
        unsafe extern "C" fn poll(_: *mut c_void) -> i32 {
            assert!(pending(), "sticky cancellation always uses the runtime");
            assert_eq!(willow_unwind_reason(), CANCEL);
            assert_eq!(willow_panic_active(), 0);
            assert_eq!(willow_panic_depth(), 0);
            willow_panic_enter_defer();
            assert!(willow_panic_recover().is_null());
            willow_panic_leave_defer();

            let message = crate::string::willow_string_from_str("cleanup");
            // SAFETY: The optional source file is null or a current Willow string and the
            // panic path roots its string inputs before allocation.
            unsafe { willow_panic_raise(message, std::ptr::null(), 0, 0) };
            assert_eq!(willow_unwind_reason(), PANIC | CANCEL);
            assert_eq!(willow_panic_depth(), 1);
            cleanup_enter();
            cleanup_enter();
            assert!(pending(), "cleanup suppression is decided by the runtime");
            assert_eq!(willow_unwind_reason(), PANIC);
            willow_panic_enter_defer();
            let info = willow_panic_recover();
            willow_panic_release_recovered(info);
            willow_panic_leave_defer();
            assert_eq!(willow_unwind_reason(), NONE);
            cleanup_leave();
            assert_eq!(willow_unwind_reason(), NONE);
            cleanup_leave();
            assert!(pending(), "recovery never clears sticky cancellation");
            assert_eq!(willow_unwind_reason(), CANCEL);
            assert_eq!(willow_panic_active(), 0);
            RUNTIME_POLL_READY
        }
        let mut stack = NativeStack::new(poll, std::ptr::null_mut());
        stack.cancelled = true;
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        assert_eq!(willow_unwind_reason(), NONE);
        drop(stack);
        replace_current_context(saved);
    }

    /// Reproducible relative ABI call cost; timings are evidence, not a CI gate.
    #[test]
    #[ignore = "manual release microbenchmark"]
    fn unwind_reason_fast_path_measurement() {
        use crate::panic_context::*;
        fn measure(label: &str) {
            for n in [100_000, 1_000_000] {
                for sample in 0..5 {
                    for (name, query) in [
                        (
                            "panic_active",
                            willow_panic_active as extern "C" fn() -> i32,
                        ),
                        ("sync_cancelled", crate::preempt::willow_sync_cancelled),
                        ("unwind_reason", willow_unwind_reason),
                    ] {
                        let query = std::hint::black_box(query);
                        let start = std::time::Instant::now();
                        for _ in 0..n {
                            std::hint::black_box(query());
                        }
                        println!(
                            "state={label} n={n} sample={sample} query={name} ns={}",
                            start.elapsed().as_nanos()
                        );
                    }
                }
            }
        }
        unsafe extern "C" fn poll(_: *mut c_void) -> i32 {
            measure("task-clean");
            let stack = CURRENT.with(Cell::get);
            // SAFETY: Only the currently executing coroutine accesses its pinned stack state here.
            // Its owner retains the allocation across yields.
            unsafe {
                (*stack).cancelled = true;
            }
            measure("task-cancelled");
            cleanup_enter();
            measure("task-cleanup");
            cleanup_leave();
            RUNTIME_POLL_READY
        }
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::willow_gc_init() };
        let saved = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(902))));
        measure("sync-clean");
        let mut stack = NativeStack::new(poll, std::ptr::null_mut());
        assert_eq!(
            // SAFETY: The driver owns the pinned stack exclusively through this resume.
            unsafe { NativeStack::resume(&mut *stack) },
            RUNTIME_POLL_READY
        );
        drop(stack);
        replace_current_context(saved);
    }

    static CANCEL_TARGET: crate::runtime::PerRuntime<std::sync::atomic::AtomicU64> =
        crate::runtime::PerRuntime::new(|| std::sync::atomic::AtomicU64::new(0));
    static DEFER_COUNT: crate::runtime::PerRuntime<std::sync::atomic::AtomicU64> =
        crate::runtime::PerRuntime::new(|| std::sync::atomic::AtomicU64::new(0));
    static PEER_RAN: crate::runtime::PerRuntime<std::sync::atomic::AtomicBool> =
        crate::runtime::PerRuntime::new(|| std::sync::atomic::AtomicBool::new(false));

    unsafe extern "C" fn cancellable_poll(_: *mut c_void) -> i32 {
        fn helper(depth: usize) {
            if depth > 0 {
                helper(depth - 1);
            } else {
                while willow_sync_safepoint() == 0 {
                    std::hint::spin_loop();
                }
            }
            // Model the compiler's cancellation defer edges at every depth.
            assert_ne!(crate::preempt::willow_sync_cancelled(), 0);
            assert_eq!(
                crate::panic_context::willow_unwind_reason(),
                willow_abi::unwind_reason::CANCEL
            );
            assert_eq!(crate::panic_context::willow_panic_active(), 0);
            crate::preempt::willow_sync_cleanup_enter();
            assert_eq!(crate::preempt::willow_sync_cancelled(), 0);
            DEFER_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::preempt::willow_sync_cleanup_leave();
        }
        helper(32);
        crate::scheduler::willow_sync_poll_cancel_cleanup();
        RUNTIME_POLL_READY
    }

    unsafe extern "C" fn cancel_peer(_: *mut c_void) -> i32 {
        PEER_RAN.store(true, std::sync::atomic::Ordering::SeqCst);
        crate::scheduler::willow_sched_cancel(
            CANCEL_TARGET.load(std::sync::atomic::Ordering::SeqCst),
        );
        RUNTIME_POLL_READY
    }

    unsafe extern "C" fn frame_cleanup(_: *mut c_void) {
        assert_eq!(DEFER_COUNT.load(std::sync::atomic::Ordering::SeqCst), 33);
        DEFER_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn synchronous_loop_yields_to_peer_and_cancellation_unwinds_every_frame() {
        let _guard = crate::gc::isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        crate::scheduler::reset_global_scheduler_for_test();
        DEFER_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
        PEER_RAN.store(false, std::sync::atomic::Ordering::SeqCst);
        let frame = crate::async_frame::willow_async_frame_alloc(0, 0);
        // SAFETY: The supplied callback matches this frame layout; the frame storage remains
        // live across scheduling and callback execution.
        let target = unsafe { crate::scheduler::willow_sched_spawn(cancellable_poll, frame) };
        // SAFETY: This task was spawned with the frame layout expected by the cancellation
        // callback.
        unsafe { crate::scheduler::willow_sched_set_cancel_fn(target, frame_cleanup) };
        CANCEL_TARGET.store(target, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        unsafe { crate::scheduler::willow_sched_spawn(cancel_peer, std::ptr::null_mut()) };
        crate::scheduler::willow_sched_run();
        assert!(PEER_RAN.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(DEFER_COUNT.load(std::sync::atomic::Ordering::SeqCst), 34);
        crate::scheduler::reset_global_scheduler_for_test();
    }

    static AFFINITY_THREAD: crate::runtime::PerRuntime<
        std::sync::Mutex<Option<std::thread::ThreadId>>,
    > = crate::runtime::PerRuntime::new(|| std::sync::Mutex::new(None));
    unsafe extern "C" fn affinity_poll(_: *mut c_void) -> i32 {
        let original = std::thread::current().id();
        *AFFINITY_THREAD.lock().unwrap() = Some(original);
        while willow_sync_safepoint() == 0 {
            assert_eq!(std::thread::current().id(), original);
        }
        assert_eq!(std::thread::current().id(), original);
        RUNTIME_POLL_READY
    }
    unsafe extern "C" fn ready_peer(_: *mut c_void) -> i32 {
        RUNTIME_POLL_READY
    }

    #[test]
    fn suspended_native_stack_keeps_os_owner_across_separate_scheduler_drives() {
        let _guard = crate::gc::isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        crate::scheduler::reset_global_scheduler_for_test();
        *AFFINITY_THREAD.lock().unwrap() = None;
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let target =
            unsafe { crate::scheduler::willow_sched_spawn(affinity_poll, std::ptr::null_mut()) };
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let peer =
            unsafe { crate::scheduler::willow_sched_spawn(ready_peer, std::ptr::null_mut()) };
        crate::scheduler::willow_sched_run_until(peer);
        assert!(AFFINITY_THREAD.lock().unwrap().is_some());
        crate::scheduler::willow_sched_cancel(target);
        crate::scheduler::willow_sched_run();
        crate::scheduler::reset_global_scheduler_for_test();
    }

    unsafe extern "C" fn lengthy_async_cleanup(_: *mut c_void) {
        // Production fairness is time-based: 10,000 fast safepoints need not
        // exhaust a quantum. Force the first yield without depending on CPU
        // speed or mutating the process-wide environment.
        // SAFETY: A null flag binds no storage and is explicitly supported.
        unsafe {
            crate::preempt::begin_quantum(
                crate::preempt::PreemptConfig::from_env_values(Some("1"), Some("100000")),
                std::ptr::null(),
            )
        };
        for _ in 0..10_000 {
            assert_eq!(willow_sync_safepoint(), 0);
        }
        assert!(PEER_RAN.load(std::sync::atomic::Ordering::SeqCst));
    }
    unsafe extern "C" fn mark_peer(_: *mut c_void) -> i32 {
        PEER_RAN.store(true, std::sync::atomic::Ordering::SeqCst);
        RUNTIME_POLL_READY
    }

    #[test]
    fn initial_async_cancellation_cleanup_can_yield_its_native_helpers() {
        let _guard = crate::gc::isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        crate::scheduler::reset_global_scheduler_for_test();
        PEER_RAN.store(false, std::sync::atomic::Ordering::SeqCst);
        let frame = crate::async_frame::willow_async_frame_alloc(0, 0);
        // SAFETY: The supplied callback matches this frame layout; the frame storage remains
        // live across scheduling and callback execution.
        let target = unsafe { crate::scheduler::willow_sched_spawn(ready_peer, frame) };
        // SAFETY: This task was spawned with the frame layout expected by the cancellation
        // callback.
        unsafe { crate::scheduler::willow_sched_set_cancel_fn(target, lengthy_async_cleanup) };
        crate::scheduler::willow_sched_cancel(target);
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        unsafe { crate::scheduler::willow_sched_spawn(mark_peer, std::ptr::null_mut()) };
        crate::scheduler::willow_sched_run();
        crate::scheduler::reset_global_scheduler_for_test();
    }
    unsafe extern "C" fn runtime_mapper_poll(_: *mut c_void) -> i32 {
        while willow_sync_safepoint() == 0 {
            std::hint::spin_loop();
        }
        RUNTIME_POLL_READY
    }
    unsafe extern "C" fn runtime_mapper_cleanup(_: *mut c_void) {
        DEFER_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn runtime_poll_without_generated_epilogue_still_runs_registered_cleanup() {
        let _guard = crate::gc::isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        crate::scheduler::reset_global_scheduler_for_test();
        DEFER_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
        let frame = crate::async_frame::willow_async_frame_alloc(0, 0);
        // SAFETY: The supplied callback matches this frame layout; the frame storage remains
        // live across scheduling and callback execution.
        let target = unsafe { crate::scheduler::willow_sched_spawn(runtime_mapper_poll, frame) };
        // SAFETY: This task was spawned with the frame layout expected by the cancellation
        // callback.
        unsafe { crate::scheduler::willow_sched_set_cancel_fn(target, runtime_mapper_cleanup) };
        CANCEL_TARGET.store(target, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        unsafe { crate::scheduler::willow_sched_spawn(cancel_peer, std::ptr::null_mut()) };
        crate::scheduler::willow_sched_run();
        assert_eq!(DEFER_COUNT.load(std::sync::atomic::Ordering::SeqCst), 1);
        crate::scheduler::reset_global_scheduler_for_test();
    }
}
