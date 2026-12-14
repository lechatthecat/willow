//! Lexical owner-local task scopes. Only identities cross foreign wake paths;
//! frames and cleanup always run on the worker leased before publication.
use super::*;

#[derive(Debug)]
pub(crate) struct Scope {
    thread: std::thread::ThreadId,
    children: Mutex<std::collections::HashMap<u64, FrameRoot>>,
}

#[derive(Debug)]
struct FrameRoot(usize);
impl Drop for FrameRoot {
    fn drop(&mut self) {
        crate::gc::remove_runtime_root_in(crate::runtime::current(), self.0 as *mut u8);
    }
}
impl Scope {
    pub(crate) fn completed(&self, id: u64) {
        // Terminal publication invokes registrations outside task-table locks.
        // Roots are released outside this mutex as well: a GC handshake may park.
        let root = willow_abi::sync::recover_lock(self.children.lock()).remove(&id);
        drop(root);
    }
}

/// Enter the compiler's lexical `local` block. The calling task keeps its
/// owner lease until termination, including after the last scope has drained.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_local_executor_enter() -> i8 {
    let id = current_task_id().expect("local executor requires a running Willow task");
    let components = global_components();
    components
        .tasks
        .with_mut(id, |task| {
            task.worker_affinity
                .get_or_insert_with(|| components.affinities.acquire(current_worker()))
                .retain_for_local_task();
            task.push_local_scope(Arc::new(Scope {
                thread: std::thread::current().id(),
                children: Mutex::new(Default::default()),
            }));
        })
        .expect("running task remains registered");
    1
}

/// Publish a newly initialized compiler frame directly to the owner queue.
///
/// # Safety
/// `frame` is a live, initialized, nonmoving compiler frame. Its entries match
/// its layout. The caller has an active local scope and keeps captures rooted
/// until this call registers the frame. No eager task may be passed here.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_frame_spawn_local(frame: *mut c_void) -> i64 {
    let parent = current_task_id().expect("local spawn requires its owner task");
    let owner = current_worker();
    let components = global_components();
    let scope = components
        .tasks
        .with(parent, |task| {
            let scope = task
                .local_scope()
                .expect("local spawn requires an active executor scope");
            assert_eq!(
                scope.thread,
                std::thread::current().id(),
                "local executor changed OS thread"
            );
            assert_eq!(task.required_worker(), Some(owner));
            Arc::clone(scope)
        })
        .expect("local spawn parent is running");
    // SAFETY: forwarded initialized frame contract, with this owner's scope.
    unsafe { publish_owner_frame(frame, Some(&scope)) as i64 }
}

/// Publish on the current owner's lane, also used by synchronous root entries
/// before they start driving the scheduler. No source body runs before pinning.
///
/// # Safety
/// `frame` has the initialized compiler prefix and remains rooted by its caller.
pub(super) unsafe fn publish_owner_frame(frame: *mut c_void, scope: Option<&Arc<Scope>>) -> u64 {
    let _unit = crate::frame_reclaim::ExecutionUnit::enter();
    let owner = current_worker();
    let components = global_components();
    // SAFETY: the compiler initializes the full prefix before this entry.
    let entry = unsafe { continuation::entry_of(frame) };
    if scope.is_some() {
        // SAFETY: The initialized frame is exclusively owned before publication.
        unsafe { crate::panic_context::joined::mark(frame) };
    }
    let target = components.spawn_target();
    let id = target.reserve_task_id();
    // A synchronous root (no scope) blocks its caller until it completes, as
    // the inline call it replaces did; it starts no concurrent task.
    if scope.is_some() {
        drive::require_static_mut_task_start(components.begin_task_start());
    }
    let runtime = crate::runtime::current();
    let mut root = task_api::PendingSpawnRoot::new(runtime, frame.cast());
    // SAFETY: the initialized compiler prefix reserves this task identity slot.
    unsafe { *frame.cast::<u64>().add(4) = id };
    crate::gc::publish_frame_slots_in(
        runtime,
        frame.cast(),
        None,
        crate::gc::PublicationPoint::Spawn,
        true,
    );
    // The scope owns a second root through terminal result consumption/drain.
    // Register before either the queue or a collection can observe the task.
    if let Some(scope) = scope {
        crate::gc::add_task_frame_root_in(runtime, frame.cast());
        willow_abi::sync::recover_lock(scope.children.lock()).insert(id, FrameRoot(frame as usize));
    }
    target.publish_local(
        id,
        entry.poll,
        frame,
        entry.cancel,
        !entry.native_poll,
        entry.native_cleanup,
        owner,
    );
    root.publish();
    if let Some(scope) = scope {
        super::task_api::register_completion(
            id,
            crate::cancellation::CompletionRegistration::Local {
                scope: Arc::downgrade(scope),
                id,
            },
        );
    }
    crate::gc::stress_collect(crate::diagnostic_settings::StressKind::Scheduler);
    id
}

/// Cancel and drain the scope before any surrounding storage can expire.
/// Joins park the owning task's native stack, freeing its sole worker to poll
/// local children. No recursive scheduler drive or blocking wait is introduced.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_local_executor_exit() {
    let parent = current_task_id().expect("local executor exit requires its owner task");
    let scope = global_components()
        .tasks
        .with_mut(parent, |task| {
            task.pop_local_scope()
                .expect("local executor scopes are balanced")
        })
        .expect("owner remains registered through scope cleanup");
    assert_eq!(
        scope.thread,
        std::thread::current().id(),
        "local executor cleanup changed OS thread"
    );
    let _cleanup = crate::panic_context::StructuredTaskCleanup::enter();
    let children = std::mem::take(&mut *willow_abi::sync::recover_lock(scope.children.lock()));
    for &id in children.keys() {
        willow_sched_cancel(id);
    }
    for (id, frame) in children {
        // SAFETY: the scope owns an independent root for this nonmoving frame.
        let done = unsafe { willow_task_join(frame.0 as *mut c_void, id) };
        assert_ne!(done, 0, "structured cleanup must drain cancellation");
        drop(frame);
    }
}

#[cfg(test)]
mod tests;
