use crate::id_hash::IdSet;
use crate::lock_wait::{LockId, LockWaitLink, LockWaitPhase, RegistrationToken};
use crate::task_state::{
    AtomicTaskState, BoundaryOutcome, ClaimOutcome, TaskLifecycle, WakeOutcome,
};
use crate::wait_queue::WaitQueue;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub type RuntimeTaskId = u64;

/// The existing stable context owns lifecycle and channel reverse ownership.
/// Every lifecycle writer uses CAS, including writers holding the task shard.
#[derive(Debug)]
pub(crate) struct SharedTaskState(pub(crate) Arc<crate::panic_context::PanicContext>);
impl std::ops::Deref for SharedTaskState {
    type Target = AtomicTaskState;
    fn deref(&self) -> &Self::Target {
        &self.0.task_state
    }
}

/// Channel-side phases. Reverse links use RecvWait/SendWait for the entire
/// wait-to-reservation cycle, preserving one identity through consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ChannelRole {
    RecvWait,
    RecvClaim,
    SendWait,
    SendHandoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ChannelOwnershipToken {
    /// Stable native ChannelCore identity, never a movable GC payload address.
    /// The task frame must retain the owning channel through terminal cleanup.
    pub channel: usize,
    pub role: ChannelRole,
    pub generation: u64,
}

// Generation is deliberately excluded: one live generation per channel/role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChannelOwnershipKey(usize, ChannelRole);

impl ChannelOwnershipToken {
    fn key(self) -> ChannelOwnershipKey {
        ChannelOwnershipKey(self.channel, self.role)
    }
}

#[cfg(test)]
const CHANNEL_OWNERSHIP_HASHES: crate::observation::Counter =
    crate::observation::Counter(crate::observation::Event::ChannelOwnershipHashes);
#[cfg(test)]
const CHANNEL_OWNERSHIP_SCANS: crate::observation::Counter =
    crate::observation::Counter(crate::observation::Event::ChannelOwnershipScans);

impl std::hash::Hash for ChannelOwnershipKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        crate::observation::record(crate::observation::Event::ChannelOwnershipHashes, 1);
        std::hash::Hash::hash(&(self.0, self.1), state);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeTaskState {
    Ready,
    Running,
    Parked,
    /// Detached from a scheduler worker while a bounded blocking-pool job owns
    /// the native syscall. A completion wake moves it back to Ready.
    BlockedSyscall,
    Completed,
    Panicked,
    /// Cancel-requested task whose cleanup entry (`cancel_fn`) is currently
    /// being run by a worker. In-flight: not claimable, not
    /// done for awaiters.
    Cancelling,
    /// Cooperatively cancelled: the task was cancel-requested
    /// and reached a scheduler boundary without being polled again. Awaiting a
    /// cancelled task is a runtime panic.
    Cancelled,
}

/// A compiler-generated cooperative resume entry point. Given the task's heap
/// async frame, it advances the state machine and returns a [`RuntimePoll`] code
/// (`0` = Pending, `1` = Ready). It must not block; to wait it registers a wake
/// (timer/channel/dependency) and returns Pending. Re-entrant into the scheduler
/// is allowed (e.g. to spawn or wake other tasks) — the driver holds no borrow
/// across the call.
pub type RuntimePollFn = unsafe extern "C" fn(frame: *mut c_void) -> i32;

/// Compiler-generated cancellation cleanup entry: runs the
/// task's still-pending `defer`s (reverse lexical order) against its frame.
/// Called by a worker WITHOUT the scheduler lock held, exactly like `poll`.
pub type RuntimeCancelFn = unsafe extern "C" fn(frame: *mut c_void);

/// Poll result codes returned by a [`RuntimePollFn`] (preemption spec §7).
///
/// `Pending`/`Ready` are the cooperative-async base codes; `Yield`/`Preempted`/
/// `Panicked` are the preemptible-task extension. `Yield` and
/// `Preempted` are both *runnable* outcomes (the scheduler requeues the task)
/// and differ only diagnostically: `Yield` is voluntary, `Preempted` is forced
/// by the runtime at a safepoint. They are emitted once compiler-inserted
/// safepoints land; the scheduler already honors them.
pub const RUNTIME_POLL_PENDING: i32 = willow_abi::RuntimePollResult::Pending as i32;
pub const RUNTIME_POLL_READY: i32 = willow_abi::RuntimePollResult::Ready as i32;
pub const RUNTIME_POLL_YIELD: i32 = willow_abi::RuntimePollResult::Yield as i32;
pub const RUNTIME_POLL_PREEMPTED: i32 = willow_abi::RuntimePollResult::Preempted as i32;
pub const RUNTIME_POLL_PANICKED: i32 = willow_abi::RuntimePollResult::Panicked as i32;
/// The task submitted native blocking work and detached from this worker.
pub const RUNTIME_POLL_BLOCKED_SYSCALL: i32 = willow_abi::RuntimePollResult::BlockedSyscall as i32;

/// Wait relationships a task only owns while it is actually waiting on
/// something. The overwhelmingly common case — a ready or
/// running task — has none of them, so they live behind one lazy allocation
/// instead of costing 160 inline bytes in every scheduler slot. The box is
/// released again as soon as the last relationship goes away, so a workload
/// that parks and resumes 10,000 tasks returns to its ready-task footprint.
#[derive(Debug, Default)]
pub(crate) struct TaskWaitLinks {
    /// Channel-only tasks need neither dependency queues nor lock state.
    wait_channels: Vec<ChannelOwnershipToken>,
    #[allow(
        clippy::box_collection,
        reason = "Avoid inline map metadata on small channel waits"
    )]
    channel_ownership_index: Option<Box<HashMap<ChannelOwnershipKey, usize>>>,
}

/// Stable channel reverse ownership. The task's existing context allocation owns
/// this cell through migration and terminal cleanup. Channel operations take its
/// mutex only after ChannelState; cleanup takes the links and releases this mutex
/// before visiting channels. No managed pointer is stored here.
#[derive(Debug, Default)]
pub(crate) struct ChannelOwnership {
    channels: Option<Box<TaskWaitLinks>>,
}

impl ChannelOwnership {
    /// During an active select lease this cell records foreign removals, in
    /// arrival order. No key lookup is needed: replay removes exact generations
    /// and repeated or stale removals remain harmless. Storage is O(removals).
    pub(crate) fn record_select_revocation(&mut self, token: ChannelOwnershipToken) {
        let wait = self.channels.get_or_insert_with(take_spare_wait_links);
        debug_assert!(wait.channel_ownership_index.is_none());
        wait.wait_channels.push(token);
    }

    /// Install exact ownership; repeated publication of the same token succeeds.
    pub(crate) fn install_channel_ownership(&mut self, token: ChannelOwnershipToken) -> bool {
        let wait = self.channels.get_or_insert_with(take_spare_wait_links);
        if wait.wait_channels.is_empty() {
            debug_assert!(wait.channel_ownership_index.is_none());
            // Terminal snapshots can recycle a box whose vector was taken.
            // Preserve the two-slot budget on that cold reuse path as well.
            wait.wait_channels.reserve_exact(2);
            wait.wait_channels.push(token);
            return true;
        }
        if let Some(index) = wait.channel_index(token.key()) {
            return wait.wait_channels[index] == token;
        }
        if let Some(index) = &mut wait.channel_ownership_index {
            index.insert(token.key(), wait.wait_channels.len());
        } else if wait.wait_channels.len() == SMALL_CHANNEL_WAIT {
            let mut index = HashMap::with_capacity(SMALL_CHANNEL_WAIT + 1);
            for (slot, existing) in wait.wait_channels.iter().enumerate() {
                index.insert(existing.key(), slot);
            }
            index.insert(token.key(), wait.wait_channels.len());
            wait.channel_ownership_index = Some(Box::new(index));
        }
        wait.wait_channels.push(token);
        true
    }

