//! Cooperative cancellation tokens and structured task scopes.
//!
//! `CancellationToken` is a fan-out cancellation source. `attach(task)` is an
//! identity operation on the Task handle that records its task id; cancelling
//! the token requests normal scheduler cancellation for every participant.
//! Child tokens inherit parent cancellation but never propagate upward.
//!
//! `TaskScope` strongly owns the task frames added to it (and child scopes) so
//! their completion can be observed after scheduler reaping. `finish()` closes
//! the scope to new children and returns a Task that visits children in order,
//! parking on one unfinished child through the ordinary task-waiter mechanism.
//! It resolves to `Ok(void)` when all children complete and `Err(Cancelled)` if any child or
//! the scope was cancelled. Task panics retain Willow's process-abort policy.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::gc::GcObjectKind;
use crate::native_frame::{NativeFrameSpec, NativeTaskFrame};

use willow_abi::runtime_type_ids::CANCELLATION_TOKEN_TYPE_ID;
use willow_abi::runtime_type_ids::TASK_SCOPE_TYPE_ID;
const TASK_ID_SLOT: usize = 1;
const SCOPE_FINISH_RESULT_SLOT: usize = 0;
const SCOPE_FINISH_TASK_ID_SLOT: usize = 1;
const SCOPE_FINISH_HANDLE_SLOT: usize = 2;
const SCOPE_FINISH_STATE_SLOT: usize = 3;

struct ScopeFinishFrame;

impl NativeFrameSpec for ScopeFinishFrame {
    const LAYOUT: willow_abi::NativeFrameLayout<'static> = willow_abi::NativeFrameLayout::new(&[
        willow_abi::SlotKind::GcRef,
        willow_abi::SlotKind::Word,
        willow_abi::SlotKind::GcRef,
        willow_abi::SlotKind::NativePtr,
    ]);
    const NAME: &'static str = "TaskScope::finish";
}

unsafe fn scope_finish_frame(frame: *mut c_void) -> NativeTaskFrame<ScopeFinishFrame> {
    // SAFETY: The caller supplies a live frame allocated with ScopeFinishFrame's layout.
    unsafe { NativeTaskFrame::from_raw(frame) }
}

#[derive(Default)]
struct CancellationCore {
    cancelled: AtomicBool,
    tasks: Mutex<HashSet<u64>>,
    children: Mutex<Vec<Weak<CancellationCore>>>,
}

struct CancellationTokenHandle {
    core: Arc<CancellationCore>,
}

impl CancellationCore {
    fn attach(&self, task_id: u64) {
        if task_id == 0 {
            return;
        }
        let cancel_now = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.cancelled.load(Ordering::Acquire) {
                true
            } else {
                // IDs are process-unique and completed task records are reaped.
                // Opportunistic pruning keeps a long-lived token from retaining
                // unbounded historical membership before it is cancelled.
                if tasks.len() >= 64 && tasks.len().is_multiple_of(64) {
                    tasks.retain(|id| crate::scheduler::willow_sched_task_state(*id) != -1);
                }
                tasks.insert(task_id);
                false
            }
        };
        if cancel_now {
            crate::scheduler::willow_sched_cancel(task_id);
        }
    }

    fn child(self: &Arc<Self>) -> Arc<Self> {
        let child = Arc::new(Self::default());
        let cancel_now = {
            let mut children = self
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            children.retain(|child| child.strong_count() > 0);
            if self.cancelled.load(Ordering::Acquire) {
                true
            } else {
                children.push(Arc::downgrade(&child));
                false
            }
        };
        if cancel_now {
            child.cancel();
        }
        child
    }

    fn cancel(&self) {
        let Some((tasks, children)) = self.take_cancel_work() else {
            return;
        };
        for task in tasks {
            crate::scheduler::willow_sched_cancel(task);
        }
        let mut pending = children;
        while let Some(core) = pending.pop() {
            let Some((tasks, children)) = core.take_cancel_work() else {
                continue;
            };
            for task in tasks {
                crate::scheduler::willow_sched_cancel(task);
            }
            pending.extend(children);
        }
    }

    fn take_cancel_work(&self) -> Option<(Vec<u64>, Vec<Arc<CancellationCore>>)> {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return None;
        }
        let tasks = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        let children = {
            let mut children = self
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let live = children
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>();
            children.clear();
            live
        };
        Some((tasks.into_iter().collect(), children))
    }
}

struct ScopedTask {
    id: u64,
    frame: crate::gc::GcRootHandle,
}

// SAFETY: frame pointers name GC-managed async frames. Active frames are also
// scheduler roots; completed frames are traced from the TaskScope handle.
unsafe impl Send for ScopedTask {}

const SCOPE_INITIAL_TASKS: usize = 14;

#[derive(Default)]
struct ScopeState {
    tasks: Vec<ScopedTask>,
    completions: Option<Arc<CompletionQueue>>,
    // Keep insertion order and stable roots in tasks; index only membership.
    #[cfg(not(test))]
    task_ids: crate::id_hash::IdSet<u64>,
    #[cfg(test)]
    task_ids: HashSet<u64, tests::CountingBuildHasher>,
    children: Vec<Arc<ScopeCore>>,
    closing: bool,
    finished: bool,
    saw_cancelled: bool,
    root_scan_limit: usize,
    child_scan_limit: usize,
}

#[derive(Default)]
struct ScopeCore {
    cancelled: AtomicBool,
    state: Mutex<ScopeState>,
    roots: crate::gc::GcRootArena,
    // Stable slot in the Arc allocation, also rewritten by stopped relocation.
    // Parent tracing follows this edge instead of walking every descendant.
    gc_handle: AtomicPtr<u8>,
}

impl Drop for ScopeCore {
    fn drop(&mut self) {
        // A scope owns child cores strongly. Letting the derived field drop walk
        // a long single-child chain recursively can overflow the native stack
        // even though every operational traversal below is iterative. Drain
        // uniquely-owned descendants here; shared children retain their own
        // independent lifetime and run the same logic when their last Arc goes.
        let mut pending = {
            let state = self
                .state
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for task in &state.tasks {
                // Finalization releases the arena itself. Mark readers have
                // exited; report the integer identity without accessing GC.
                crate::frame_lifetime::record(
                    crate::frame_lifetime::FrameEventKind::ScopeOwnerReleased,
                    task.frame.load() as usize,
                    crate::frame_reclaim::current_epoch(),
                    0,
                );
            }
            std::mem::take(&mut state.children)
        };
        while let Some(child) = pending.pop() {
            if let Ok(mut child) = Arc::try_unwrap(child) {
                let state = child
                    .state
                    .get_mut()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                pending.append(&mut state.children);
                // The child's Drop handles only its own tasks, with no recursive children.
            }
        }
    }
}

// The queue contains integer slots only. Frames remain owned by ScopeCore and
// the typed collection. Weak registrations cannot keep an abandoned set alive.
#[derive(Debug, Default)]
struct CompletionQueue {
    state: Mutex<CompletionState>,
    #[cfg(test)]
    wait_gate: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
}

#[derive(Debug, Default)]
struct CompletionState {
    ready: VecDeque<i64>,
    remaining: usize,
    waiter: Option<u64>,
    counts: crate::observation::Value<[usize; 4]>,
}

#[derive(Debug)]
pub(crate) struct CompletionRegistration {
    queue: Weak<CompletionQueue>,
    index: i64,
}

impl CompletionRegistration {
    pub(crate) fn publish(self) {
        if let Some(queue) = self.queue.upgrade() {
            let waiter = {
                let mut state = queue.state.lock().unwrap_or_else(|p| p.into_inner());
                state.ready.push_back(self.index);
                state.counts.observe_mut(|c| c[1] += 1);
                state.waiter
            };
            if let Some(waiter) = waiter {
                crate::scheduler::willow_sched_wake(waiter);
            }
        }
    }
}

impl CompletionQueue {
    fn register(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.remaining += 1;
        state.counts.observe_mut(|c| c[0] += 1);
    }

