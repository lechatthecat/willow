//! C ABI entry points for channels and select.

use super::*;
use crate::diagnostic_settings::StressKind;

#[cfg(test)]
#[path = "bounded_receive_tests.rs"]
mod bounded_receive_tests;
#[cfg(test)]
#[path = "select_probe_tests.rs"]
mod select_probe_tests;

/// Exclusive only for this active probe, never for a suspended task. The frame
/// and caller root cells retain all wrappers while the native reverse tokens
/// are out of the shared cell. A close racing the probe records its exact
/// revocation in the shared cell; restoration removes that local token before
/// any selected arm can release its channel roots.
struct SelectRegistration {
    control: std::sync::Arc<crate::panic_context::PanicContext>,
    channels: crate::task::ChannelOwnership,
    site: Option<crate::stack_trace::ExecutionSite>,
    publish_site: bool,
}

struct LockedSelection<'a> {
    channels: &'a mut crate::task::ChannelOwnership,
    control: &'a std::sync::Arc<crate::panic_context::PanicContext>,
    eligible: bool,
    published: bool,
}

impl ChannelRegistration for LockedSelection<'_> {
    fn install(
        &mut self,
        task: u64,
        token: ChannelOwnershipToken,
        retain: bool,
    ) -> (
        bool,
        Option<std::sync::Weak<crate::panic_context::PanicContext>>,
    ) {
        debug_assert_eq!(task, self.control.owner());
        if !self.eligible {
            return (false, None);
        }
        self.published = true;
        let installed = self.channels.install_channel_ownership(token);
        (
            installed,
            (installed && retain).then(|| std::sync::Arc::downgrade(self.control)),
        )
    }

    fn clear(&mut self, task: u64, token: ChannelOwnershipToken) {
        debug_assert_eq!(task, self.control.owner());
        self.channels.clear_channel_ownership(token);
    }
}

impl SelectRegistration {
    fn new(control: std::sync::Arc<crate::panic_context::PanicContext>) -> Self {
        let site = crate::stack_trace::wait_site_of(control.owner())
            .map(crate::stack_trace::ExecutionSite::Published);
        let channels = control.lease_select_channels();
        Self {
            control,
            channels,
            site,
            publish_site: false,
        }
    }
}

impl ChannelRegistration for SelectRegistration {
    fn install(
        &mut self,
        task: u64,
        token: ChannelOwnershipToken,
        retain: bool,
    ) -> (
        bool,
        Option<std::sync::Weak<crate::panic_context::PanicContext>>,
    ) {
        debug_assert_eq!(task, self.control.owner());
        let state = self.control.task_state.load();
        if state.lifecycle().is_terminal()
            || ((state.cancel_requested()
                || state.lifecycle() == crate::task_state::TaskLifecycle::Cancelling)
                && !self.control.cancellation_cleanup_active())
        {
            return (false, None);
        }
        self.publish_site = true;
        let installed = self.channels.install_channel_ownership(token);
        (
            installed,
            (installed && retain).then(|| std::sync::Arc::downgrade(&self.control)),
        )
    }

    fn clear(&mut self, task: u64, token: ChannelOwnershipToken) {
        debug_assert_eq!(task, self.control.owner());
        self.channels.clear_channel_ownership(token);
    }
}

impl Drop for SelectRegistration {
    fn drop(&mut self) {
        self.control.restore_select_channels(
            std::mem::take(&mut self.channels),
            if self.publish_site {
                self.site.take()
            } else {
                None
            },
        );
    }
}