    pub(crate) fn clear_channel_ownership(&mut self, token: ChannelOwnershipToken) -> bool {
        let Some(wait) = self.channels.as_mut() else {
            return false;
        };
        // The ordinary handoff owns one slot. Recycle that same storage
        // directly, without generic index repair or inspecting unrelated joins.
        if wait.wait_channels.len() == 1 && wait.channel_ownership_index.is_none() {
            crate::observation::record(crate::observation::Event::ChannelOwnershipScans, 1);
            if wait.wait_channels[0] != token {
                return false;
            }
            wait.wait_channels.clear();
            recycle_wait_links(
                self.channels
                    .take()
                    .expect("matched channel token belongs to present wait links"),
            );
            return true;
        }
        let Some(index) = wait.channel_index(token.key()) else {
            return false;
        };
        if wait.wait_channels[index] != token {
            return false;
        }
        wait.wait_channels.swap_remove(index);
        if let Some(lookup) = &mut wait.channel_ownership_index {
            lookup.remove(&token.key());
            if let Some(moved) = wait.wait_channels.get(index) {
                *lookup
                    .get_mut(&moved.key())
                    .expect("swap-removed channel ownership retains the moved token index") = index;
            }
        }
        if wait.wait_channels.is_empty() {
            wait.channel_ownership_index = None;
            recycle_wait_links(
                self.channels
                    .take()
                    .expect("emptied channel wait links remain present until recycling"),
            );
        }
        true
    }

    /// Detach only the listed select's losing roles. The active poll owns these
    /// tokens until the caller reconciles the channel generations, without a
    /// safepoint or suspension in between. Other channels and the winning role
    /// remain registered for cancellation.
    pub(crate) fn take_select_channels(&mut self, channels: &mut [crate::channel::SelectCleanup]) {
        for channel in channels {
            for (slot, role) in [ChannelRole::RecvWait, ChannelRole::SendWait]
                .into_iter()
                .enumerate()
            {
                if channel.keep == Some(role) {
                    continue;
                }
                let Some(wait) = self.channels.as_mut() else {
                    break;
                };
                let Some(index) = wait.channel_index(ChannelOwnershipKey(channel.channel, role))
                else {
                    continue;
                };
                let token = wait.wait_channels.swap_remove(index);
                if let Some(lookup) = &mut wait.channel_ownership_index {
                    lookup.remove(&token.key());
                    if let Some(moved) = wait.wait_channels.get(index) {
                        *lookup
                            .get_mut(&moved.key())
                            .expect("moved channel token remains indexed") = index;
                    }
                }
                channel.tokens[slot] = Some(token);
            }
        }
        if self
            .channels
            .as_ref()
            .is_some_and(|wait| wait.wait_channels.is_empty())
        {
            let mut wait = self
                .channels
                .take()
                .expect("vacant channel links remain present");
            wait.channel_ownership_index = None;
            recycle_wait_links(wait);
        }
    }

    /// Take exact reverse references for cancellation outside the task shard.
    pub(crate) fn take_wait_channels(&mut self) -> Vec<ChannelOwnershipToken> {
        let channels = match self.channels.as_mut() {
            Some(wait) => {
                // Release capacity too, even if other kinds of wait links remain.
                wait.channel_ownership_index = None;
                std::mem::take(&mut wait.wait_channels)
            }
            None => Vec::new(),
        };
        if let Some(links) = self.channels.take() {
            recycle_wait_links(links);
        }
        channels
    }

    pub(crate) fn wait_channels(&self) -> &[ChannelOwnershipToken] {
        match self.channels.as_ref() {
            Some(wait) => &wait.wait_channels,
            None => &[],
        }
    }
}

/// Independent allocation: pure joins retain one allocation, while a channel
/// waiter pays only for its channel relationships. Mixed select waits own both.
#[derive(Debug, Default)]
pub(crate) struct TaskOtherWaitLinks {
    /// Tasks parked awaiting THIS task's completion; woken in registration
    /// order when it completes (dependency wake for `task.join()`,
    /// cooperative suspension). A `WaitQueue` rather than a `Vec` so 10,000 tasks
    /// awaiting one task register in expected O(1) each instead of O(n²)
    /// total, and so a cancelled waiter is removed without a scan.
    ///
    waiters: WaitQueue<RuntimeTaskId>,
    completions: Vec<crate::cancellation::CompletionRegistration>,
    local_scopes: Vec<Arc<crate::scheduler::local_executor::Scope>>,
    /// Tasks THIS task is registered on as a completion waiter — the reverse of
    /// `waiters`, mirroring `wait_channels`. Cancellation walks it to remove
    /// this task from those waiter lists in O(registered); without it a
    /// cancelled select task waiter lingers until its awaitee finishes. A set, not a queue: nothing depends on the order
    /// in which one task's awaitees are visited.
    ///
    awaiting: IdSet<RuntimeTaskId>,
    /// The lock this task is queued on, or holds a reserved handoff for. At most one: a
    /// critical section may not nest and may
    /// not suspend, so a task waits on one lock at a time. Cancellation takes
    /// this link under the task shard and reconciles at the lock afterwards,
    /// which is why the link carries the lock's identity and not just its
    /// address.
    lock_wait: Option<LockWaitLink>,
}

impl TaskWaitLinks {
    #[inline]
    fn channel_index(&self, key: ChannelOwnershipKey) -> Option<usize> {
        match &self.channel_ownership_index {
            Some(index) => index.get(&key).copied(),
            None => self.wait_channels.iter().position(|token| {
                crate::observation::record(crate::observation::Event::ChannelOwnershipScans, 1);
                token.key() == key
            }),
        }
    }

    /// Whether every relationship is gone, including waiter tombstones, so the
    /// owning task can drop the allocation.
    fn is_vacant(&self) -> bool {
        self.wait_channels.is_empty()
    }
}

impl TaskOtherWaitLinks {
    fn is_vacant(&self) -> bool {
        self.waiters.is_empty()
            && self.completions.is_empty()
            && self.local_scopes.is_empty()
            && self.awaiting.is_empty()
            && self.lock_wait.is_none()
    }
}

const SMALL_CHANNEL_WAIT: usize = 4;

thread_local! {
    /// At most two small vacant boxes per worker. One may be prepared while
    /// the running task still owns the box that its receive will release.
    static SPARE_WAIT_LINKS: std::cell::RefCell<[Option<Box<TaskWaitLinks>>; 2]> =
        const { std::cell::RefCell::new([None, None]) };
}

/// Prepare outside the channel mutex. A released small wait box supplies the
/// next registration without allocating on every channel round trip.
pub(crate) fn prepare_channel_wait_links() {
    SPARE_WAIT_LINKS.with(|spare| {
        let mut spare = spare.borrow_mut();
        if spare.iter().all(Option::is_none) {
            let mut links = Box::<TaskWaitLinks>::default();
            links.wait_channels.reserve_exact(2);
            spare[0] = Some(links);
        }
    });
}

fn take_spare_wait_links() -> Box<TaskWaitLinks> {
    SPARE_WAIT_LINKS
        .with(|spare| spare.borrow_mut().iter_mut().find_map(Option::take))
        .unwrap_or_default()
}

fn recycle_wait_links(links: Box<TaskWaitLinks>) {
    // Do not retain large select/await/fanout allocations. These checks inspect
    // capacities, never relationships; retained memory is bounded per worker.
    if links.wait_channels.capacity() > SMALL_CHANNEL_WAIT
        || links.channel_ownership_index.is_some()
    {
        return;
    }
    debug_assert!(links.is_vacant());
    SPARE_WAIT_LINKS.with(|spare| {
        if let Some(slot) = spare.borrow_mut().iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(links);
        }
    });
}