    fn poll(&self, waiter: u64) -> Option<i64> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.counts.observe_mut(|c| c[2] += 1);
        if state.waiter.is_some_and(|owner| owner != waiter) {
            return Some(-2); // Only one outstanding next_index task is permitted.
        }
        if let Some(index) = state.ready.pop_front() {
            state.remaining -= 1;
            state.counts.observe_mut(|c| c[3] += 1);
            state.waiter = None;
            Some(index)
        } else if state.remaining == 0 {
            state.waiter = None;
            Some(-1)
        } else {
            #[cfg(test)]
            if let Some((entered, release)) = &self.wait_gate {
                entered.wait();
                release.wait();
            }
            state.waiter = Some(waiter);
            None
        }
    }

    fn unregister(&self, waiter: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.waiter == Some(waiter) {
            state.waiter = None;
        }
    }
}

struct TaskScopeHandle {
    core: Arc<ScopeCore>,
}

impl ScopeCore {
    /// # Safety
    /// A non-null frame must be the current payload of the live task frame identified by id
    /// and remain reachable through registration.
    unsafe fn add(&self, id: u64, frame: *mut u8) {
        let cancel_now = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.cancelled.load(Ordering::Acquire) || state.closing || state.finished {
                true
            } else {
                if state.tasks.is_empty() {
                    // A scope that spawns usually spawns several: skip the
                    // smallest table and vector sizes and their rehash copies.
                    state.task_ids.reserve(SCOPE_INITIAL_TASKS);
                    state.tasks.reserve(SCOPE_INITIAL_TASKS);
                }
                if state.task_ids.insert(id) {
                    state.tasks.push(ScopedTask {
                        id,
                        // SAFETY: The scope retains its managed owner and attaches a current
                        // live task frame; both non-null addresses are GC payload starts.
                        frame: unsafe {
                            self.roots
                                .insert(self.gc_handle.load(Ordering::Acquire), frame)
                        },
                    });
                }
                false
            }
        };
        if cancel_now {
            crate::scheduler::willow_sched_cancel(id);
        }
    }

    fn child(self: &Arc<Self>) -> Arc<Self> {
        let child = Arc::new(Self::default());
        let cancel_now = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.cancelled.load(Ordering::Acquire) || state.closing || state.finished {
                true
            } else {
                state.children.push(Arc::clone(&child));
                false
            }
        };
        if cancel_now {
            child.cancel();
            child.begin_finish();
        }
        child
    }

    fn cancel(&self) {
        let Some((tasks, children)) = self.take_cancel_work() else {
            return;
        };
        for task_id in tasks {
            crate::scheduler::willow_sched_cancel(task_id);
        }
        let mut pending = children;
        while let Some(core) = pending.pop() {
            let Some((tasks, children)) = core.take_cancel_work() else {
                continue;
            };
            for task_id in tasks {
                crate::scheduler::willow_sched_cancel(task_id);
            }
            pending.extend(children);
        }
    }

    fn take_cancel_work(&self) -> Option<(Vec<u64>, Vec<Arc<ScopeCore>>)> {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return None;
        }
        let (tasks, children) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.saw_cancelled = true;
            (
                state.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
                state.children.clone(),
            )
        };
        Some((tasks, children))
    }

    fn begin_finish(&self) {
        let mut pending = self.close_and_children();
        while let Some(core) = pending.pop() {
            pending.extend(core.close_and_children());
        }
    }

    fn close_and_children(&self) -> Vec<Arc<ScopeCore>> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closing = true;
            state.children.clone()
        }
    }

    #[cfg(test)]
    fn snapshot(&self, tasks: &mut Vec<(u64, *mut u8)>, saw_cancelled: &mut bool) {
        let mut pending = Vec::new();
        self.append_snapshot(tasks, saw_cancelled, &mut pending);
        while let Some(core) = pending.pop() {
            core.append_snapshot(tasks, saw_cancelled, &mut pending);
        }
    }

    #[cfg(test)]
    fn append_snapshot(
        &self,
        tasks: &mut Vec<(u64, *mut u8)>,
        saw_cancelled: &mut bool,
        pending: &mut Vec<Arc<ScopeCore>>,
    ) {
        let (own_tasks, children, cancelled) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                state
                    .tasks
                    .iter()
                    .map(|task| (task.id, task.frame.load()))
                    .collect::<Vec<_>>(),
                state.children.clone(),
                state.saw_cancelled || self.cancelled.load(Ordering::Acquire),
            )
        };
        tasks.extend(own_tasks);
        *saw_cancelled |= cancelled;
        pending.extend(children);
    }

    fn finish_and_release(&self) -> bool {
        // Finish descendants in post-order without recursive Rust calls. Each
        // node is first closed, so the collected child set cannot grow behind
        // the traversal.
        let mut pending = self.close_and_children();
        let mut descendants = Vec::new();
        while let Some(core) = pending.pop() {
            pending.extend(core.close_and_children());
            descendants.push(core);
        }
        for core in descendants.into_iter().rev() {
            core.finish_local();
        }
        self.finish_local()
    }

    fn finish_local(&self) -> bool {
        let (terminal_cancelled, children) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closing = true;
            if state.finished {
                return state.saw_cancelled;
            }
            let terminal_cancelled = state.tasks.iter().any(|task| {
                // SAFETY: The scope retains this frame and the state lock excludes its release.
                (unsafe { crate::async_frame::frame_terminal_status(task.frame.load().cast()) })
                    == crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED
            });
            (terminal_cancelled, state.children.clone())
        };
        let child_cancelled = children.iter().any(|child| {
            child
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .saw_cancelled
        });
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.finished {
            return state.saw_cancelled;
        }
        let saw_cancelled = state.saw_cancelled
            || self.cancelled.load(Ordering::Acquire)
            || terminal_cancelled
            || child_cancelled;
        state.finished = true;
        state.saw_cancelled |= saw_cancelled;
        // Logical release nulls the stable arena cells. Task metadata can now
        // be reclaimed immediately; the arena retains the physical cells until
        // ScopeCore finalization, so collector-held slot addresses stay valid.
        for task in &state.tasks {
            let frame = task.frame.load() as usize;
            task.frame.release();
            crate::frame_lifetime::record(
                crate::frame_lifetime::FrameEventKind::ScopeOwnerReleased,
                frame,
                crate::frame_reclaim::current_epoch(),
                0,
            );
        }
        state.tasks.clear();
        state.task_ids = Default::default();
        state.saw_cancelled
    }

    #[cfg(test)]
    fn trace_frames(&self, slots: &mut Vec<*mut *mut u8>) {
        let mut pending = Vec::new();
        self.append_trace_frames(slots, &mut pending);
        while let Some(core) = pending.pop() {
            core.append_trace_frames(slots, &mut pending);
        }
    }

    #[cfg(test)]
    fn append_trace_frames(
        &self,
        slots: &mut Vec<*mut *mut u8>,
        pending: &mut Vec<Arc<ScopeCore>>,
    ) {
        self.roots.trace_slots(slots);
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Queueing clones avoids parent->child lock nesting while the iterative
        // traversal proceeds. Each child owns its own stable root arena.
        pending.extend(state.children.iter().cloned());
    }
}

unsafe fn trace_task_scope(payload: *mut u8, slots: &mut Vec<*mut *mut u8>) {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    let handle = unsafe { &*payload.cast::<TaskScopeHandle>() };
    handle.core.roots.trace_slots(slots);
    let state = handle
        .core
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    slots.extend(state.children.iter().map(|child| child.gc_handle.as_ptr()));
}

unsafe fn snapshot_task_scope_slice(
    payload: *mut u8,
    cursor: usize,
    limit: usize,
    children: &mut Vec<*mut u8>,
) -> crate::gc::TraceSliceProgress {
    use crate::gc::TraceSliceProgress;
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    let handle = unsafe { &*payload.cast::<TaskScopeHandle>() };
    let mut state = match handle.core.state.try_lock() {
        Ok(state) => state,
        Err(std::sync::TryLockError::WouldBlock) => return TraceSliceProgress::Retry,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
    };
    // Lock order matches add(): state, then arena. Neither lock is retained
    // while the collector publishes children or visits a descendant.
    let mut next = cursor;
    if cursor == 0 || cursor < state.root_scan_limit {
        let bound = if cursor == 0 {
            usize::MAX
        } else {
            state.root_scan_limit
        };
        let Some((end, bound)) = handle
            .core
            .roots
            .snapshot_slice(cursor, limit, bound, children)
        else {
            return TraceSliceProgress::Retry;
        };
        if cursor == 0 {
            state.root_scan_limit = bound;
            state.child_scan_limit = state.children.len();
        }
        next = end;
    }
    if next == state.root_scan_limit || cursor >= state.root_scan_limit {
        let first = next - state.root_scan_limit;
        let end = first
            .saturating_add(limit - (next - cursor))
            .min(state.child_scan_limit);
        children.extend(
            state.children[first..end]
                .iter()
                .map(|child| child.gc_handle.load(Ordering::Acquire)),
        );
        next = state.root_scan_limit + end;
    }
    if next < state.root_scan_limit + state.child_scan_limit {
        TraceSliceProgress::Continue(next)
    } else {
        TraceSliceProgress::Done
    }
}