/// Probe channel-only select arms while the active poll owns its reverse links.
/// Every result and reservation uses the ordinary readiness implementation; the
/// lease only batches reverse-ownership synchronization. It is restored before
/// returning, including when cancellation makes every arm unready.
///
/// # Safety
/// `roots` addresses `count` registered, writable channel-root-cell pointers.
/// `send` and `ready` address `count` bytes; send contains 0 for receive or 1 for
/// send, and ready is writable and disjoint from the other arrays. All storage
/// and registrations remain live throughout the call. The caller owns its poll.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_select_probe(
    roots: *const *mut *mut c_void,
    send: *const u8,
    ready: *mut u8,
    count: usize,
) {
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    if count == 0 {
        return;
    }
    // SAFETY: The caller provides all three arrays for the declared count.
    let (roots, send, ready) = unsafe {
        (
            std::slice::from_raw_parts(roots, count),
            std::slice::from_raw_parts(send, count),
            std::slice::from_raw_parts_mut(ready, count),
        )
    };
    fn probe(
        roots: &[*mut *mut c_void],
        send: &[u8],
        ready: &mut [u8],
        registration: &mut impl ChannelRegistration,
    ) {
        for ((&root, &send), ready) in roots.iter().zip(send).zip(ready) {
            // SAFETY: The enclosing ABI caller retains and registers every root cell.
            let raw = unsafe { *root };
            // SAFETY: The current root cell contains a live channel or null.
            *ready = unsafe {
                if send == 0 {
                    channel_recv_ready(raw, registration)
                } else {
                    channel_send_ready(raw, registration)
                }
            } as u8;
        }
    }
    let current = crate::scheduler::willow_sched_current_task();
    if let Some(control) = crate::scheduler::current_channel_control(current) {
        let mut registration = SelectRegistration::new(control);
        probe(roots, send, ready, &mut registration);
    } else {
        probe(roots, send, ready, &mut CurrentRegistration);
    }
}