/// Diagnostic metadata tagged onto generated async tasks in both build modes.
/// Runtime-internal placeholders do not need it. It remains lazily allocated
/// separately from [`TaskWaitLinks`], so metadata does not allocate wait queues.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskDebugInfo {
    /// Source name of the suspending function this task runs, tagged at poll-fn entry.
    /// Used to render async stack traces from the suspended future chain.
    ///
    name: Option<std::borrow::Cow<'static, str>>,
    /// Source location of the call that spawned this task (file, line), for
    /// panic/debug traces.
    spawn_site: Option<Box<(String, u32)>>,
}

/// A scheduler-owned task. Inspect it by borrowing; copying the record would
/// duplicate its frame-root and wait-registration ownership.
#[derive(Debug)]
pub struct RuntimeTask {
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
    pub(crate) native_stack: Option<Box<crate::native_stack::NativeStack>>,
    pub id: RuntimeTaskId,
    /// Atomic lifecycle and run-queue ownership. This is the only source of
    /// truth for Ready/Running/Parked/BlockedSyscall/Cancelling and replaces
    /// the former state + wake/cancel/in-queue fields.
    pub(crate) state: SharedTaskState,
    /// Cooperative resume entry, or `None` for a bookkeeping-only placeholder.
    pub poll: Option<RuntimePollFn>,
    /// Generated polls manage their own lazy synchronous stack boundaries.
    pub(crate) cooperative_poll: bool,
    /// An implicit quantum yield does not transfer source-local ownership.
    /// Retained until a source suspension or terminal cleanup.
    pub(crate) worker_affinity: Option<crate::worker_affinity::WorkerAffinity<'static>>,
    /// Cancellation cleanup entry running the frame's pending defers, or
    /// `None` when the suspending function has no defer sites.
    pub cancel: Option<RuntimeCancelFn>,
    /// Cancellation may call synchronous helpers requiring a native stack.
    pub(crate) native_cancel_cleanup: bool,
    /// Frames parked on this task's same-task nested stacks whose own
    /// cleanup needs a native stack. Cancellation unwinds them, so it takes
    /// the native-stack path while this is non-zero.
    pub(crate) nested_native_cleanups: u32,
    /// Heap async frame passed to `poll`. Kept alive via a GC runtime root while
    /// the task is pending; `null` for placeholders.
    pub frame: *mut c_void,
    /// Whether `frame` still owns the runtime root installed at spawn. Completed
    /// frames stay rooted until the outer scheduler drive ends so an awaiter on
    /// another worker can copy the result before a concurrent collection.
    pub frame_rooted: bool,
    /// When `Some`, this (parked) task should be woken once the instant passes —
    /// set by `willow_sched_sleep` from a poll fn before it returns Pending, and
    /// honored by the timer-aware run loop.
    pub wake_deadline: Option<std::time::Instant>,
    /// `yield()` requested a cooperative requeue while the task was still
    /// Running. The scheduler publishes that requeue only after the poll returns
    /// Pending, avoiding a second worker polling the same frame concurrently.
    pub yield_requested: bool,
    /// How often the scheduler handed this unpinned task back to the shared
    /// queue to start it on an idle worker.
    pub(crate) spread_hops: u16,
    /// Set by the first claim for a poll. Only a task that never ran may
    /// spread: a later Ready claim resumes an unpinned task that thieves can
    /// already take.
    pub(crate) started: bool,
    /// Set by the first netpoll registration; its terminal cleanup must purge.
    pub(crate) netpoll_registered: bool,
    /// Wait relationships, allocated on the first registration and released
    /// with the last. Private so every mutation goes through the
    /// accessors that maintain that invariant.
    wait: Option<Box<TaskOtherWaitLinks>>,
    /// Debug name and spawn site, allocated on the first tag.
    debug: Option<Box<TaskDebugInfo>>,
}

// SAFETY: `RuntimeTask` is only moved between worker threads inside the global
// scheduler mutex. Its raw frame pointer refers to a GC-managed async frame that
// is kept alive by a runtime root while the task is pending/running; generated
// code may move a task between workers only after the Send/Sync checks. Local
// task records contain identities/roots only; their frame callbacks and native
// captures are accessed exclusively by the worker named by the persistent lease.
unsafe impl Send for RuntimeTask {}

impl RuntimeTask {
    pub fn new(id: RuntimeTaskId) -> Self {
        Self {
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
            native_stack: None,
            id,
            state: SharedTaskState(Arc::new(crate::panic_context::PanicContext::new(id))),
            poll: None,
            cooperative_poll: false,
            worker_affinity: None,
            cancel: None,
            native_cancel_cleanup: true,
            nested_native_cleanups: 0,
            frame: std::ptr::null_mut(),
            frame_rooted: false,
            wake_deadline: None,
            yield_requested: false,
            spread_hops: 0,
            started: false,
            netpoll_registered: false,
            wait: None,
            debug: None,
        }
    }

    pub(crate) fn panic_context(&self) -> Arc<crate::panic_context::PanicContext> {
        Arc::clone(&self.state.0)
    }

    pub(crate) fn publish_drive_completion(&self) {
        self.state.0.publish_task_completion();
    }

    /// The only worker that may poll this task: a suspended native stack or a
    /// preemption lease binds it to one thread. The stack is the hard binding.
    pub(crate) fn required_worker(&self) -> Option<usize> {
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
        if let Some(owner) = self
            .native_stack
            .as_ref()
            .map(|stack| stack.required_worker())
        {
            return Some(owner);
        }
        self.worker_affinity
            .as_ref()
            .map(|affinity| affinity.worker())
    }

    // ── Lazy wait relationships ──────────────────────────────
    //
    // Every mutator goes through `wait_mut` (which allocates on demand) and
    // ends with `release_wait_if_vacant` (which frees again), so a task that
    // parks and resumes returns to the inline-only footprint. Readers never
    // allocate: a task with no `wait` box has no relationships by definition.

    fn wait_mut(&mut self) -> &mut TaskOtherWaitLinks {
        self.wait.get_or_insert_with(Box::default)
    }

    fn release_wait_if_vacant(&mut self) {
        if self.wait.as_ref().is_some_and(|wait| wait.is_vacant()) {
            self.wait = None;
        }
    }

    pub(crate) fn local_worker(&self) -> Option<usize> {
        self.worker_affinity
            .as_ref()
            .filter(|lease| lease.is_local_task())
            .map(|lease| lease.worker())
    }

    pub(crate) fn local_scope(&self) -> Option<&Arc<crate::scheduler::local_executor::Scope>> {
        self.wait.as_ref()?.local_scopes.last()
    }

    pub(crate) fn push_local_scope(&mut self, scope: Arc<crate::scheduler::local_executor::Scope>) {
        self.wait_mut().local_scopes.push(scope);
    }

    pub(crate) fn pop_local_scope(
        &mut self,
    ) -> Option<Arc<crate::scheduler::local_executor::Scope>> {
        let scope = self.wait.as_mut()?.local_scopes.pop();
        self.release_wait_if_vacant();
        scope
    }

    pub(crate) fn register_completion(
        &mut self,
        registration: crate::cancellation::CompletionRegistration,
    ) {
        self.wait_mut().completions.push(registration);
    }

    // Called only after terminal publication and outside the task shard.
    pub(crate) fn publish_completions(&mut self) {
        if let Some(wait) = self.wait.as_mut() {
            for registration in wait.completions.drain(..) {
                registration.publish();
            }
        }
        self.release_wait_if_vacant();
    }

    /// Register `waiter` as parked on this task's completion. Returns whether
    /// the relationship is new; a duplicate registration is ignored and leaves
    /// `waiter` at its existing FIFO position, so it neither creates a second
    /// wake nor loses its place. Only an explicit `remove_waiter` followed by a
    /// fresh `register_waiter` moves a waiter to the tail.
    pub fn register_waiter(&mut self, waiter: RuntimeTaskId) -> bool {
        self.wait_mut().waiters.register(waiter)
    }