unsafe fn drop_cancellation_token(payload: *mut u8) {
    // SAFETY: Sweep calls the registered finalizer once on the initialized handle in word-aligned
    // GC storage.
    unsafe { std::ptr::drop_in_place(payload.cast::<CancellationTokenHandle>()) };
}

unsafe fn drop_task_scope(payload: *mut u8) {
    // SAFETY: Sweep calls the registered finalizer once on the initialized handle in word-aligned
    // GC storage.
    unsafe { std::ptr::drop_in_place(payload.cast::<TaskScopeHandle>()) };
}

const CANCELLATION_REGISTRATION: crate::gc::NativeGcRegistration =
    crate::gc::NativeGcRegistration::Cancellation;
const CANCELLATION_GC_TYPES: &[crate::gc::NativeGcType] = &[
    // SAFETY: The token or task scope constructor installs this ID only on its matching
    // initialized representation. The callbacks use that same layout.
    unsafe {
        crate::gc::NativeGcType::new(
            CANCELLATION_TOKEN_TYPE_ID,
            None,
            Some(drop_cancellation_token),
        )
    },
    // SAFETY: The scope constructor initializes its Arc-backed scope handle. Stopped
    // tracing visits its arena cells and the concurrent slice reads a bounded, synchronized
    // range.
    unsafe {
        crate::gc::NativeGcType::new(
            TASK_SCOPE_TYPE_ID,
            Some(trace_task_scope),
            Some(drop_task_scope),
        )
        .with_concurrent_slice(snapshot_task_scope_slice)
    },
];

fn ensure_registered() {
    // SAFETY: This is the complete descriptor set for the token or task scope registration
    // group and its constructors.
    unsafe { CANCELLATION_REGISTRATION.ensure(CANCELLATION_GC_TYPES) };
}

fn alloc_token(core: Arc<CancellationCore>) -> *mut u8 {
    ensure_registered();
    const { assert!(align_of::<CancellationTokenHandle>() <= align_of::<crate::gc::GcHeader>()) };
    // SAFETY: The constructor selects the matching payload layout and initializes its fields
    // before exposing it or reaching a GC point.
    let payload = unsafe {
        crate::gc::willow_alloc_with_layout(
            GcObjectKind::Class,
            CANCELLATION_TOKEN_TYPE_ID,
            std::mem::size_of::<CancellationTokenHandle>() as i64,
            0,
        )
    };
    if !payload.is_null() {
        // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
        unsafe {
            payload
                .cast::<CancellationTokenHandle>()
                .write(CancellationTokenHandle { core })
        };
    }
    payload
}

fn alloc_scope(core: Arc<ScopeCore>) -> *mut u8 {
    ensure_registered();
    const { assert!(align_of::<TaskScopeHandle>() <= align_of::<crate::gc::GcHeader>()) };
    // SAFETY: The constructor selects the matching payload layout and initializes its fields
    // before exposing it or reaching a GC point.
    let payload = unsafe {
        crate::gc::willow_alloc_with_layout(
            GcObjectKind::Class,
            TASK_SCOPE_TYPE_ID,
            std::mem::size_of::<TaskScopeHandle>() as i64,
            0,
        )
    };
    if !payload.is_null() {
        // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
        unsafe {
            payload.cast::<TaskScopeHandle>().write(TaskScopeHandle {
                core: Arc::clone(&core),
            })
        };
        // Native wrappers are allocated old/black during an active epoch and
        // start without frame edges. Publish only after the Arc payload is
        // initialized; subsequent frame insertion publishes each new edge.
        crate::gc::publish_native_reference(payload);
        core.gc_handle.store(payload, Ordering::Release);
    }
    payload
}

unsafe fn token<'a>(payload: *mut u8) -> Option<&'a CancellationTokenHandle> {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    unsafe { payload.cast::<CancellationTokenHandle>().as_ref() }
}

unsafe fn scope<'a>(payload: *mut u8) -> Option<&'a TaskScopeHandle> {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    unsafe { payload.cast::<TaskScopeHandle>().as_ref() }
}

unsafe fn frame_slot<T>(frame: *mut c_void, slot: usize) -> *mut T {
    // SAFETY: The frame allocator provides the word-aligned task header and the ABI slot lies
    // within it.
    unsafe {
        (frame as *mut u8)
            .add(crate::async_frame::async_frame_slot_offset(slot))
            .cast()
    }
}

/// # Safety
/// A non-null frame must remain live with its aligned task-ID slot initialized for this
/// read.
unsafe fn task_id(frame: *mut u8) -> u64 {
    if frame.is_null() {
        return 0;
    }
    // SAFETY: The frame allocator provides the word-aligned task header and the ABI slot lies
    // within it.
    unsafe { *frame_slot::<u64>(frame.cast(), TASK_ID_SLOT) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_cancellation_token_new() -> *mut u8 {
    alloc_token(Arc::new(CancellationCore::default()))
}

/// # Safety
/// Each non-null cancellation token handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_cancellation_token_child(parent: *mut u8) -> *mut u8 {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    let Some(parent) = (unsafe { token(parent) }) else {
        return std::ptr::null_mut();
    };
    alloc_token(parent.core.child())
}

/// # Safety
/// Each non-null cancellation token handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call. A non-null
/// task_frame must be a live scheduled async frame with its aligned task-ID slot
/// initialized; keep it live through the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_cancellation_token_attach(
    token_handle: *mut u8,
    task_frame: *mut u8,
) -> *mut u8 {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    if let Some(token) = unsafe { token(token_handle) } {
        // SAFETY: The caller supplies the matching live task frame with its initialized task-
        // ID slot.
        token.core.attach(unsafe { task_id(task_frame) });
    }
    task_frame
}

/// # Safety
/// Each non-null cancellation token handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_cancellation_token_cancel(token_handle: *mut u8) {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    if let Some(token) = unsafe { token(token_handle) } {
        token.core.cancel();
    }
}

/// # Safety
/// Each non-null cancellation token handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_cancellation_token_is_cancelled(token_handle: *mut u8) -> i64 {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    unsafe { token(token_handle) }
        .is_some_and(|token| token.core.cancelled.load(Ordering::Acquire))
        .into()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_task_scope_new() -> *mut u8 {
    alloc_scope(Arc::new(ScopeCore::default()))
}

/// # Safety
/// Each non-null task scope handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_child(parent: *mut u8) -> *mut u8 {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    let Some(parent) = (unsafe { scope(parent) }) else {
        return std::ptr::null_mut();
    };
    alloc_scope(parent.core.child())
}

/// # Safety
/// Each non-null task scope handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call. A non-null
/// task_frame must be a live scheduled async frame with its aligned task-ID slot
/// initialized; keep it live through the call.
///
/// ```compile_fail,E0133
/// willow_runtime::cancellation::willow_task_scope_add(std::ptr::null_mut(), std::ptr::null_mut());
/// ```
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_add(
    scope_handle: *mut u8,
    task_frame: *mut u8,
) -> *mut u8 {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    if let Some(scope) = unsafe { scope(scope_handle) } {
        // SAFETY: The caller supplies the matching live task frame with its initialized task-
        // ID slot.
        // SAFETY: The caller attaches this current frame to its matching task ID.
        unsafe { scope.core.add(task_id(task_frame), task_frame) };
    }
    task_frame
}