/// Atomically choose a receive arm of a small channel-only select. Distinct
/// cores are locked in address order, so the readiness set and fair choice are
/// observed together. Only the winner acquires a new reservation; its value
/// remains in the shared FIFO for the ordinary consume/cancellation protocol.
/// Existing losing generations are reconciled by the ordinary select cleanup.
///
/// # Safety
/// `roots` addresses `count` registered channel-root-cell pointers, with count
/// in 2..=4. Each cell contains null or a live channel and remains registered
/// through the call. The caller exclusively owns its active task poll.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_select_recv_probe(
    roots: *const *mut *mut c_void,
    count: usize,
) -> i64 {
    assert!((2..=4).contains(&count));
    let no_preempt = crate::preempt::NoPreemptGuard::enter();
    // SAFETY: The ABI caller supplies this live array of registered root cells.
    let roots = unsafe { std::slice::from_raw_parts(roots, count) };
    let current = crate::scheduler::willow_sched_current_task();
    let Some(control) = crate::scheduler::current_channel_control(current) else {
        let mut ready = [0; 4];
        // SAFETY: Forward the registered cells to the compatibility probe.
        unsafe {
            willow_channel_select_probe(roots.as_ptr(), [0; 4].as_ptr(), ready.as_mut_ptr(), count)
        };
        let total = ready[..count].iter().filter(|&&flag| flag != 0).count();
        return if total == 0 {
            -1
        } else {
            let rank = select_rotation() as usize % total;
            ready[..count]
                .iter()
                .enumerate()
                .filter(|&(_, &flag)| flag != 0)
                .nth(rank)
                .expect("fair rank names a ready receive arm")
                .0 as i64
        };
    };
    let site =
        crate::stack_trace::wait_site_of(current).map(crate::stack_trace::ExecutionSite::Published);
    let mut raw = [std::ptr::null_mut(); 4];
    let mut cores = [None; 4];
    for (index, &root) in roots.iter().enumerate() {
        // SAFETY: Registered cells retain their wrapper and stable native core.
        raw[index] = unsafe { *root };
        // SAFETY: No collecting call occurs while these rooted cores are borrowed.
        cores[index] = unsafe { channel_from_raw(raw[index]) }.map(|channel| &**channel);
    }
    crate::task::prepare_channel_wait_links();
    let mut order = [0, 1, 2, 3];
    order[..count].sort_unstable_by_key(|&index| {
        cores[index].map_or(0, |core| std::ptr::from_ref(core) as usize)
    });
    let mut states: [Option<crate::native_memory::MutexGuard<'_, WillowChannelState>>; 4] =
        std::array::from_fn(|_| None);
    let mut owner = [0; 4];
    let mut previous = None;
    for &index in &order[..count] {
        let Some(core) = cores[index] else { continue };
        let address = std::ptr::from_ref(core) as usize;
        if let Some((old_address, slot)) = previous
            && old_address == address
        {
            owner[index] = slot;
            continue;
        }
        owner[index] = index;
        previous = Some((address, index));
        let mut state = lock_channel_state(core);
        refill_from_inbox(core, &mut state);
        if state.values.len() <= state.recv_claims.len()
            && !(state.closed && state.values.is_empty())
        {
            close_inbox(core, &mut state);
        }
        states[index] = Some(state);
    }
    let mut registered = 0;
    let selected = control.select_channel_ownership(site, |channels, eligible| {
        let mut registration = LockedSelection {
            channels,
            control: &control,
            eligible,
            published: false,
        };
        let mut ready = [false; 4];
        for index in 0..count {
            ready[index] = cores[index].is_none()
                || states[owner[index]].as_ref().is_some_and(|state| {
                    state.recv_claims.contains_key(&current)
                        || (state.closed && state.values.is_empty())
                        || (eligible && state.values.len() > state.recv_claims.len())
                });
        }
        let available = ready[..count].iter().filter(|&&ready| ready).count();
        if available != 0 {
            let rank = select_rotation() as usize % available;
            let selected = ready[..count]
                .iter()
                .enumerate()
                .filter(|&(_, &ready)| ready)
                .nth(rank)
                .map(|(index, _)| index)
                .expect("fair rank names a ready receive arm");
            if cores[selected].is_some() {
                let state = states[owner[selected]]
                    .as_mut()
                    .expect("non-null selected core is locked");
                if !(state.recv_claims.contains_key(&current)
                    || state.closed && state.values.is_empty()
                    || claim_available_receive_if(
                        raw[selected],
                        state,
                        current,
                        &mut registration,
                        || eligible,
                    ))
                {
                    return (-1, registration.published);
                }
            }
            return (selected as i64, registration.published);
        }
        for index in 0..count {
            if cores[index].is_some() && owner[index] == index {
                registered += usize::from(register_wait_with(
                    raw[index],
                    &mut states[index]
                        .as_mut()
                        .expect("distinct non-null core is locked")
                        .waiters,
                    current,
                    ChannelRole::RecvWait,
                    &mut registration,
                ));
            }
        }
        (-1, registration.published)
    });
    drop(states);
    drop(no_preempt);
    for _ in 0..registered {
        crate::observability::record(
            crate::observability::RuntimeEventKind::ChannelWait,
            None,
            current,
            0,
        );
    }
    if selected < 0 {
        crate::gc::stress_collect(StressKind::Scheduler);
    }
    selected
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_channel_new(is_ref: i64) -> *mut c_void {
    ensure_channel_registered();
    let is_ref = is_ref != 0;
    const { assert!(align_of::<WillowAbiChannel>() <= align_of::<crate::gc::GcHeader>()) };
    // SAFETY: The constructor selects the matching payload layout and initializes its fields
    // before exposing it or reaching a GC point.
    let payload = unsafe {
        crate::gc::willow_alloc_with_layout(
            crate::gc::GcObjectKind::Channel,
            CHANNEL_TYPE_ID,
            std::mem::size_of::<WillowAbiChannel>() as i64,
            0,
        )
    };
    if payload.is_null() {
        return std::ptr::null_mut();
    }
    // Placement-init into GC memory. `drop_channel` runs the Rust destructor
    // during sweep so the state-owned queue buffers are released too.
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    unsafe {
        (payload as *mut WillowAbiChannel).write(WillowAbiChannel::new(is_ref));
    }
    payload as *mut c_void
}

/// `Channel<T>::with_capacity(n)`: a BOUNDED channel — `send`
/// on a full buffer parks the producer until a `recv` frees space or the
/// channel closes. Capacity must be positive; rendezvous (capacity 0) is
/// explicitly unsupported in v1.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_channel_new_bounded(is_ref: i64, capacity: i64) -> *mut c_void {
    if capacity <= 0 {
        channel_raise_with(
            "channel capacity must be positive (rendezvous channels are not supported)",
        );
        return std::ptr::null_mut();
    }
    let raw = willow_channel_new(is_ref);
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    if let Some(channel) = unsafe { channel_from_raw(raw) } {
        lock_channel_state(channel).capacity = Some(capacity as usize);
    }
    raw
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_try_send_i64(raw: *mut c_void, value: i64) -> i32 {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { channel_try_send_value(raw, WillowChannelValue { i64_value: value }) }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_try_send_bool(raw: *mut c_void, value: u8) -> i32 {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { channel_try_send_value(raw, bool_channel_value(value)) }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_try_send_f64(raw: *mut c_void, value: f64) -> i32 {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { channel_try_send_value(raw, WillowChannelValue { f64_value: value }) }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_try_send_ptr(raw: *mut c_void, value: *mut c_void) -> i32 {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { channel_try_send_value(raw, WillowChannelValue { ptr_value: value }) }
}

/// Send-readiness probe for select send cases: 1 when not full
/// (or closed/unbounded); 0 after registering the running task as a send
/// waiter on a FULL bounded channel. A closed channel is ready so the arm is
/// chosen and its send raises `send on closed channel`, the same panic as a
/// plain `send`.
///
/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_send_ready(raw: *mut c_void) -> i32 {
    // SAFETY: Forward the live channel contract to the ordinary registration path.
    unsafe { channel_send_ready(raw, &mut CurrentRegistration) }
}

unsafe fn channel_send_ready(raw: *mut c_void, registration: &mut impl ChannelRegistration) -> i32 {
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    let Some(channel) = (unsafe { channel_from_raw(raw) }) else {
        return 1;
    };
    crate::task::prepare_channel_wait_links();
    let mut state = lock_channel_state(channel);
    let current = crate::scheduler::willow_sched_current_task();
    if state.closed || state.send_handoffs.contains_key(&current) || !state_is_full(&state) {
        return 1;
    }
    let registered = register_wait_with(
        raw,
        &mut state.send_waiters,
        current,
        ChannelRole::SendWait,
        registration,
    );
    drop(state);
    drop(_no_preempt);
    if registered {
        crate::observability::record(
            crate::observability::RuntimeEventKind::ChannelWait,
            None,
            current,
            1,
        );
    }
    0
}

/// Cooperative `recv` readiness probe: returns 1 if a value is
/// available OR the channel is closed (the caller then reads the value, or
/// observes the closed-empty state: `willow_channel_recv_*` raises it as a
/// language panic, `willow_channel_recv_opt_into` answers `None`);
/// returns 0 if the channel is empty and open,
/// after registering the currently-running task as a waiter — the caller's poll
/// fn then returns Pending and is woken by a later `send`/`close`.
///
/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_ready(raw: *mut c_void) -> i32 {
    // SAFETY: Forward the live channel contract to the ordinary registration path.
    unsafe { channel_recv_ready(raw, &mut CurrentRegistration) }
}

unsafe fn channel_recv_ready(raw: *mut c_void, registration: &mut impl ChannelRegistration) -> i32 {
    let no_preempt = crate::preempt::NoPreemptGuard::enter();
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    let Some(channel) = (unsafe { channel_from_raw(raw) }) else {
        return 1;
    };
    crate::task::prepare_channel_wait_links();
    let mut state = lock_channel_state(channel);
    let current = crate::scheduler::willow_sched_current_task();
    if state.recv_claims.contains_key(&current) {
        return 1;
    }
    refill_from_inbox(channel, &mut state);
    if state.values.len() <= state.recv_claims.len() && !(state.closed && state.values.is_empty()) {
        // About to park: values sent since the refill join the queue first.
        close_inbox(channel, &mut state);
    }
    if state.values.len() > state.recv_claims.len() {
        if current == 0 {
            return 1;
        }
        return i32::from(claim_available_receive(
            raw,
            &mut state,
            current,
            registration,
        ));
    }
    // A closed channel with reserved values is not empty for its owners.
    if state.closed && state.values.is_empty() {
        return 1;
    }
    park_receiver_with(raw, state, no_preempt, current, registration)
}

fn claim_available_receive(
    raw: *mut c_void,
    state: &mut WillowChannelState,
    current: u64,
    registration: &mut impl ChannelRegistration,
) -> bool {
    claim_available_receive_if(raw, state, current, registration, || {
        !crate::scheduler::current_task_cancel_pending(current)
    })
}

fn claim_available_receive_if(
    raw: *mut c_void,
    state: &mut WillowChannelState,
    current: u64,
    registration: &mut impl ChannelRegistration,
    eligible: impl FnOnce() -> bool,
) -> bool {
    let (generation, installed) = if let Some(wait) = state.waiters.ticket(current) {
        state.waiters.remove_ticket(current, wait);
        let installed = eligible();
        if !installed {
            registration.clear(current, token(raw, ChannelRole::RecvWait, wait));
        }
        (wait, installed)
    } else {
        let generation = state.waiters.fresh_ticket();
        let claim = token(raw, ChannelRole::RecvClaim, generation);
        (generation, registration.install(current, claim, false).0)
    };
    if installed {
        state.recv_claims.insert(current, generation);
    }
    installed
}

/// Fused receive of a `recv` suspension, with one channel lock: returns 1
/// after writing the taken value's storage word to `out_payload`, 2 when the
/// channel is closed and drained (or null; the caller's ordinary receive then
/// raises or answers `None`), 0 after registering the running task as a
/// waiter, like `willow_channel_recv_ready`.
///
/// Same outcomes as `willow_channel_recv_ready` followed by the receive, minus
/// the receive claim it installs only to clear at once: nothing can run in
/// between, because the generated code has no safepoint there. A task with a
/// pending cancellation still takes no unreserved value. `select` keeps
/// `willow_channel_recv_ready`, since its probes must not consume.
///
/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. When a value is taken, out_payload must
/// exclusively address one aligned, writable i64 disjoint from the channel.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_take(raw: *mut c_void, out_payload: *mut i64) -> i32 {
    let no_preempt = crate::preempt::NoPreemptGuard::enter();
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    let Some(channel) = (unsafe { channel_from_raw(raw) }) else {
        return 2;
    };
    crate::task::prepare_channel_wait_links();
    let mut state = lock_channel_state(channel);
    let current = crate::scheduler::willow_sched_current_task();
    if !state.recv_claims.contains_key(&current) {
        refill_from_inbox(channel, &mut state);
        if state.values.len() <= state.recv_claims.len()
            && !(state.closed && state.values.is_empty())
        {
            // About to park: values sent since the refill join the queue first.
            close_inbox(channel, &mut state);
        }
    }
    if current != 0
        && !state.recv_claims.contains_key(&current)
        && state.values.len() > state.recv_claims.len()
        && crate::scheduler::current_task_cancel_pending(current)
    {
        // `willow_channel_recv_ready` refuses its claim here: the value stays
        // queued and the cancelled task parks to be unwound.
        clear_wait(raw, &mut state.waiters, current, ChannelRole::RecvWait);
        return 0;
    }
    if let Some(value) = take_value(raw, &mut state, current) {
        open_inbox_if_idle(channel, &mut state);
        let value = finish_take(raw, channel, state, value);
        // SAFETY: The ABI caller provides a live, aligned, writable output slot for this result.
        unsafe { out_payload.write(value.i64_value) };
        return 1;
    }
    if state.closed && state.values.is_empty() {
        return 2;
    }
    park_receiver(raw, state, no_preempt, current)
}

/// Register the running task as a receive waiter of an empty open channel and
/// answer 0: the caller's poll returns Pending until a send or close wakes it.
fn park_receiver(
    raw: *mut c_void,
    state: crate::native_memory::MutexGuard<'_, WillowChannelState>,
    no_preempt: crate::preempt::NoPreemptGuard,
    current: u64,
) -> i32 {
    park_receiver_with(raw, state, no_preempt, current, &mut CurrentRegistration)
}

fn park_receiver_with(
    raw: *mut c_void,
    mut state: crate::native_memory::MutexGuard<'_, WillowChannelState>,
    no_preempt: crate::preempt::NoPreemptGuard,
    current: u64,
    registration: &mut impl ChannelRegistration,
) -> i32 {
    let registered = register_wait_with(
        raw,
        &mut state.waiters,
        current,
        ChannelRole::RecvWait,
        registration,
    );
    drop(state);
    drop(no_preempt);
    if registered {
        crate::observability::record(
            crate::observability::RuntimeEventKind::ChannelWait,
            None,
            current,
            0,
        );
    }
    if current != 0 {
        crate::gc::stress_collect(StressKind::Scheduler);
    }
    0
}

/// Remove the currently-running task from this channel's waiter queue. A cooperative `select`
/// registers itself (via recv_ready) on
/// every recv channel while waiting; once it picks a case it must unregister
/// from all of them so a later send/close does not spuriously wake the
/// already-resumed task.
///
/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_unregister_waiter(raw: *mut c_void) {
    // SAFETY: The handle is null or the live channel retained for this operation.
    unsafe { willow_channel_select_cleanup(raw, std::ptr::null_mut(), -1) };
}

/// Reconcile a select's channel arms under one reverse-ownership lock. Aliased
/// arms detach a token at most once; ready arms with no losing ownership take no
/// channel lock. Values remain in the shared traced FIFO throughout cleanup.
///
/// # Safety
/// `roots` addresses `count` pointers to distinct writable, registered GC root
/// cells, each containing null or a live channel. The cells, array and their
/// registrations remain live for this call. `winner` is null or a live channel.
/// The calling task owns its active poll and may not suspend during the call.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_select_cleanup_many(
    roots: *const *mut *mut c_void,
    count: usize,
    winner: *mut c_void,
    direction: i64,
) {
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    let current = crate::scheduler::willow_sched_current_task();
    if count == 0 || current == 0 {
        return;
    }
    // SAFETY: The ABI caller supplies the live array of registered root cells.
    let roots = unsafe { std::slice::from_raw_parts(roots, count) };
    // Four arms need no native allocation. Larger lists use O(arms) scratch;
    // indexed reverse ownership bounds both unique and repeated arm work.
    let mut inline = [SelectCleanup::default(); 4];
    let mut overflow = if count > inline.len() {
        vec![SelectCleanup::default(); count]
    } else {
        Vec::new()
    };
    let channels = if count <= inline.len() {
        &mut inline[..count]
    } else {
        &mut overflow[..]
    };
    for (channel, &root) in channels.iter_mut().zip(roots) {
        // SAFETY: Each root cell is live and contains its current channel handle.
        let raw = unsafe { *root };
        // SAFETY: The registered root retains the wrapper and its native core.
        let Some(core) = (unsafe { channel_from_raw(raw) }) else {
            continue;
        };
        channel.channel = &**core as *const ChannelCore as usize;
        channel.root = root;
        channel.keep = if raw == winner {
            match direction {
                0 => Some(ChannelRole::RecvWait),
                1 => Some(ChannelRole::SendWait),
                _ => None,
            }
        } else {
            None
        };
    }
    crate::scheduler::take_select_channels(current, channels);
    // Reconcile EVERY detached generation before the first collecting wake.
    // The active poll cannot retire, and no ownership lock nests a channel lock.
    for channel in channels.iter_mut() {
        if channel.tokens.iter().all(Option::is_none) {
            continue;
        }
        // SAFETY: The caller's root retains this immovable native core.
        let core = unsafe { &*(channel.channel as *const ChannelCore) };
        crate::observation::record(crate::observation::Event::SelectCleanupChannelLocks, 1);
        let mut state = lock_channel_state(core);
        for token in channel.tokens.iter().flatten() {
            remove_exact_channel(&mut state, current, *token);
        }
        channel.wake = [
            !state.waiters.is_empty()
                && (state.values.len() > state.recv_claims.len()
                    || (state.closed && state.values.is_empty())),
            !state.send_waiters.is_empty() && !state.closed && !state_is_full(&state),
        ];
    }
    for channel in channels {
        if !channel.wake[0] && !channel.wake[1] {
            continue;
        }
        // SAFETY: Registered roots retain cores through each collecting wake.
        let core = unsafe { &*(channel.channel as *const ChannelCore) };
        if channel.wake[0] {
            // SAFETY: Reload from the registered cell after any earlier GC.
            wake_waiters_bounded(unsafe { *channel.root }, core, true);
        }
        if channel.wake[1] {
            // SAFETY: Reload from the registered cell after any earlier GC.
            wake_waiters_bounded(unsafe { *channel.root }, core, false);
        }
    }
}

/// Called per channel arm by select, before committing its
/// winning operation. Direction: 0 recv, 1 send, -1 non-channel winner.
/// Repeated calls for aliased arms are harmless and retain the winning role.
///
/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_select_cleanup(
    raw: *mut c_void,
    winner: *mut c_void,
    direction: i64,
) {
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    let Some(channel) = (unsafe { channel_from_raw(raw) }) else {
        return;
    };
    // Only the native core may be borrowed across deferred-job allocation.
    let channel: &ChannelCore = channel;
    let current = crate::scheduler::willow_sched_current_task();
    if current == 0 {
        return;
    }
    let (wake_receivers, wake_senders) = {
        let mut state = lock_channel_state(channel);
        if raw != winner || direction != 0 {
            clear_wait(raw, &mut state.waiters, current, ChannelRole::RecvWait);
            clear_reservation(raw, &mut state.recv_claims, current, ChannelRole::RecvClaim);
        }
        if raw != winner || direction != 1 {
            clear_wait(raw, &mut state.send_waiters, current, ChannelRole::SendWait);
            clear_reservation(
                raw,
                &mut state.send_handoffs,
                current,
                ChannelRole::SendHandoff,
            );
        }
        (
            !state.waiters.is_empty()
                && (state.values.len() > state.recv_claims.len()
                    || (state.closed && state.values.is_empty())),
            !state.send_waiters.is_empty() && !state.closed && !state_is_full(&state),
        )
    };
    // A later registration probes availability under this same mutex. Only
    // existing waiters can need compensation for the reservations released here.
    let raw = if wake_receivers {
        wake_waiters_bounded(raw, channel, true)
    } else {
        raw
    };
    if wake_senders {
        wake_waiters_bounded(raw, channel, false);
    }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_send_i64(raw: *mut c_void, value: i64) {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { willow_channel_send_value(raw, WillowChannelValue { i64_value: value }) };
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_send_bool(raw: *mut c_void, value: u8) {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { willow_channel_send_value(raw, bool_channel_value(value)) };
}

/// A bool payload with every byte initialized: `recv_opt` hands the whole
/// word out, and the compiler narrows it back to `bool`.
fn bool_channel_value(value: u8) -> WillowChannelValue {
    WillowChannelValue {
        i64_value: i64::from(value),
    }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_send_f64(raw: *mut c_void, value: f64) {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { willow_channel_send_value(raw, WillowChannelValue { f64_value: value }) };
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. For a reference payload the word must be null
/// or the current address of a live managed object of the declared element type.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_send_ptr(raw: *mut c_void, value: *mut c_void) {
    // SAFETY: The typed send supplies the live channel and matching union member; after a
    // collecting wait both the channel and any reference value are reloaded from roots.
    unsafe { willow_channel_send_value(raw, WillowChannelValue { ptr_value: value }) };
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_i64(raw: *mut c_void) -> i64 {
    // SAFETY: The channel element ABI supplies the initialized union representation read by this
    // operation.
    unsafe { willow_channel_recv_value(raw).i64_value }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_bool(raw: *mut c_void) -> u8 {
    // SAFETY: The channel element ABI supplies the initialized union representation read by this
    // operation.
    unsafe { willow_channel_recv_value(raw).bool_value }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_f64(raw: *mut c_void) -> f64 {
    // SAFETY: The channel element ABI supplies the initialized union representation read by this
    // operation.
    unsafe { willow_channel_recv_value(raw).f64_value }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_ptr(raw: *mut c_void) -> *mut c_void {
    // SAFETY: The channel element ABI supplies the initialized union representation read by this
    // operation.
    unsafe { willow_channel_recv_value(raw).ptr_value }
}

/// `Channel<T>::recv_opt()`: like `recv`, but a closed,
/// drained channel answers `None` instead of raising. Returns 0 (`Some`) after
/// writing the received storage word to `out_payload`, or 1 (`None`) — the
/// same tag/payload protocol as `willow_map_get_into`, so the compiler builds
/// the `Option<T>` with the same code.
///
/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait. Even for a null or closed channel, out_payload
/// must exclusively address one aligned, writable i64 disjoint from the channel and stable
/// across any wait.
///
/// ```compile_fail,E0133
/// let mut word = 0i64;
/// willow_runtime::channel::willow_channel_recv_opt_into(std::ptr::null_mut(), &mut word);
/// ```
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_recv_opt_into(
    raw: *mut c_void,
    out_payload: *mut i64,
) -> i64 {
    // SAFETY: The ABI caller provides a live, aligned, writable output slot for this result.
    unsafe { out_payload.write(0) };
    match channel_recv_or_closed(raw) {
        Some(value) => {
            // SAFETY: The ABI caller provides a live, aligned, writable output slot for this
            // result.
            unsafe { out_payload.write(value.i64_value) };
            0
        }
        None => 1,
    }
}

/// # Safety
/// A non-null raw handle must denote a live Willow channel from this runtime, kept reachable
/// through the operation, including any wait.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_channel_close(raw: *mut c_void) {
    // SAFETY: The channel constructor places WillowAbiChannel in word-aligned GC storage.
    let Some(channel) = (unsafe { channel_from_raw(raw) }) else {
        return;
    };
    let _no_preempt = crate::preempt::NoPreemptGuard::enter();
    let mut wake = HashSet::new();
    {
        let mut state = lock_channel_state(channel);
        close_inbox(channel, &mut state);
        state.closed = true;
        drain_waiters(
            channel,
            &mut state.send_waiters,
            ChannelRole::SendWait,
            &mut wake,
        );
        for (task, generation) in state.send_handoffs.drain() {
            crate::scheduler::clear_channel_ownership(
                task,
                token(raw, ChannelRole::SendHandoff, generation),
            );
            wake.insert(task);
        }
        if state.values.is_empty() {
            drain_waiters(
                channel,
                &mut state.waiters,
                ChannelRole::RecvWait,
                &mut wake,
            );
        }
    }
    let wake: Vec<_> = wake.into_iter().collect();
    // The native Vec remains valid across scheduler GC stress points.
    // SAFETY: The slice supplies exactly the indicated number of task IDs and remains live for the
    // call.
    unsafe { crate::scheduler::willow_sched_wake_many(wake.as_ptr(), wake.len()) };
    wake_recv_waiters(channel);
}

/// Monotonic seed for pseudo-random ready-case selection in `select`. Selection order is
/// pseudo-randomized to avoid SYSTEMATIC
/// source-order starvation; this is not a bounded-fairness guarantee.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_select_rotation() -> i64 {
    select_rotation()
}

fn select_rotation() -> i64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ROTATION: AtomicU64 = AtomicU64::new(0);
    // splitmix64 finalizer over a counter: a bare counter aliases when a
    // program performs a fixed even number of selects per loop iteration
    // (k = counter % 2 would never change), the mix breaks that periodicity.
    let mut z = ROTATION
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((z ^ (z >> 31)) & 0x7FFF_FFFF_FFFF_FFFF) as i64
}