    /// Drop `waiter`'s registration. Returns whether one was live.
    pub fn remove_waiter(&mut self, waiter: RuntimeTaskId) -> bool {
        let removed = match self.wait.as_mut() {
            Some(wait) => wait.waiters.remove(waiter),
            None => false,
        };
        self.release_wait_if_vacant();
        removed
    }

    /// Take every live waiter in registration order, leaving none behind.
    pub fn take_waiters(&mut self) -> Vec<RuntimeTaskId> {
        let waiters = match self.wait.as_mut() {
            Some(wait) => wait.waiters.drain_all(),
            None => Vec::new(),
        };
        self.release_wait_if_vacant();
        waiters
    }

    /// Live waiters in registration order, without consuming them.
    pub fn live_waiters(&self) -> Vec<RuntimeTaskId> {
        match self.wait.as_ref() {
            Some(wait) => wait.waiters.live(),
            None => Vec::new(),
        }
    }

    pub fn waiter_count(&self) -> usize {
        self.wait.as_ref().map_or(0, |wait| wait.waiters.len())
    }

    pub fn has_waiters(&self) -> bool {
        self.waiter_count() > 0
    }

    /// Queue slots including tombstones — the tombstone-growth assertion.
    pub fn queued_waiter_entries(&self) -> usize {
        self.wait
            .as_ref()
            .map_or(0, |wait| wait.waiters.queued_entries())
    }

    /// First live waiter, for panic diagnostics only; may scan tombstones.
    pub fn first_live_waiter(&self) -> Option<RuntimeTaskId> {
        self.wait
            .as_ref()
            .and_then(|wait| wait.waiters.first_live())
    }

    /// Record that this task is registered on `awaitee`'s waiter list.
    pub fn add_awaiting(&mut self, awaitee: RuntimeTaskId) -> bool {
        self.wait_mut().awaiting.insert(awaitee)
    }

    pub fn remove_awaiting(&mut self, awaitee: RuntimeTaskId) -> bool {
        let removed = match self.wait.as_mut() {
            Some(wait) => wait.awaiting.remove(&awaitee),
            None => false,
        };
        self.release_wait_if_vacant();
        removed
    }

    /// Take every awaitee this task is registered on, leaving none behind. The
    /// order is unspecified: nothing depends on the order awaitees are visited.
    pub fn take_awaiting(&mut self) -> Vec<RuntimeTaskId> {
        let awaiting = match self.wait.as_mut() {
            Some(wait) => wait.awaiting.drain().collect(),
            None => Vec::new(),
        };
        self.release_wait_if_vacant();
        awaiting
    }

    pub fn is_awaiting(&self, awaitee: RuntimeTaskId) -> bool {
        self.wait
            .as_ref()
            .is_some_and(|wait| wait.awaiting.contains(&awaitee))
    }

    /// Diagnostic traversal only; borrows registrations without consuming them.
    pub(crate) fn awaiting_ids(&self) -> impl Iterator<Item = RuntimeTaskId> + '_ {
        self.wait
            .iter()
            .flat_map(|wait| wait.awaiting.iter().copied())
    }

    pub fn awaiting_count(&self) -> usize {
        self.wait.as_ref().map_or(0, |wait| wait.awaiting.len())
    }

    pub(crate) fn install_channel_ownership(&mut self, token: ChannelOwnershipToken) -> bool {
        self.state.0.install_channel_token(token, None)
    }

    pub(crate) fn clear_channel_ownership(&mut self, token: ChannelOwnershipToken) -> bool {
        self.state.0.clear_channel_token(token)
    }

    pub(crate) fn take_wait_channels(&mut self) -> Vec<ChannelOwnershipToken> {
        self.state.0.take_channel_tokens()
    }

    pub(crate) fn has_multiple_channel_waits(&self) -> bool {
        self.state.0.has_multiple_channels()
    }

    pub(crate) fn wait_channels(&self) -> Vec<ChannelOwnershipToken> {
        self.state.0.channel_ownership().wait_channels().to_vec()
    }

    // ── Lock wait link ─────────────────────────────────────
    //
    // Every mutator here runs with the owning lock's state locked (registration
    // and handoff) or with nothing else locked at all (cancellation): the fixed
    // `LockState -> TaskShard` order lives in the callers, in `lock_wait.rs`.

    /// Publish this task's registration on a lock. Returns `false` if one is
    /// already installed — a task waits on at most one lock, so a second
    /// registration means the caller raced with a live one and must not
    /// overwrite it.
    pub(crate) fn install_lock_wait(&mut self, link: LockWaitLink) -> bool {
        let wait = self.wait_mut();
        if wait.lock_wait.is_some() {
            return false;
        }
        wait.lock_wait = Some(link);
        true
    }

    /// Move this task's registration `Waiting -> HandoffOwned`, but only for
    /// exactly the generation the lock is handing off. A mismatch means the
    /// registration was cancelled and re-made underneath the handoff, so the
    /// candidate is stale and the lock must skip it.
    pub(crate) fn promote_lock_wait(&mut self, lock_id: LockId, token: RegistrationToken) -> bool {
        let Some(link) = self.wait.as_mut().and_then(|wait| wait.lock_wait.as_mut()) else {
            return false;
        };
        if link.lock_id != lock_id || link.token != token || link.phase != LockWaitPhase::Waiting {
            return false;
        }
        link.phase = LockWaitPhase::HandoffOwned;
        true
    }

    /// Take the registration, leaving the task with none.
    pub(crate) fn take_lock_wait(&mut self) -> Option<LockWaitLink> {
        let link = self.wait.as_mut().and_then(|wait| wait.lock_wait.take());
        self.release_wait_if_vacant();
        link
    }

    /// Take the registration only if it is exactly this generation in
    /// `HandoffOwned` — the resumed frame consuming its reserved ownership.
    pub(crate) fn take_lock_handoff(
        &mut self,
        lock_id: LockId,
        token: RegistrationToken,
    ) -> Option<LockWaitLink> {
        let matches = self.lock_wait().is_some_and(|link| {
            link.lock_id == lock_id
                && link.token == token
                && link.phase == LockWaitPhase::HandoffOwned
        });
        if !matches {
            return None;
        }
        self.take_lock_wait()
    }

    pub(crate) fn lock_wait(&self) -> Option<LockWaitLink> {
        self.wait.as_ref().and_then(|wait| wait.lock_wait)
    }

    /// Whether this task currently owns a wait-relationship allocation. Used by
    /// the footprint measurements and the plateau tests.
    pub fn owns_wait_links(&self) -> bool {
        self.wait.is_some() || self.state.0.channel_ownership().channels.is_some()
    }

    #[cfg(test)]
    pub(crate) fn wait_metadata_bytes(&self) -> usize {
        usize::from(self.wait.is_some()) * std::mem::size_of::<TaskOtherWaitLinks>()
            + usize::from(self.state.0.channel_ownership().channels.is_some())
                * std::mem::size_of::<TaskWaitLinks>()
    }

    // ── Lazy debug metadata ──────────────────────────────────

    pub fn name(&self) -> Option<&str> {
        self.debug.as_ref().and_then(|debug| debug.name.as_deref())
    }

    pub(crate) fn static_name(&self) -> Option<&'static str> {
        match self.debug.as_ref()?.name.as_ref()? {
            std::borrow::Cow::Borrowed(name) => Some(name),
            std::borrow::Cow::Owned(_) => None,
        }
    }

    pub fn set_name(&mut self, name: impl Into<std::borrow::Cow<'static, str>>) {
        self.debug.get_or_insert_with(Box::default).name = Some(name.into());
    }

    pub(crate) fn execution_site(&self) -> Option<crate::stack_trace::ExecutionSite> {
        self.state.0.execution_site()
    }

    pub(crate) fn set_execution_site(&mut self, site: crate::stack_trace::ExecutionSite) {
        self.state.0.set_execution_site(site);
    }

    pub fn spawn_site(&self) -> Option<(&str, u32)> {
        self.debug
            .as_ref()
            .and_then(|debug| debug.spawn_site.as_deref())
            .map(|(file, line)| (file.as_str(), *line))
    }

    pub fn set_spawn_site(&mut self, file: String, line: u32) {
        let slot = &mut self.debug.get_or_insert_with(Box::default).spawn_site;
        match slot {
            Some(previous) => **previous = (file, line),
            None => *slot = Some(Box::new((file, line))),
        }
    }

    /// Whether this task currently owns a debug-metadata allocation.
    pub fn owns_debug_info(&self) -> bool {
        self.debug.is_some()
    }

    /// Stable address passed to the worker's quantum lifecycle while polling.
    pub fn preempt_flag_ptr(&self) -> *const c_void {
        (self.state.0.preempt_flag() as *const AtomicBool).cast()
    }

    /// The live state of this record, or `None` once it is terminal.
    ///
    /// Terminal is not representable: the lifecycle collapses Completed,
    /// Panicked and Cancelled into one bit pattern and the outcome lives on the
    /// frame, not here. A terminal record is short-lived but *is* observable —
    /// the scheduler publishes Terminal under the task's shard, releases it, and
    /// re-takes the shard to reap the record — so callers must handle `None`
    /// rather than assume they can only ever see a live task.
    pub fn runtime_state(&self) -> Option<RuntimeTaskState> {
        match self.state.lifecycle() {
            TaskLifecycle::Ready => Some(RuntimeTaskState::Ready),
            TaskLifecycle::Running => Some(RuntimeTaskState::Running),
            TaskLifecycle::Parked => Some(RuntimeTaskState::Parked),
            TaskLifecycle::BlockedSyscall => Some(RuntimeTaskState::BlockedSyscall),
            TaskLifecycle::Cancelling => Some(RuntimeTaskState::Cancelling),
            TaskLifecycle::Terminal => None,
        }
    }

    pub fn claim_for_poll(&self) -> ClaimOutcome {
        self.state.claim_for_poll()
    }

    pub fn park_after_poll(&self) -> BoundaryOutcome {
        self.state.park_after_poll()
    }

    pub fn wake(&self) -> WakeOutcome {
        self.state.wake()
    }
}