/// Register one task for completion-order observation. Returns its stable slot,
/// or -1 for duplicate/closed membership. Does not transfer the Task handle:
/// individual joins retain their existing repeatable-read semantics.
/// # Safety
/// Both handles must be live managed payloads of the matching types.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_track(handle: *mut u8, frame: *mut u8) -> i64 {
    // SAFETY: caller supplies a live scope and task frame.
    let scope = unsafe { scope(handle) }.expect("live task scope");
    // SAFETY: the caller retains the initialized Task frame through registration.
    let id = unsafe { task_id(frame) };
    let (index, queue) = {
        let mut state = scope.core.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closing || state.finished || scope.core.cancelled.load(Ordering::Acquire) {
            return -1;
        }
        if !state.task_ids.insert(id) {
            return -1;
        }
        let index = state.tasks.len() as i64;
        state.tasks.push(ScopedTask {
            id,
            // SAFETY: both addresses are live payload starts, retained across registration.
            frame: unsafe { scope.core.roots.insert(handle, frame) },
        });
        let queue = state
            .completions
            .get_or_insert_with(Default::default)
            .clone();
        queue.register();
        (index, queue)
    };
    crate::scheduler::register_completion(
        id,
        CompletionRegistration {
            queue: Arc::downgrade(&queue),
            index,
        },
    );
    index
}

struct ScopeNextFrame;
impl NativeFrameSpec for ScopeNextFrame {
    const LAYOUT: willow_abi::NativeFrameLayout<'static> = willow_abi::NativeFrameLayout::new(&[
        willow_abi::SlotKind::Word,
        willow_abi::SlotKind::Word,
        willow_abi::SlotKind::GcRef,
        willow_abi::SlotKind::NativePtr,
    ]);
    const NAME: &'static str = "TaskScope::next_index";
}

#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn poll_scope_next(raw: *mut c_void) -> i32 {
    // SAFETY: scheduler holds the exclusive poll claim for this frame layout.
    let frame = unsafe { NativeTaskFrame::<ScopeNextFrame>::from_raw(raw) };
    let queue = frame.load_native::<Arc<CompletionQueue>>(3);
    // SAFETY: the constructor installs this box before scheduling; only the
    // exclusive poll/cancel callbacks remove it.
    let Some(queue) = (unsafe { queue.as_ref() }) else {
        return crate::task::RUNTIME_POLL_READY;
    };
    if let Some(index) = queue.poll(frame.load_word(1) as u64) {
        frame.store_word(0, index);
        // SAFETY: take clears the slot and gives this callback sole ownership.
        unsafe {
            drop(Box::from_raw(frame.take_native::<Arc<CompletionQueue>>(3)));
        }
        crate::task::RUNTIME_POLL_READY
    } else {
        crate::task::RUNTIME_POLL_PENDING
    }
}

#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn cancel_scope_next(raw: *mut c_void) {
    // SAFETY: scheduler serializes this callback with polling.
    let frame = unsafe { NativeTaskFrame::<ScopeNextFrame>::from_raw(raw) };
    let queue = frame.take_native::<Arc<CompletionQueue>>(3);
    if !queue.is_null() {
        // SAFETY: take transfers the constructor's box exactly once.
        let queue = unsafe { Box::from_raw(queue) };
        queue.unregister(frame.load_word(1) as u64);
    }
}

/// An eager Task yielding the next completed slot, -1 when drained, or -2
/// when a different next_index task already owns the wait registration.
/// # Safety
/// handle must remain a live TaskScope payload throughout this call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_next_index(handle: *mut u8) -> *mut c_void {
    // SAFETY: caller retains the matching managed payload.
    let scope = unsafe { scope(handle) }.expect("live task scope");
    let queue = scope
        .core
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .completions
        .get_or_insert_with(Default::default)
        .clone();
    let Some(frame) = NativeTaskFrame::<ScopeNextFrame>::allocate() else {
        return std::ptr::null_mut();
    };
    frame.store_gc(2, handle);
    frame.store_native(3, Box::into_raw(Box::new(queue)));
    let raw = frame.as_raw();
    // SAFETY: callbacks match the fully initialized, rooted native frame.
    unsafe {
        crate::scheduler::spawn_global_task_initialized(
            poll_scope_next,
            raw,
            Some(cancel_scope_next),
            |id| frame.store_word(1, id as i64),
        );
    }
    raw
}

/// # Safety
/// Each non-null task scope handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_cancel(scope_handle: *mut u8) {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    if let Some(scope) = unsafe { scope(scope_handle) } {
        scope.core.cancel();
    }
}

/// # Safety
/// Each non-null task scope handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_is_cancelled(scope_handle: *mut u8) -> i64 {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    unsafe { scope(scope_handle) }
        .is_some_and(|scope| scope.core.cancelled.load(Ordering::Acquire))
        .into()
}

fn alloc_cancelled_result() -> *mut u8 {
    // SAFETY: The variant layout selects its initialized word or reference payload, including
    // the traced low word for a pair.
    unsafe {
        crate::gc::willow_alloc_enum_variant(
            0,
            willow_abi::EnumVariantLayout::new(1, &[willow_abi::SlotKind::Word]),
            &[0], // fieldless Cancelled is the immediate tag 0
        )
    }
}

// Retain traversal positions, never loaded managed pointers, across polls.
// Scope membership is frozen by begin_finish before this state is published.
struct ScopeFinishCursor {
    core: Arc<ScopeCore>,
    next_task: usize,
    visited_children: usize,
}

impl ScopeFinishCursor {
    fn new(core: Arc<ScopeCore>) -> Self {
        Self {
            core,
            next_task: 0,
            visited_children: 0,
        }
    }
}

struct ScopeFinishState {
    core: Arc<ScopeCore>,
    traversal: Mutex<ScopeFinishTraversal>,
}

impl ScopeFinishState {
    fn new(core: Arc<ScopeCore>) -> Self {
        Self {
            traversal: Mutex::new(ScopeFinishTraversal {
                stack: vec![ScopeFinishCursor::new(Arc::clone(&core))],
                counts: crate::observation::Value::new(|| [1, 0, 0]),
            }),
            core,
        }
    }
}

struct ScopeFinishTraversal {
    stack: Vec<ScopeFinishCursor>,
    // Scope visits, frame status checks, await attempts. No production overhead.
    counts: crate::observation::Value<[usize; 3]>,
}

impl ScopeFinishTraversal {
    fn poll(&mut self, mut await_task: impl FnMut(u64) -> i32) -> bool {
        while let Some(cursor) = self.stack.last_mut() {
            let state = cursor
                .core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Another finish handle may already have released these roots.
            if !state.finished {
                if let Some(task) = state.tasks.get(cursor.next_task) {
                    self.counts.observe_mut(|counts| counts[1] += 1);
                    let status =
                        // SAFETY: The frame owner retains the initialized ABI status word
                        // through this atomic access.
                        unsafe { crate::async_frame::frame_terminal_status(task.frame.load().cast()) };
                    if status == crate::async_frame::WILLOW_FRAME_STATUS_PENDING {
                        let id = task.id;
                        drop(state);
                        // Await can collect; do not hold a scope mutex or carry a
                        // loaded frame pointer through this boundary. The ID-only
                        // await uses the same race-safe waiter registration path.
                        self.counts.observe_mut(|counts| counts[2] += 1);
                        if await_task(id) == 0 {
                            return false;
                        }
                    } else {
                        drop(state);
                    }
                    cursor.next_task += 1;
                    continue;
                }
                // Match snapshot's order: local insertion order, then children
                // in reverse insertion order, depth first. Push only one child
                // at a time so the cursor stack uses O(depth), even for fan-out.
                if cursor.visited_children < state.children.len() {
                    let child = Arc::clone(
                        &state.children[state.children.len() - 1 - cursor.visited_children],
                    );
                    cursor.visited_children += 1;
                    drop(state);
                    self.stack.push(ScopeFinishCursor::new(child));
                    self.counts.observe_mut(|counts| counts[0] += 1);
                    continue;
                }
            }
            drop(state);
            self.stack.pop();
        }
        true
    }
}

unsafe fn finish_state(frame: *mut c_void) -> Option<Arc<ScopeFinishState>> {
    // SAFETY: The caller retains the scope-finish frame while loading its native state slot.
    let raw = unsafe { scope_finish_frame(frame) }
        .load_native::<Arc<ScopeFinishState>>(SCOPE_FINISH_STATE_SLOT);
    // Own a strong reference across polling and frame-slot cleanup.
    // SAFETY: A non-null slot points into the frame's Box<Arc<ScopeFinishState>>.
    // The exclusive callback clones the Arc before cleanup can free the box.
    unsafe { raw.as_ref() }.cloned()
}