// A task owns no GC roots of its own. Its one reachable
// GC-managed value is the async `frame`, which is kept alive through the
// runtime root registry (`willow_gc_add_runtime_root`) while `frame_rooted` is
// set — not through a per-task root set. The former `RuntimeTask::roots` field
// and its `GcTrace` impl were never populated by the runtime or by generated
// code, so they cost 24 bytes per task while suggesting a tracing path that
// collection never took.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_cannot_be_cloned() {
        // Type inference is ambiguous if RuntimeTask ever implements Clone.
        trait AmbiguousIfClone<A> {
            fn check() {}
        }
        impl<T> AmbiguousIfClone<()> for T {}
        struct ImplementsClone;
        impl<T: Clone> AmbiguousIfClone<ImplementsClone> for T {}
        let _ = <RuntimeTask as AmbiguousIfClone<_>>::check;
    }

    #[test]
    fn task_state_transitions_are_explicit() {
        let task = RuntimeTask::new(7);
        assert!(task.state.claim_queue_slot());
        assert_eq!(task.claim_for_poll(), ClaimOutcome::Poll);
        assert_eq!(task.park_after_poll(), BoundaryOutcome::Suspended);
        assert_eq!(task.runtime_state(), Some(RuntimeTaskState::Parked));
        assert_eq!(task.wake(), WakeOutcome::Enqueue);
        assert_eq!(task.runtime_state(), Some(RuntimeTaskState::Ready));
        assert_eq!(task.claim_for_poll(), ClaimOutcome::Poll);
        assert!(task.state.finish_terminal());
        assert_eq!(task.state.lifecycle(), TaskLifecycle::Terminal);
        assert_eq!(task.runtime_state(), None, "terminal is not representable");
    }

    #[test]
    fn distinct_tasks_own_independent_preempt_flags() {
        let task = RuntimeTask::new(1);
        let other = RuntimeTask::new(2);
        assert_ne!(task.preempt_flag_ptr(), other.preempt_flag_ptr());

        // SAFETY: The live task owns this address-stable AtomicBool through the operation.
        unsafe { crate::preempt::willow_preempt_request(task.preempt_flag_ptr()) };
        assert_eq!(
            // SAFETY: The live task owns this address-stable AtomicBool through the
            // operation.
            unsafe { crate::preempt::willow_preempt_requested(task.preempt_flag_ptr()) },
            1
        );
        assert_eq!(
            // SAFETY: The live task owns this address-stable AtomicBool through the
            // operation.
            unsafe { crate::preempt::willow_preempt_requested(other.preempt_flag_ptr()) },
            0
        );
    }
}

/// Footprint and lazy-metadata tests for compact task metadata.
///
/// Test perspectives (F1–F25):
///
/// ```text
/// F1  a fresh task allocates neither the wait box nor the debug box
/// F2  the inline RuntimeTask stays at or below its recorded budget
/// F3  registering a waiter allocates the wait box once, not per waiter
/// F4  removing the last waiter releases the wait box again
/// F5  removing one of several waiters keeps the box
/// F6  the reverse `awaiting` relation allocates and releases the same way
/// F7  a channel reverse reference allocates and releases the same way
/// F8  mixed relationships release only when the LAST one goes away
/// F9  waiter tombstones keep the box alive only while a live member remains
/// F10 debug tagging is independent: a named task owns no wait box
/// F11 waiting is independent: a waiting task owns no debug box
/// F12 name and spawn site share one debug box
/// F13 re-tagging a name does not allocate a second box
/// F14 readers on an untagged/unwaiting task allocate nothing
/// F15 duplicate waiter registration reports "not new" and keeps one relation
/// F16 re-registration after removal moves the waiter to the FIFO tail
/// F17 taking waiters drains and releases in one step
/// F18 taking awaitees drains and releases in one step
/// F19 taking channel waits drains and releases in one step
/// F20 duplicate channel registration is deduplicated
/// F22 10,000 park/resume cycles return to the ready-task footprint
/// F23 a one/two-channel wait reserves exactly two tokens; a third grows
/// F24 the preempt flag keeps its address when the task record moves
/// F25 a prepared spare lets a channel wait install without allocating
/// ```
#[cfg(test)]
mod footprint {
    fn channel_token(channel: usize) -> super::ChannelOwnershipToken {
        super::ChannelOwnershipToken {
            channel,
            role: super::ChannelRole::RecvWait,
            generation: 1,
        }
    }

    use super::*;

    /// Inline size budget for one scheduler task slot. Before compact task metadata the
    /// struct was 264 bytes: a dead `GcRootSet` (24), a dead `spawned_from`
    /// (24) and a dead `stack_trace` (24), plus 72 bytes of wait relationships
    /// and 56 bytes of debug metadata carried by every task whether or not it
    /// waited or was tagged. Both cold groups are now lazily boxed.
    const INLINE_BUDGET: usize = 128;

    #[test]
    fn f01_f02_fresh_task_is_inline_only_and_within_budget() {
        let task = RuntimeTask::new(1);
        assert!(!task.owns_wait_links(), "F1: no wait box before waiting");
        assert!(!task.owns_debug_info(), "F1: no debug box before tagging");
        let inline = std::mem::size_of::<RuntimeTask>();
        assert!(
            inline <= INLINE_BUDGET,
            "F2: RuntimeTask grew to {inline} bytes, over the {INLINE_BUDGET}-byte budget"
        );
    }

    #[test]
    fn f03_f04_waiters_allocate_once_and_release_with_the_last_one() {
        let mut task = RuntimeTask::new(1);
        assert!(task.register_waiter(10), "F3: first registration is new");
        assert!(task.owns_wait_links());
        task.register_waiter(11);
        task.register_waiter(12);
        assert_eq!(task.waiter_count(), 3, "F3: one box holds every waiter");

        assert!(task.remove_waiter(10));
        assert!(task.remove_waiter(11));
        assert!(task.owns_wait_links(), "F5: a live waiter keeps the box");
        assert!(task.remove_waiter(12));
        assert!(
            !task.owns_wait_links(),
            "F4: the last removal frees the box"
        );
    }

    #[test]
    fn f06_awaiting_allocates_and_releases() {
        let mut task = RuntimeTask::new(1);
        assert!(task.add_awaiting(7));
        assert!(task.owns_wait_links());
        assert!(task.is_awaiting(7));
        assert_eq!(task.awaiting_count(), 1);
        assert!(task.remove_awaiting(7));
        assert!(!task.owns_wait_links());
        assert!(!task.is_awaiting(7));
    }

    #[test]
    fn f07_channel_waits_allocate_and_release() {
        let mut task = RuntimeTask::new(1);
        assert!(task.install_channel_ownership(channel_token(0x1000)));
        assert!(task.owns_wait_links());
        assert_eq!(task.wait_channels(), &[channel_token(0x1000)]);
        task.clear_channel_ownership(channel_token(0x1000));
        assert!(!task.owns_wait_links());
        assert!(task.wait_channels().is_empty());
    }

    #[test]
    fn ping_pong_wait_boxes_are_reused_without_retaining_task_ownership() {
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
        let mut task = RuntimeTask::new(1);
        let token = channel_token(0x1000);
        prepare_channel_wait_links();
        assert!(task.install_channel_ownership(token));
        // Prepare while a live task owns a box, exactly as recv_ready does.
        prepare_channel_wait_links();
        task.clear_channel_ownership(token);
        let addresses = SPARE_WAIT_LINKS.with(|spare| {
            spare
                .borrow()
                .iter()
                .map(|slot| slot.as_deref().unwrap() as *const TaskWaitLinks as usize)
                .collect::<Vec<_>>()
        });
        assert_ne!(addresses[0], addresses[1]);
        for rounds in [1_000, 10_000, 100_000, 1_000_000] {
            for _ in 0..rounds {
                prepare_channel_wait_links();
                assert!(task.install_channel_ownership(token));
                let address = task
                    .state
                    .0
                    .channel_ownership()
                    .channels
                    .as_deref()
                    .unwrap() as *const TaskWaitLinks as usize;
                assert!(addresses.contains(&address));
                prepare_channel_wait_links();
                assert!(task.clear_channel_ownership(token));
                assert!(!task.owns_wait_links());
            }
            SPARE_WAIT_LINKS.with(|spare| {
                let spare = spare.borrow();
                assert!(spare.iter().all(Option::is_some));
                for links in spare.iter().flatten() {
                    assert!(links.is_vacant());
                    assert_eq!(links.wait_channels.capacity(), 2);
                    assert!(addresses.contains(&(&**links as *const TaskWaitLinks as usize)));
                }
            });
        }
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
    }