unsafe fn finish_scope_task(frame: *mut c_void, result: *mut u8) -> i32 {
    // SAFETY: The scheduler retains this scope-finish frame and serializes completion
    // with cancellation. willow_task_scope_finish stored a Box::into_raw pointer in the
    // state slot. take_native clears the slot, giving this poll the non-null box exactly once.
    unsafe {
        let frame = scope_finish_frame(frame);
        frame.store_gc(SCOPE_FINISH_RESULT_SLOT, result);
        let raw = frame.take_native::<Arc<ScopeFinishState>>(SCOPE_FINISH_STATE_SLOT);
        if !raw.is_null() {
            drop(Box::from_raw(raw));
        }
    }
    crate::task::RUNTIME_POLL_READY
}

#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn poll_scope_finish(frame: *mut c_void) -> i32 {
    // SAFETY: The scheduler supplies the live scope-finish frame and holds the poll
    // claim while finish_state clones the Arc.
    let Some(state) = (unsafe { finish_state(frame) }) else {
        return crate::task::RUNTIME_POLL_READY;
    };
    let ready = state
        .traversal
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .poll(|id| crate::scheduler::willow_sched_await(id));
    if !ready {
        return crate::task::RUNTIME_POLL_PENDING;
    }

    let saw_cancelled = state.core.finish_and_release();
    let result = if saw_cancelled {
        alloc_cancelled_result()
    } else {
        crate::fs::alloc_ok(0, false)
    };
    // SAFETY: This poll still has exclusive callback access to the frame, and the
    // result is ready for its GC-reference slot.
    unsafe { finish_scope_task(frame, result) }
}

#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn cancel_scope_finish(frame: *mut c_void) {
    // SAFETY: The scheduler retains the scope-finish frame and excludes a concurrent
    // completion poll. take_native clears the slot initialized by willow_task_scope_finish
    // with Box::into_raw. Only the callback that takes a non-null pointer can drop the box.
    unsafe {
        let raw =
            scope_finish_frame(frame).take_native::<Arc<ScopeFinishState>>(SCOPE_FINISH_STATE_SLOT);
        if !raw.is_null() {
            drop(Box::from_raw(raw));
        }
    }
}