    #[test]
    fn four_case_select_reuses_wait_storage_at_increasing_message_counts() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;

        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
        let mut task = RuntimeTask::new(1);
        let round = |task: &mut RuntimeTask| {
            for channel in 1..=4 {
                prepare_channel_wait_links();
                assert!(task.install_channel_ownership(channel_token(channel)));
            }
            for channel in 1..=4 {
                assert!(task.clear_channel_ownership(channel_token(channel)));
            }
            assert!(!task.owns_wait_links());
        };
        round(&mut task);
        round(&mut task); // Warm both bounded worker-local spare boxes.
        for messages in [1_000, 10_000, 100_000, 1_000_000] {
            CHANNEL_OWNERSHIP_SCANS.with(|count| count.set(0));
            let before = counter::thread_allocations();
            for _ in 0..messages {
                round(&mut task);
            }
            let allocations = counter::thread_allocations() - before;
            let scans = CHANNEL_OWNERSHIP_SCANS.with(|count| count.get());
            assert_eq!(allocations, 0);
            assert_eq!(scans, 12 * messages);
            println!(
                "select messages={messages} cases=4 allocations={allocations} ownership_scans={scans}"
            );
        }
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
    }

    #[test]
    fn ping_pong_cache_rejects_large_or_non_channel_wait_storage() {
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
        let mut large = Box::<TaskWaitLinks>::default();
        large.wait_channels.reserve_exact(1024);
        recycle_wait_links(large);
        let mut awaiter = RuntimeTask::new(1);
        for id in 1..=1024 {
            awaiter.add_awaiting(id);
        }
        assert_eq!(awaiter.take_awaiting().len(), 1024);
        assert!(!awaiter.owns_wait_links());
        let mut fanout = RuntimeTask::new(2);
        fanout.register_waiter(1);
        fanout.remove_waiter(1);
        assert!(!fanout.owns_wait_links());
        SPARE_WAIT_LINKS.with(|spare| assert!(spare.borrow().iter().all(Option::is_none)));
        for _ in 0..1000 {
            recycle_wait_links(Box::default());
        }
        SPARE_WAIT_LINKS.with(|spare| {
            assert_eq!(spare.borrow().iter().flatten().count(), 2);
            *spare.borrow_mut() = [None, None];
        });
    }

    #[test]
    fn f23_small_channel_wait_reserves_exactly_two_tokens() {
        let mut task = RuntimeTask::new(1);
        assert!(task.install_channel_ownership(channel_token(0x1000)));
        let capacity = |task: &RuntimeTask| {
            task.state
                .0
                .channel_ownership()
                .channels
                .as_ref()
                .unwrap()
                .wait_channels
                .capacity()
        };
        assert_eq!(capacity(&task), 2, "F23: idle parked tasks own two slots");
        assert!(task.install_channel_ownership(channel_token(0x2000)));
        assert_eq!(capacity(&task), 2, "F23: a second channel fits in place");
        assert!(task.install_channel_ownership(channel_token(0x3000)));
        assert_eq!(
            task.wait_channels(),
            &[
                channel_token(0x1000),
                channel_token(0x2000),
                channel_token(0x3000)
            ],
            "F23: a wider select still grows past two tokens"
        );
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
        assert_eq!(task.take_wait_channels().len(), 3);
        assert!(task.install_channel_ownership(channel_token(0x4000)));
        assert_eq!(
            capacity(&task),
            2,
            "a drained snapshot also reuses exactly two slots"
        );
    }

    #[test]
    fn f24_preempt_flag_address_survives_task_record_moves() {
        let task = RuntimeTask::new(1);
        let flag = task.preempt_flag_ptr();
        let mut table = std::collections::HashMap::new();
        table.insert(1, task);
        for id in 2..1_000 {
            table.insert(id, RuntimeTask::new(id));
        }
        assert_eq!(table[&1].preempt_flag_ptr(), flag, "F24: rehash keeps it");
        // SAFETY: The live task owns this address-stable AtomicBool through the operation.
        unsafe { crate::preempt::willow_preempt_request(flag) };
        assert_eq!(
            // SAFETY: The live task owns this address-stable AtomicBool through the
            // operation.
            unsafe { crate::preempt::willow_preempt_requested(table[&1].preempt_flag_ptr()) },
            1
        );
    }

    /// Lock the task's context once. macOS initializes its native mutex on
    /// first lock: lock storage, not a per-wait cost.
    fn warm_context_lock(task: &RuntimeTask) {
        drop(task.state.0.channel_ownership());
    }

    #[test]
    fn f25_prepared_spare_installs_a_channel_wait_without_allocating() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;

        // Warm the per-thread lazies first (see the allocation budget test):
        // whichever test touches them first otherwise pays their one-time cost.
        let mut warm = RuntimeTask::new(0);
        assert!(warm.install_channel_ownership(channel_token(1)));
        assert!(warm.install_channel_ownership(channel_token(2)));
        drop(warm);
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
        super::prepare_channel_wait_links();
        let allocs_before = counter::thread_allocations();
        super::prepare_channel_wait_links();
        assert_eq!(
            counter::thread_allocations(),
            allocs_before,
            "F25: an existing spare is kept, not replaced"
        );
        let mut task = RuntimeTask::new(1);
        warm_context_lock(&task);
        let allocs_before = counter::thread_allocations();
        assert!(task.install_channel_ownership(channel_token(0x1000)));
        assert!(task.install_channel_ownership(channel_token(0x2000)));
        assert_eq!(
            counter::thread_allocations(),
            allocs_before,
            "F25: the critical section reuses the spare box and token slots"
        );
        assert_eq!(
            task.state
                .0
                .channel_ownership()
                .channels
                .as_ref()
                .unwrap()
                .wait_channels
                .capacity(),
            2
        );
        // The spare is consumed: the next task without one allocates in place.
        let mut other = RuntimeTask::new(2);
        warm_context_lock(&other);
        let allocs_before = counter::thread_allocations();
        assert!(other.install_channel_ownership(channel_token(0x1000)));
        assert_eq!(counter::thread_allocations() - allocs_before, 2);
        assert!(task.clear_channel_ownership(channel_token(0x1000)));
        assert!(task.clear_channel_ownership(channel_token(0x2000)));
        assert!(!task.owns_wait_links(), "F25: a drained spare is released");
    }

    #[test]
    fn f08_mixed_relationships_release_only_with_the_last_one() {
        let mut task = RuntimeTask::new(1);
        task.register_waiter(2);
        task.add_awaiting(3);
        task.install_channel_ownership(channel_token(0x2000));

        task.remove_waiter(2);
        assert!(task.owns_wait_links());
        task.remove_awaiting(3);
        assert!(task.owns_wait_links());
        assert!(
            task.wait.is_none(),
            "drained dependencies release independently"
        );
        assert!(task.state.0.channel_ownership().channels.is_some());
        task.clear_channel_ownership(channel_token(0x2000));
        assert!(!task.owns_wait_links(), "F8: released only after the last");
    }

    #[test]
    fn channel_wait_metadata_is_compact_at_increasing_task_counts() {
        for count in [1, 64, 1024, 4096] {
            let mut tasks: Vec<_> = (1..=count).map(RuntimeTask::new).collect();
            for task in &mut tasks {
                task.install_channel_ownership(channel_token(0x2000));
                assert!(task.wait.is_none());
            }
            let bytes: usize = tasks.iter().map(RuntimeTask::wait_metadata_bytes).sum();
            assert_eq!(bytes, 32 * count as usize);
            for task in &mut tasks {
                assert!(task.clear_channel_ownership(channel_token(0x2000)));
                assert_eq!(task.wait_metadata_bytes(), 0);
            }
            println!("channel tasks={count} metadata_bytes={bytes} retired_bytes=0");
        }
    }

    #[test]
    fn f09_tombstones_alone_do_not_keep_the_box_alive() {
        let mut task = RuntimeTask::new(1);
        task.register_waiter(2);
        task.register_waiter(3);
        task.remove_waiter(2);
        assert!(task.owns_wait_links(), "a live member remains");
        task.remove_waiter(3);
        assert!(
            !task.owns_wait_links(),
            "F9: tombstoned entries must not pin the allocation"
        );
    }

    #[test]
    fn f10_f11_wait_and_debug_data_are_independently_lazy() {
        let mut named = RuntimeTask::new(1);
        named.set_name("worker".to_string());
        assert!(named.owns_debug_info());
        assert!(std::mem::size_of::<TaskDebugInfo>() <= 40);
        let metadata = named.debug.as_ref().unwrap();
        assert!(metadata.spawn_site.is_none());
        assert!(named.execution_site().is_none());
        assert!(
            !named.owns_wait_links(),
            "F10: naming allocates no wait box"
        );

        let mut waiting = RuntimeTask::new(2);
        waiting.register_waiter(9);
        assert!(waiting.owns_wait_links());
        assert!(
            !waiting.owns_debug_info(),
            "F11: waiting allocates no debug box"
        );
    }

    #[test]
    fn f12_f13_name_and_spawn_site_share_one_debug_box() {
        let mut task = RuntimeTask::new(1);
        task.set_name("first".to_string());
        task.set_spawn_site("src/main.wi".to_string(), 12);
        assert_eq!(task.name(), Some("first"));
        assert_eq!(task.spawn_site(), Some(("src/main.wi", 12)));

        task.set_name("second".to_string());
        assert_eq!(task.name(), Some("second"), "F13: retag overwrites");
        assert_eq!(
            task.spawn_site(),
            Some(("src/main.wi", 12)),
            "F12: retagging the name keeps the spawn site"
        );
    }

    #[test]
    fn f14_readers_on_a_bare_task_allocate_nothing() {
        let task = RuntimeTask::new(1);
        assert_eq!(task.waiter_count(), 0);
        assert!(!task.has_waiters());
        assert_eq!(task.queued_waiter_entries(), 0);
        assert_eq!(task.first_live_waiter(), None);
        assert!(task.live_waiters().is_empty());
        assert_eq!(task.awaiting_count(), 0);
        assert!(!task.is_awaiting(1));
        assert!(task.wait_channels().is_empty());
        assert_eq!(task.name(), None);
        assert_eq!(task.spawn_site(), None);
        assert!(!task.owns_wait_links(), "F14: reads must not allocate");
        assert!(!task.owns_debug_info(), "F14: reads must not allocate");
    }

    #[test]
    fn f15_f16_duplicate_registration_keeps_one_relation_in_place() {
        let mut task = RuntimeTask::new(1);
        task.register_waiter(10);
        task.register_waiter(11);
        assert!(
            !task.register_waiter(10),
            "F15: a duplicate is not a new relation"
        );
        assert_eq!(task.waiter_count(), 2);
        assert_eq!(
            task.live_waiters(),
            vec![10, 11],
            "F15: a duplicate must not reorder an existing registration"
        );

        // Unregistering first is what moves a waiter: the new registration
        // takes a fresh ticket at the tail rather than reviving the old slot.
        task.remove_waiter(10);
        task.register_waiter(10);
        assert_eq!(
            task.live_waiters(),
            vec![11, 10],
            "F16: re-registration appends at the FIFO tail"
        );
    }

    #[test]
    fn f17_f18_f19_taking_relationships_drains_and_releases() {
        let mut task = RuntimeTask::new(1);
        task.register_waiter(2);
        task.register_waiter(3);
        assert_eq!(task.take_waiters(), vec![2, 3], "F17");
        assert!(!task.owns_wait_links());

        task.add_awaiting(4);
        let mut awaiting = task.take_awaiting();
        awaiting.sort_unstable();
        assert_eq!(awaiting, vec![4], "F18");
        assert!(!task.owns_wait_links());

        task.install_channel_ownership(channel_token(0x30));
        assert_eq!(task.take_wait_channels(), vec![channel_token(0x30)], "F19");
        assert!(!task.owns_wait_links());
    }

    #[test]
    fn f20_duplicate_channel_registration_is_deduplicated() {
        let mut task = RuntimeTask::new(1);
        assert!(task.install_channel_ownership(channel_token(0x40)));
        assert!(
            task.install_channel_ownership(channel_token(0x40)),
            "F20: idempotent publication"
        );
        assert_eq!(task.wait_channels(), &[channel_token(0x40)]);
    }

    #[test]
    fn channel_ownership_rejects_stale_generations_and_preserves_other_roles() {
        let mut task = RuntimeTask::new(1);
        let wait = channel_token(0x40);
        let newer = ChannelOwnershipToken {
            generation: 2,
            ..wait
        };
        let claim = ChannelOwnershipToken {
            role: ChannelRole::RecvClaim,
            ..wait
        };
        let send = ChannelOwnershipToken {
            role: ChannelRole::SendWait,
            ..wait
        };
        let handoff = ChannelOwnershipToken {
            role: ChannelRole::SendHandoff,
            ..wait
        };
        assert!(task.install_channel_ownership(wait));
        assert!(!task.install_channel_ownership(newer));
        assert!(task.install_channel_ownership(send));
        assert!(!task.clear_channel_ownership(newer));
        assert!(task.clear_channel_ownership(wait));
        assert!(task.install_channel_ownership(newer));
        assert!(!task.clear_channel_ownership(wait));
        assert!(task.wait_channels().contains(&send));
        assert!(task.install_channel_ownership(claim));
        assert!(task.install_channel_ownership(handoff));
        assert!(task.clear_channel_ownership(newer));
        assert!(task.clear_channel_ownership(claim));
        assert!(task.owns_wait_links());
        assert!(task.clear_channel_ownership(send));
        assert!(task.clear_channel_ownership(handoff));
        assert!(!task.owns_wait_links());
    }

    #[test]
    fn channel_ownership_small_wait_allocation_budget() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;

        // Warm the per-thread lazies once: the spare-links thread-local's
        // destructor registration and the observation counters first touched
        // by the second token's scan. Neither is a per-wait cost.
        let mut warm = RuntimeTask::new(0);
        assert!(warm.install_channel_ownership(channel_token(1)));
        assert!(warm.install_channel_ownership(channel_token(2)));
        drop(warm);
        SPARE_WAIT_LINKS.with(|spare| *spare.borrow_mut() = [None, None]);
        for channels in [1, 2] {
            for tasks in [1, 64, 1024] {
                let mut owners: Vec<_> = (0..tasks).map(RuntimeTask::new).collect();
                owners.iter().for_each(warm_context_lock);
                let bytes_before = counter::thread_bytes();
                let allocs_before = counter::thread_allocations();
                for task in &mut owners {
                    for channel in 1..=channels {
                        assert!(task.install_channel_ownership(channel_token(channel)));
                    }
                }
                let bytes = counter::thread_bytes() - bytes_before;
                let allocs = counter::thread_allocations() - allocs_before;
                println!("tasks={tasks} channels={channels} bytes={bytes} allocations={allocs}");
                // Only the wait-links box and token vector: no hash table.
                assert_eq!(allocs, 2 * tasks as usize);
            }
        }
    }

    #[test]
    fn channel_ownership_index_promotion_and_drain() {
        let mut task = RuntimeTask::new(1);
        task.add_awaiting(2);
        for channel in 1..=SMALL_CHANNEL_WAIT + 1 {
            assert!(task.install_channel_ownership(channel_token(channel)));
            assert_eq!(
                task.state
                    .0
                    .channel_ownership()
                    .channels
                    .as_ref()
                    .unwrap()
                    .channel_ownership_index
                    .is_some(),
                channel == SMALL_CHANNEL_WAIT + 1
            );
        }
        // Removing the middle slot repairs the moved token's index. Retaining
        // the table avoids repeated promotion on oscillation around the limit.
        assert!(task.clear_channel_ownership(channel_token(2)));
        for _ in 0..32 {
            assert!(task.install_channel_ownership(channel_token(2)));
            assert!(task.clear_channel_ownership(channel_token(2)));
            assert!(
                task.state
                    .0
                    .channel_ownership()
                    .channels
                    .as_ref()
                    .unwrap()
                    .channel_ownership_index
                    .is_some()
            );
        }
        for channel in 3..=SMALL_CHANNEL_WAIT + 1 {
            assert!(task.clear_channel_ownership(channel_token(channel)));
        }
        assert!(task.clear_channel_ownership(channel_token(1)));
        assert!(task.state.0.channel_ownership().channels.is_none());
        assert!(task.is_awaiting(2));
        assert!(task.install_channel_ownership(channel_token(1)));
        assert!(
            task.state
                .0
                .channel_ownership()
                .channels
                .as_ref()
                .unwrap()
                .channel_ownership_index
                .is_none()
        );
        assert_eq!(task.take_wait_channels(), vec![channel_token(1)]);
        assert!(task.is_awaiting(2));
    }

    #[test]
    fn channel_ownership_index_scales_across_roles_and_compensation() {
        for n in [64, 256, 1024, 4096] {
            let mut task = RuntimeTask::new(1);
            CHANNEL_OWNERSHIP_HASHES.with(|count| count.set(0));
            CHANNEL_OWNERSHIP_SCANS.with(|count| count.set(0));
            let roles = [
                ChannelRole::RecvWait,
                ChannelRole::RecvClaim,
                ChannelRole::SendWait,
                ChannelRole::SendHandoff,
            ];
            for channel in 1..=n {
                for role in roles {
                    let token = ChannelOwnershipToken {
                        channel,
                        role,
                        generation: 1,
                    };
                    assert!(task.install_channel_ownership(token));
                    assert!(task.install_channel_ownership(token));
                    assert!(!task.install_channel_ownership(ChannelOwnershipToken {
                        generation: 2,
                        ..token
                    }));
                }
            }
            for channel in 1..=n {
                for role in roles {
                    let old = ChannelOwnershipToken {
                        channel,
                        role,
                        generation: 1,
                    };
                    let new = ChannelOwnershipToken {
                        channel: channel + n,
                        ..old
                    };
                    assert!(task.install_channel_ownership(new));
                    assert!(task.clear_channel_ownership(old));
                    assert!(!task.clear_channel_ownership(old));
                    // Failed-wake compensation clears the replacement owner.
                    assert!(task.clear_channel_ownership(new));
                    assert!(!task.clear_channel_ownership(new));
                }
            }
            let hashes = CHANNEL_OWNERSHIP_HASHES.with(|count| count.get());
            let scans = CHANNEL_OWNERSHIP_SCANS.with(|count| count.get());
            println!(
                "channels={n} tokens={} hashes={hashes} scans={scans}",
                4 * n
            );
            assert_eq!(scans, 30, "only the first four tokens use linear lookup");
            // Includes growth rehashes and moved-slot index repair. Hash-table
            // probes are expected O(1); this bounds actual key hashing work.
            assert!(hashes <= 80 * n, "{hashes} hashes for {n} channels");
            assert!(!task.owns_wait_links());
        }
    }

    #[test]
    fn channel_ownership_take_resets_index_with_other_links_live() {
        let mut task = RuntimeTask::new(1);
        task.add_awaiting(2);
        for channel in 1..=32 {
            assert!(task.install_channel_ownership(channel_token(channel)));
        }
        let taken = task.take_wait_channels();
        assert_eq!(taken.len(), 32);
        assert!(task.take_wait_channels().is_empty());
        assert!(task.is_awaiting(2));
        for token in taken {
            assert!(!task.clear_channel_ownership(token));
            assert!(task.install_channel_ownership(token));
        }
        task.take_awaiting();
        assert_eq!(task.take_wait_channels().len(), 32);
        assert!(!task.owns_wait_links());
    }

    #[test]
    fn f22_park_resume_cycles_return_to_the_ready_footprint() {
        let mut task = RuntimeTask::new(1);
        for waiter in 0..10_000u64 {
            task.register_waiter(waiter);
            task.add_awaiting(waiter);
            task.install_channel_ownership(channel_token(waiter as usize));
            task.remove_waiter(waiter);
            task.remove_awaiting(waiter);
            task.clear_channel_ownership(channel_token(waiter as usize));
            assert!(
                !task.owns_wait_links(),
                "F22: cycle {waiter} retained a wait allocation"
            );
        }
    }
}