/// # Safety
/// Each non-null task scope handle must be a live, aligned payload from the matching
/// constructor in this runtime and remain reachable throughout the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_task_scope_finish(scope_handle: *mut u8) -> *mut c_void {
    // SAFETY: The handle constructor reserves word-aligned GC storage for this payload type.
    let Some(scope) = (unsafe { scope(scope_handle) }) else {
        return std::ptr::null_mut();
    };
    scope.core.begin_finish();
    let Some(frame) = NativeTaskFrame::<ScopeFinishFrame>::allocate() else {
        return std::ptr::null_mut();
    };
    frame.store_gc(SCOPE_FINISH_HANDLE_SLOT, scope_handle);
    frame.store_native(
        SCOPE_FINISH_STATE_SLOT,
        Box::into_raw(Box::new(Arc::new(ScopeFinishState::new(Arc::clone(
            &scope.core,
        ))))),
    );
    let raw = frame.as_raw();
    // SAFETY: The supplied callback matches this frame layout; the frame storage remains live
    // across scheduling and callback execution.
    unsafe {
        crate::scheduler::spawn_global_task_initialized(
            poll_scope_finish,
            raw,
            Some(cancel_scope_finish),
            |task_id| frame.store_word(SCOPE_FINISH_TASK_ID_SLOT, task_id as i64),
        )
    };
    raw
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{isolated_runtime, reset_internal_for_test};
    use crate::scheduler::{
        reset_global_scheduler_for_test, willow_sched_run, willow_sched_run_until,
    };

    #[test]
    fn completion_queue_scaling_reverse_batch_and_rewait() {
        let _runtime = isolated_runtime();
        for n in [1, 64, 256, 1024, 4096] {
            for reverse in [false, true] {
                for batch in [false, true] {
                    let queue = Arc::new(CompletionQueue::default());
                    for _ in 0..n {
                        queue.register();
                    }
                    for offset in 0..n {
                        let index = if reverse { n - offset - 1 } else { offset };
                        if !batch {
                            assert_eq!(queue.poll(0), None);
                        }
                        CompletionRegistration {
                            queue: Arc::downgrade(&queue),
                            index: index as i64,
                        }
                        .publish();
                        if !batch {
                            assert_eq!(queue.poll(0), Some(index as i64));
                        }
                    }
                    if batch {
                        for offset in 0..n {
                            let index = if reverse { n - offset - 1 } else { offset };
                            assert_eq!(queue.poll(0), Some(index as i64));
                        }
                    }
                    // Independent W dimension: repeated exhausted waits never visit tasks.
                    for _ in 0..257 {
                        assert_eq!(queue.poll(0), Some(-1));
                    }
                    let state = queue.state.lock().unwrap();
                    let counts = *state.counts;
                    assert_eq!(counts, [n, n, n * if batch { 1 } else { 2 } + 257, n]);
                    assert_eq!(state.remaining, 0);
                    assert!(state.ready.is_empty());
                    eprintln!(
                        "completion_queue n={n} reverse={reverse} batch={batch} counts={counts:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn completion_queue_publish_during_wait_registration_is_not_lost() {
        let _runtime = isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("completion wait registration");
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let queue = Arc::new(CompletionQueue {
            wait_gate: Some((entered.clone(), release.clone())),
            ..CompletionQueue::default()
        });
        queue.register();
        std::thread::scope(|threads| {
            threads.spawn(crate::runtime::serving(|| {
                entered.wait();
                // Publish arrived after the empty probe, while the same mutex
                // still protects waiter installation. It cannot slip between.
                assert!(queue.state.try_lock().is_err());
                release.wait();
                CompletionRegistration {
                    queue: Arc::downgrade(&queue),
                    index: 0,
                }
                .publish();
            }));
            assert_eq!(queue.poll(0), None);
        });
        assert_eq!(queue.poll(0), Some(0));
        assert_eq!(queue.poll(0), Some(-1));
    }

    #[test]
    fn completion_queue_independent_registered_completed_and_wait_dimensions() {
        let _runtime = isolated_runtime();
        for n in [64, 256, 1024] {
            for k in [0, n / 2, n] {
                for w in [1, 32, 128] {
                    let queue = Arc::new(CompletionQueue::default());
                    for _ in 0..n {
                        queue.register();
                    }
                    for index in (0..k).rev() {
                        CompletionRegistration {
                            queue: Arc::downgrade(&queue),
                            index: index as i64,
                        }
                        .publish();
                    }
                    for index in (0..k).rev() {
                        assert_eq!(queue.poll(0), Some(index as i64));
                    }
                    for _ in 0..w {
                        assert_eq!(queue.poll(0), if k == n { Some(-1) } else { None });
                    }
                    let state = queue.state.lock().unwrap();
                    assert_eq!(*state.counts, [n, k, k + w, k]);
                    assert_eq!(state.remaining, n - k);
                    eprintln!(
                        "completion_dimensions N={n} K={k} W={w} counts={:?}",
                        *state.counts
                    );
                }
            }
        }
    }

    #[test]
    fn completion_queue_cancel_registration_reject_second_waiter_and_add_after_empty() {
        let _runtime = isolated_runtime();
        let queue = Arc::new(CompletionQueue::default());
        assert_eq!(queue.poll(1), Some(-1));
        queue.register();
        assert_eq!(queue.poll(1), None);
        assert_eq!(queue.poll(2), Some(-2));
        queue.unregister(2);
        assert_eq!(queue.state.lock().unwrap().waiter, Some(1));
        queue.unregister(1);
        assert_eq!(queue.poll(2), None);
        // Withdraw the synthetic waiter before publishing into the real scheduler.
        queue.unregister(2);
        CompletionRegistration {
            queue: Arc::downgrade(&queue),
            index: 7,
        }
        .publish();
        assert_eq!(queue.poll(2), Some(7));
        assert_eq!(queue.poll(1), Some(-1));
        queue.register();
        CompletionRegistration {
            queue: Arc::downgrade(&queue),
            index: 8,
        }
        .publish();
        assert_eq!(queue.poll(1), Some(8));
    }

    #[test]
    fn completion_queue_concurrent_publish_and_poll_no_loss_or_duplicates() {
        let _runtime = isolated_runtime();
        for count in [1, 64, 1024] {
            let queue = Arc::new(CompletionQueue::default());
            for _ in 0..count {
                queue.register();
            }
            let barrier = Arc::new(std::sync::Barrier::new(5));
            std::thread::scope(|threads| {
                for worker in 0..4 {
                    let queue = queue.clone();
                    let barrier = barrier.clone();
                    threads.spawn(move || {
                        barrier.wait();
                        for index in (worker..count).step_by(4) {
                            CompletionRegistration {
                                queue: Arc::downgrade(&queue),
                                index: index as i64,
                            }
                            .publish();
                        }
                    });
                }
                barrier.wait();
            });
            let mut observed = HashSet::new();
            while let Some(index) = queue.poll(0) {
                if index == -1 {
                    break;
                }
                assert!(observed.insert(index));
            }
            assert_eq!(observed.len(), count);
            assert_eq!(queue.poll(0), Some(-1));
        }
    }

    #[test]
    fn completion_queue_weak_registration_does_not_retain_abandoned_owner() {
        let queue = Arc::new(CompletionQueue::default());
        queue.register();
        let registration = CompletionRegistration {
            queue: Arc::downgrade(&queue),
            index: 0,
        };
        let weak = Arc::downgrade(&queue);
        drop(queue);
        assert!(weak.upgrade().is_none());
        registration.publish();
    }

    // Count real hash operations, including table growth, using the production
    // RandomState hasher. No instrumentation is compiled into release builds.
    #[derive(Default)]
    pub(super) struct CountingBuildHasher {
        inner: std::collections::hash_map::RandomState,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl std::hash::BuildHasher for CountingBuildHasher {
        type Hasher = std::collections::hash_map::DefaultHasher;

        fn build_hasher(&self) -> Self::Hasher {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.inner.build_hasher()
        }
    }

    #[test]
    fn scope_membership_scales_and_duplicates_preserve_first_frame_and_order() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        for n in [64u64, 256, 1024, 4096] {
            let core = ScopeCore::default();
            let frames: Vec<_> = (0..n)
                .map(|_| {
                    crate::gc::GcRootHandle::new(
                        crate::async_frame::willow_async_frame_alloc(2, 0).cast(),
                    )
                })
                .collect();
            for (index, frame) in frames.iter().enumerate() {
                // SAFETY: The fixture retains its task frame through attachment or supplies
                // the supported null placeholder.
                unsafe { core.add(index as u64 + 1, frame.load()) };
            }
            let distinct_hashes = core
                .state
                .lock()
                .unwrap()
                .task_ids
                .hasher()
                .calls
                .load(Ordering::Relaxed);
            assert!((n as usize..=4 * n as usize).contains(&distinct_hashes));
            // Reverse order defeats a first-element-only duplicate shortcut.
            for _ in 0..4 {
                for id in (1..=n).rev() {
                    // SAFETY: The fixture retains its task frame through attachment or
                    // supplies the supported null placeholder.
                    unsafe { core.add(id, std::ptr::null_mut()) };
                }
            }
            let state = core.state.lock().unwrap();
            let total_hashes = state.task_ids.hasher().calls.load(Ordering::Relaxed);
            assert_eq!(total_hashes - distinct_hashes, 4 * n as usize);
            assert_eq!(state.tasks.len(), n as usize);
            assert_eq!(state.task_ids.len(), n as usize);
            for (i, task) in state.tasks.iter().enumerate() {
                assert_eq!(task.id, i as u64 + 1);
                assert_eq!(task.frame.load(), frames[i].load());
            }
            drop(state);
            assert_eq!(core.roots.slot_count(), n as usize);
            let mut snapshot = Vec::new();
            let mut cancelled = false;
            core.snapshot(&mut snapshot, &mut cancelled);
            assert!(!cancelled);
            assert_eq!(snapshot.len(), n as usize);
            assert!(
                snapshot
                    .iter()
                    .enumerate()
                    .all(|(i, (id, _))| *id == i as u64 + 1)
            );
            core.begin_finish();
            // SAFETY: The fixture retains its task frame through attachment or supplies the
            // supported null placeholder.
            unsafe { core.add(n + 1, std::ptr::null_mut()) };
            let state = core.state.lock().unwrap();
            assert_eq!(state.task_ids.len(), n as usize);
            assert_eq!(
                state.task_ids.hasher().calls.load(Ordering::Relaxed),
                total_hashes
            );
            eprintln!(
                "scope_membership n={n} distinct_hashes={distinct_hashes} duplicate_hashes={}",
                total_hashes - distinct_hashes
            );
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn scope_finish_staggered_completion_scales_with_multiple_handles() {
        use crate::scheduler::{with_current_task_for_test, with_global_for_test};
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        for shape in ["flat", "deep", "fanout"] {
            for n in [64, 256, 1024] {
                reset_global_scheduler_for_test();
                let root = Arc::new(ScopeCore::default());
                let mut leaf = Arc::clone(&root);
                for _ in 0..n {
                    let owner = match shape {
                        "deep" => {
                            leaf = leaf.child();
                            Arc::clone(&leaf)
                        }
                        "fanout" => root.child(),
                        _ => Arc::clone(&root),
                    };
                    let frame = crate::async_frame::willow_async_frame_alloc(1, 0);
                    let id = with_global_for_test(|scheduler| {
                        let id = scheduler.spawn_placeholder();
                        // SAFETY: This placeholder has no callbacks or owned GC root. The
                        // fixture retains the initialized frame through its last scheduler
                        // access.
                        unsafe { scheduler.with_task_mut(id, |task| task.frame = frame) };
                        id
                    });
                    // SAFETY: The fixture retains its task frame through attachment or
                    // supplies the supported null placeholder.
                    unsafe { owner.add(id, frame.cast()) };
                }
                root.begin_finish();
                let mut ordered = Vec::new();
                let mut cancelled = false;
                root.snapshot(&mut ordered, &mut cancelled);
                let first = ScopeFinishState::new(Arc::clone(&root));
                let second = ScopeFinishState::new(Arc::clone(&root));
                let waiters = with_global_for_test(|scheduler| {
                    [
                        scheduler.spawn_parked_placeholder(),
                        scheduler.spawn_parked_placeholder(),
                    ]
                });
                for &(expected_id, _) in &ordered {
                    for (finish, waiter) in [&first, &second].into_iter().zip(waiters) {
                        let mut traversal = finish.traversal.lock().unwrap();
                        assert!(!traversal.poll(|id| {
                            assert_eq!(id, expected_id, "preserve snapshot task order");
                            with_current_task_for_test(waiter, || {
                                crate::scheduler::willow_sched_await(id)
                            })
                        }));
                        assert!(traversal.stack.len() <= if shape == "deep" { n + 1 } else { 2 });
                    }
                    with_global_for_test(|scheduler| {
                        assert_eq!(
                            scheduler
                                .with_task(expected_id, |task| task.live_waiters())
                                .unwrap(),
                            waiters,
                            "exactly one real registration per handle on the current child",
                        );
                        scheduler.complete(expected_id);
                    });
                }
                for finish in [&first, &second] {
                    let mut traversal = finish.traversal.lock().unwrap();
                    assert!(traversal.poll(|_| panic!("all tasks are terminal")));
                    let scopes = if shape == "flat" { 1 } else { n + 1 };
                    assert_eq!(traversal.counts, [scopes, 2 * n, n]);
                    eprintln!(
                        "scope_finish shape={shape} n={n} scopes={} status_checks={} await_attempts={}",
                        traversal.counts[0], traversal.counts[1], traversal.counts[2]
                    );
                }
                assert!(!root.finish_and_release());
                assert!(
                    !root.finish_and_release(),
                    "handles retain completion outcome"
                );
                reset_global_scheduler_for_test();
            }
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn scope_finish_reloads_roots_and_tolerates_another_handle_releasing_them() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let root = Arc::new(ScopeCore::default());
        let pending = crate::async_frame::willow_async_frame_alloc(1, 0);
        let moved = crate::async_frame::willow_async_frame_alloc(1, 0);
        // SAFETY: The fixture retains its task frame through attachment or supplies the
        // supported null placeholder.
        unsafe { root.add(1, pending.cast()) };
        root.begin_finish();
        let first = ScopeFinishState::new(Arc::clone(&root));
        let second = ScopeFinishState::new(Arc::clone(&root));
        for finish in [&first, &second] {
            assert!(!finish.traversal.lock().unwrap().poll(|_| 0));
        }
        // Model collector relocation through the actual stable root slot.
        let mut slots = Vec::new();
        root.trace_frames(&mut slots);
        // SAFETY: The trace callback returned a slot in the live scope's frame storage. The test
        // controls mutation during this access.
        unsafe {
            *slots[0] = moved.cast();
        }
        // SAFETY: The frame owner retains the initialized ABI status word through this atomic
        // access.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                moved,
                crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED,
            )
        };
        assert!(
            first
                .traversal
                .lock()
                .unwrap()
                .poll(|_| panic!("must reload moved root"))
        );
        assert!(root.finish_and_release());
        // SAFETY: The trace callback returned a slot in the live scope's frame storage. The test
        // controls mutation during this access.
        assert!(unsafe { *slots[0] }.is_null());
        assert!(
            second
                .traversal
                .lock()
                .unwrap()
                .poll(|_| panic!("roots already released"))
        );
        assert!(root.finish_and_release());
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn scope_finish_out_of_order_completion_and_spurious_polls_only_revisit_frontier() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let root = Arc::new(ScopeCore::default());
        let mut frames = Vec::new();
        for id in 1..=64 {
            let frame = crate::async_frame::willow_async_frame_alloc(1, 0);
            // SAFETY: The fixture retains its task frame through attachment or supplies the
            // supported null placeholder.
            unsafe { root.add(id, frame.cast()) };
            frames.push(frame);
        }
        root.begin_finish();
        let finish = ScopeFinishState::new(Arc::clone(&root));
        let mut traversal = finish.traversal.lock().unwrap();
        for &frame in frames[1..].iter().rev() {
            // SAFETY: The frame owner retains the initialized ABI status word through this
            // atomic access.
            unsafe {
                crate::async_frame::frame_publish_terminal(
                    frame,
                    crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
                )
            };
            assert!(!traversal.poll(|id| {
                assert_eq!(id, 1);
                0
            }));
        }
        assert_eq!(traversal.counts, [1, 63, 63]);
        // SAFETY: The frame owner retains the initialized ABI status word through this atomic
        // access.
        unsafe {
            crate::async_frame::frame_publish_terminal(
                frames[0],
                crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
            )
        };
        assert!(traversal.poll(|_| panic!("all tasks completed")));
        assert_eq!(traversal.counts, [1, 63 + 64, 63]);
        assert!(!root.finish_and_release());
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn scope_finish_handles_completion_during_waiter_registration() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let root = Arc::new(ScopeCore::default());
        let frame = crate::async_frame::willow_async_frame_alloc(1, 0);
        // SAFETY: The fixture retains its task frame through attachment or supplies the
        // supported null placeholder.
        unsafe { root.add(1, frame.cast()) };
        root.begin_finish();
        let finish = ScopeFinishState::new(Arc::clone(&root));
        assert!(finish.traversal.lock().unwrap().poll(|id| {
            assert_eq!(id, 1);
            // SAFETY: The frame owner retains the initialized ABI status word through this
            // atomic access.
            unsafe {
                crate::async_frame::frame_publish_terminal(
                    frame,
                    crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED,
                )
            };
            1
        }));
        assert!(root.finish_and_release());
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    unsafe extern "C" fn pending_forever(_frame: *mut c_void) -> i32 {
        crate::task::RUNTIME_POLL_PENDING
    }

    #[test]
    fn poll_state_remains_owned_after_frame_cleanup() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let frame = NativeTaskFrame::<ScopeFinishFrame>::allocate().unwrap();
        let core = Arc::new(ScopeCore::default());
        let weak = Arc::downgrade(&core);
        frame.store_native(
            SCOPE_FINISH_STATE_SLOT,
            Box::into_raw(Box::new(Arc::new(ScopeFinishState::new(core)))),
        );
        // SAFETY: The test just installed a boxed Arc in the live scope-finish frame
        // and is its sole accessor while cloning the state.
        let state = unsafe { finish_state(frame.as_raw()) }.unwrap();
        // SAFETY: The test invokes cancellation synchronously with exclusive access to
        // the same frame. The cloned Arc stays live across cleanup.
        unsafe { cancel_scope_finish(frame.as_raw()) };
        assert!(
            frame
                .load_native::<Arc<ScopeFinishState>>(SCOPE_FINISH_STATE_SLOT)
                .is_null()
        );
        assert!(weak.upgrade().is_some());
        drop(state);
        assert!(weak.upgrade().is_none());
        // Repeated cleanup must leave the cleared slot alone.
        // SAFETY: The test still has exclusive access to the live frame, now with a null state slot.
        unsafe { cancel_scope_finish(frame.as_raw()) };
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn cancelled_token_immediately_cancels_late_attachment() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        reset_global_scheduler_for_test();
        let token = willow_cancellation_token_new();
        // SAFETY: The handles come from their matching constructors; attached frames carry
        // the initialized task ID.
        unsafe { willow_cancellation_token_cancel(token) };
        // SAFETY: The handles come from their matching constructors; attached frames carry
        // the initialized task ID.
        assert_eq!(unsafe { willow_cancellation_token_is_cancelled(token) }, 1);
        let frame = crate::async_frame::willow_async_frame_alloc(2, 0);
        // SAFETY: The supplied callback matches this frame layout; the frame storage remains
        // live across scheduling and callback execution.
        let id = unsafe { crate::scheduler::willow_sched_spawn(pending_forever, frame) };
        // SAFETY: The frame allocator provides the word-aligned task header and the ABI slot lies
        // within it.
        unsafe { *frame_slot::<u64>(frame, TASK_ID_SLOT) = id };
        // SAFETY: The handles come from their matching constructors; attached frames carry
        // the initialized task ID.
        unsafe { willow_cancellation_token_attach(token, frame.cast()) };
        willow_sched_run_until(id);
        assert_eq!(
            // SAFETY: The frame owner retains the initialized ABI status word through this
            // atomic access.
            unsafe { crate::async_frame::frame_terminal_status(frame) },
            crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED
        );
        reset_global_scheduler_for_test();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn attach_cancel_race_cannot_miss_a_participant() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        reset_global_scheduler_for_test();
        let core = Arc::new(CancellationCore::default());
        let mut frames = Vec::new();
        let mut ids = Vec::new();
        for _ in 0..64 {
            let frame = crate::async_frame::willow_async_frame_alloc(2, 0);
            // SAFETY: The supplied callback matches this frame layout; the frame storage
            // remains live across scheduling and callback execution.
            let id = unsafe { crate::scheduler::willow_sched_spawn(pending_forever, frame) };
            // SAFETY: The frame allocator provides the word-aligned task header and the ABI slot
            // lies within it.
            unsafe { *frame_slot::<u64>(frame, TASK_ID_SLOT) = id };
            frames.push(frame);
            ids.push(id);
        }

        let barrier = Arc::new(std::sync::Barrier::new(ids.len() + 1));
        let mut workers = Vec::new();
        for id in ids {
            let core = Arc::clone(&core);
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(crate::runtime::serving(move || {
                barrier.wait();
                core.attach(id);
            })));
        }
        barrier.wait();
        core.cancel();
        for worker in workers {
            worker.join().unwrap();
        }
        willow_sched_run();
        for frame in frames {
            assert_eq!(
                // SAFETY: The frame owner retains the initialized ABI status word through
                // this atomic access.
                unsafe { crate::async_frame::frame_terminal_status(frame) },
                crate::async_frame::WILLOW_FRAME_STATUS_CANCELLED
            );
        }
        reset_global_scheduler_for_test();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn scope_slices_are_bounded_finite_and_do_not_wait_on_busy_state() {
        use crate::gc::TraceSliceProgress;
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        for roots in [0usize, 513, 4097, 65_537] {
            let core = Arc::new(ScopeCore::default());
            let frame = crate::gc::GcRootHandle::new(
                crate::async_frame::willow_async_frame_alloc(2, 0).cast(),
            );
            let value = frame.load();
            // Dropping a root handle clears its slot; keep the test roots
            // alive for the complete multi-slice scan and its appended edge.
            let mut handles = Vec::with_capacity(roots + 1);
            for _ in 0..roots {
                // SAFETY: The scope retains its managed owner and attaches a current live
                // task frame; both non-null addresses are GC payload starts.
                handles.push(unsafe { core.roots.insert(std::ptr::null_mut(), value) });
            }
            for _ in 0..65 {
                core.child().gc_handle.store(value, Ordering::Release);
            }
            let mut handle = TaskScopeHandle {
                core: Arc::clone(&core),
            };
            let payload = std::ptr::from_mut(&mut handle).cast::<u8>();
            let mut children = Vec::with_capacity(512);
            let guard = core.state.lock().unwrap();
            assert!(matches!(
                // SAFETY: The handle constructor reserves word-aligned GC storage for this payload
                // type.
                unsafe { snapshot_task_scope_slice(payload, 0, 512, &mut children) },
                TraceSliceProgress::Retry
            ));
            assert!(children.is_empty());
            drop(guard);
            let mut cursor = 0;
            let mut total = 0;
            loop {
                children.clear();
                let allocations = counter::thread_allocations();
                let progress =
                    // SAFETY: The handle constructor reserves word-aligned GC storage for this
                    // payload type.
                    unsafe { snapshot_task_scope_slice(payload, cursor, 512, &mut children) };
                assert_eq!(counter::thread_allocations() - allocations, 0);
                assert!(children.len() <= 512);
                assert!(children.iter().all(|child| *child == value));
                total += children.len();
                if cursor == 0 {
                    // Neither appended arena cells nor new child scopes extend
                    // the extent captured by the first successful slice.
                    // SAFETY: The scope retains its managed owner and attaches a current live
                    // task frame; both non-null addresses are GC payload starts.
                    handles.push(unsafe { core.roots.insert(std::ptr::null_mut(), value) });
                    core.child().gc_handle.store(value, Ordering::Release);
                }
                match progress {
                    TraceSliceProgress::Done => break,
                    TraceSliceProgress::Continue(next) => {
                        assert!(next > cursor);
                        cursor = next;
                    }
                    TraceSliceProgress::Retry => panic!("uncontended snapshot must progress"),
                }
            }
            assert_eq!(total, roots + 65);
            println!(
                "scope root_cells={roots} child_edges=65 scanned_slots={total} callback_allocations=0"
            );
        }
    }

    #[test]
    fn scope_trace_slots_survive_task_vector_growth() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let core = ScopeCore::default();
        let frame =
            crate::gc::GcRootHandle::new(crate::async_frame::willow_async_frame_alloc(2, 0).cast());
        let first_frame = frame.load();
        // SAFETY: The fixture retains its task frame through attachment or supplies the
        // supported null placeholder.
        unsafe { core.add(1, first_frame) };

        let mut slots = Vec::new();
        core.trace_frames(&mut slots);
        assert_eq!(slots.len(), 1);
        let first_slot = slots[0];

        // Force several arena-vector reallocations after the collector has
        // received the first slot address. Arc-owned cells stay at the same
        // address independently of the arena's storage growth.
        for id in 2..=4096 {
            // SAFETY: The fixture retains its task frame through attachment or supplies the
            // supported null placeholder.
            unsafe { core.add(id, first_frame) };
        }
        assert_eq!(slots[0], first_slot);
        // SAFETY: The trace callback returned a slot in the live scope's frame storage. The test
        // controls mutation during this access.
        assert_eq!(unsafe { *first_slot }, first_frame);
    }

    #[test]
    fn scope_finish_releases_task_metadata_without_invalidating_trace_slots() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };

        let core = ScopeCore::default();
        let frame = crate::async_frame::willow_async_frame_alloc(1, 0);
        assert!(!frame.is_null());
        // SAFETY: The frame allocator provides the word-aligned task header and the ABI slot lies
        // within it.
        unsafe {
            *((frame as *mut u8)
                .add(crate::async_frame::ASYNC_FRAME_SLOT_COUNT_OFFSET)
                .cast::<i64>()) = 1;
            crate::async_frame::frame_publish_terminal(
                frame.cast(),
                crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED,
            );
        }
        // SAFETY: The fixture retains its task frame through attachment or supplies the
        // supported null placeholder.
        unsafe { core.add(1, frame.cast()) };

        let mut slots = Vec::new();
        core.trace_frames(&mut slots);
        assert_eq!(slots.len(), 1);
        let traced_slot = slots[0];
        // SAFETY: The trace callback returned a slot in the live scope's frame storage. The test
        // controls mutation during this access.
        assert_eq!(unsafe { *traced_slot }, frame.cast());

        core.begin_finish();
        assert!(!core.finish_and_release());
        let state = core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state.tasks.is_empty(),
            "finished task metadata must be reaped"
        );
        assert!(state.task_ids.is_empty());
        assert_eq!(state.task_ids.capacity(), 0);
        drop(state);
        assert_eq!(core.roots.slot_count(), 1);
        assert!(
            // SAFETY: The trace callback returned a slot in the live scope's frame storage. The
            // test controls mutation during this access.
            unsafe { *traced_slot }.is_null(),
            "released stable slot remains addressable but no longer roots a frame"
        );

        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn cancelled_result_uses_the_fieldless_enum_immediate_payload() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
        let mut result = alloc_cancelled_result();
        assert!(!result.is_null());
        // SAFETY: The GC word-aligns the two-word Result allocation. The discriminant and payload
        // occupy its first and second words.
        unsafe {
            assert_eq!(*result.cast::<i64>(), 1, "outer Result tag is Err");
            assert_eq!(
                *result.cast::<i64>().add(1),
                0,
                "fieldless Cancelled is immediate variant tag 0, not a GC pointer"
            );
        }
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { crate::gc::willow_push_root(&raw mut result) };
        crate::gc::willow_gc_collect();
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { crate::gc::willow_pop_roots(1) };
        // SAFETY: The GC word-aligns the two-word Result allocation. The discriminant and payload
        // occupy its first and second words.
        unsafe {
            assert_eq!(*result.cast::<i64>(), 1);
            assert_eq!(*result.cast::<i64>().add(1), 0);
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { reset_internal_for_test() };
    }

    #[test]
    fn deep_cancellation_and_scope_trees_use_iterative_traversal() {
        const DEPTH: usize = 20_000;

        let token_root = Arc::new(CancellationCore::default());
        let mut token_nodes = Vec::with_capacity(DEPTH + 1);
        token_nodes.push(Arc::clone(&token_root));
        for _ in 0..DEPTH {
            let child = token_nodes.last().unwrap().child();
            token_nodes.push(child);
        }
        token_root.cancel();
        assert!(
            token_nodes
                .iter()
                .all(|node| node.cancelled.load(Ordering::Acquire))
        );

        let scope_root = Arc::new(ScopeCore::default());
        let mut scope_nodes = Vec::with_capacity(DEPTH + 1);
        scope_nodes.push(Arc::clone(&scope_root));
        for _ in 0..DEPTH {
            let child = scope_nodes.last().unwrap().child();
            scope_nodes.push(child);
        }
        scope_root.cancel();
        scope_root.begin_finish();
        let mut tasks = Vec::new();
        let mut saw_cancelled = false;
        scope_root.snapshot(&mut tasks, &mut saw_cancelled);
        let mut slots = Vec::new();
        scope_root.trace_frames(&mut slots);
        assert!(saw_cancelled);
        assert!(tasks.is_empty());
        assert!(slots.is_empty());
        let finish = ScopeFinishState::new(Arc::clone(&scope_root));
        assert!(
            finish
                .traversal
                .lock()
                .unwrap()
                .poll(|_| panic!("empty scopes"))
        );
        assert_eq!(finish.traversal.lock().unwrap().counts, [DEPTH + 1, 0, 0]);
        assert!(scope_root.finish_and_release());
        assert!(scope_nodes.iter().all(|node| {
            let state = node
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closing && state.finished && state.saw_cancelled
        }));
    }
}
