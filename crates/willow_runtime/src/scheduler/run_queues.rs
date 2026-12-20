use super::*;
use std::sync::atomic::AtomicU32;

/// Worker-owned FIFO deques with concurrent inbound queues.
/// Foreign or off-drive publishers write to a worker's inbox. The active owner
/// transfers a bounded batch into its deque; thieves may steal from either
/// source. The global injection queue accepts concurrent foreign publishers.
#[derive(Debug)]
pub(super) struct RunQueues {
    pub(super) parking: Arc<parking::Parking>,
    pub(super) retry_observation: RuntimeRetryObservation,
    pub(super) locals: Vec<LocalRunQueue>,
    pub(super) global: Injector<RuntimeTaskId>,
    pub(super) global_len: AtomicUsize,
    /// Overflowed and foreign spawns have a separate admission cadence from
    /// wakeups, preserving a bounded active working set for yielding tasks.
    fresh: Injector<RuntimeTaskId>,
    pub(super) fresh_len: AtomicUsize,
    /// Mid-drive workers share ordinary work but retain a private affinity inbox.
    /// The configured workers never lock this map on their poll path.
    overflow_pinned: Mutex<std::collections::HashMap<usize, Injector<RuntimeTaskId>>>,
    overflow_len: AtomicUsize,
    pub(super) metrics: crate::observability::RunQueueMetrics,
    pub(super) worker_metrics: Vec<crate::observability::RunQueueMetrics>,
    pub(super) observation: RuntimeQueueObservation,
}

/// Keep independently updated worker state apart. The owner is taken once per
/// drive and returned on exit; successful owner pops never take this mutex.
/// Every other thread uses the inbox or the lock-free stealer.
#[repr(align(128))]
#[derive(Debug)]
pub(super) struct LocalRunQueue {
    pub(super) retry_observation: RuntimeRetryObservation,
    pub(super) inbox: Injector<RuntimeTaskId>,
    pub(super) owner: Mutex<Option<Worker<RuntimeTaskId>>>,
    pub(super) stealer: Stealer<RuntimeTaskId>,
    /// Tasks spawned by this worker's polls, newest first. A spawn tree then
    /// runs depth-first, so its live tasks stay near its depth times fan-out
    /// instead of its size, while thieves take the oldest (largest) subtrees.
    /// Wakes with a backlog, yields and preemptions use the FIFO deque above.
    pub(super) spawned_owner: Mutex<Option<Worker<RuntimeTaskId>>>,
    pub(super) spawned_stealer: Stealer<RuntimeTaskId>,
    /// Tasks only this worker may poll (a suspended native stack or a
    /// preemption lease). Never stolen: a thief would only reroute them back.
    pub(super) pinned: Injector<RuntimeTaskId>,
    /// One channel handoff, stolen only after the ordinary lanes. Zero is empty.
    pub(super) runnext: AtomicU64,
    /// Ordinary lanes only; the atomic handoff slot is its own count.
    pub(super) len: AtomicUsize,
    /// Low bit is the local/global preference; upper bits count selections.
    pub(super) selection: AtomicU32,
    observed_selection: AtomicU32,
    quantum_selection: AtomicU32,
    /// An idle thief clears this before probing. Every publication exchanges
    /// it after publishing, so either the thief observes that work or the
    /// publisher advances the parking generation. Owner-only repeated work
    /// does not repeatedly contend on the shared generation cache line.
    advertised: AtomicBool,
}

impl LocalRunQueue {
    pub(super) fn new(retry_observation: RuntimeRetryObservation) -> Self {
        let owner = Worker::new_fifo();
        let stealer = owner.stealer();
        let spawned = Worker::new_lifo();
        let spawned_stealer = spawned.stealer();
        Self {
            retry_observation,
            inbox: Injector::new(),
            owner: Mutex::new(Some(owner)),
            stealer,
            spawned_owner: Mutex::new(Some(spawned)),
            spawned_stealer,
            pinned: Injector::new(),
            runnext: AtomicU64::new(0),
            len: AtomicUsize::new(0),
            selection: AtomicU32::new(0),
            observed_selection: AtomicU32::new(0),
            quantum_selection: AtomicU32::new(0),
            advertised: AtomicBool::new(false),
        }
    }

    fn advertise(&self, parking: &parking::Parking, backlog: usize) {
        if backlog > 1 && !self.advertised.swap(true, Ordering::AcqRel) {
            parking.notify_local(backlog);
        }
    }

    fn total_len(&self) -> usize {
        self.len.load(Ordering::Acquire) + usize::from(self.runnext.load(Ordering::Acquire) != 0)
    }

    pub(super) fn looks_empty(&self) -> bool {
        self.total_len() == 0
    }

    pub(super) fn publish(&self, id: RuntimeTaskId) -> usize {
        // Count before publication so an idle-stop snapshot cannot miss an
        // in-progress publisher. A failed early probe only causes a retry.
        let backlog = self.len.fetch_add(1, Ordering::AcqRel)
            + 1
            + usize::from(self.runnext.load(Ordering::Acquire) != 0);
        let published_to_owner = LOCAL_QUEUE_OWNER.with(|slot| {
            let slot = slot.borrow();
            if let Some(owner) = slot
                .as_ref()
                .filter(|owner| owner.queue == self as *const _ as usize)
                && self.inbox.is_empty()
            {
                owner.worker.push(id);
                true
            } else {
                false
            }
        });
        if !published_to_owner {
            self.inbox.push(id);
        }
        backlog
    }

    /// Publish a task that only this queue's worker may poll.
    pub(super) fn publish_pinned(&self, id: RuntimeTaskId) -> usize {
        // Count before publication, as in `publish`.
        let backlog = self.len.fetch_add(1, Ordering::AcqRel)
            + 1
            + usize::from(self.runnext.load(Ordering::Acquire) != 0);
        self.pinned.push(id);
        backlog
    }

    /// Publish a task spawned by the current poll. None when this thread does
    /// not own the queue; the caller then uses the global queue.
    fn publish_spawned_with_overflow(&self, id: RuntimeTaskId, queues: &RunQueues) -> Option<bool> {
        LOCAL_QUEUE_OWNER.with(|slot| {
            let slot = slot.borrow();
            let owner = slot
                .as_ref()
                .filter(|owner| owner.queue == self as *const _ as usize)?;
            // Count before publication, as in `publish`.
            self.len.fetch_add(1, Ordering::AcqRel);
            owner.spawned.push(id);
            // Retain the newest half for depth-first locality. Transfer the
            // oldest half before the owner can resume a long-running poll.
            let overflow = owner.spawned.len() > SPAWN_LANE_CAPACITY;
            if overflow {
                self.export_spawned(queues);
            }
            Some(overflow)
        })
    }

    #[cfg(test)]
    pub(super) fn publish_spawned(&self, id: RuntimeTaskId, queues: &RunQueues) -> bool {
        self.publish_spawned_with_overflow(id, queues).is_some()
    }

    #[inline(never)]
    fn export_spawned(&self, queues: &RunQueues) {
        let mut batch = [0; SPAWN_LANE_CAPACITY / 2];
        let mut moved = 0;
        for slot in &mut batch {
            let Some(id) = steal_retry(&self.spawned_stealer, &self.retry_observation) else {
                break;
            };
            *slot = id;
            moved += 1;
        }
        // Publish/count the destination before relinquishing the
        // source count, preserving idle-stop accounting in flight.
        queues.publish_fresh_batch(&batch[..moved], true);
        self.len.fetch_sub(moved, Ordering::AcqRel);
    }

    /// Only the active owner publishes into an empty slot. The slot's atomic
    /// publication is also its length: there is no separate count to update
    /// before publishing or after an owner/thief consumes it.
    fn publish_runnext(&self, id: RuntimeTaskId) -> usize {
        debug_assert_eq!(self.runnext.load(Ordering::Relaxed), 0);
        self.runnext.store(id, Ordering::Release);
        self.len.load(Ordering::Acquire) + 1
    }

    fn take_runnext(&self) -> Option<RuntimeTaskId> {
        // Avoid a locked instruction on the overwhelmingly common empty path.
        if self.runnext.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let id = self.runnext.swap(0, Ordering::AcqRel);
        (id != 0).then_some(id)
    }

    pub(super) fn steal(&self) -> Option<RuntimeTaskId> {
        let id = self.steal_without_count();
        if id.is_some() {
            self.len.fetch_sub(1, Ordering::AcqRel);
        }
        id.or_else(|| self.take_runnext())
    }

    /// Steal for the worker that owns `thief`. Half of the victim's oldest
    /// spawns move at once; ordinary FIFO wakes also transfer a bounded batch.
    /// Short leaves and fanouts otherwise contend on one victim for each task.
    pub(super) fn steal_into(&self, thief: &Self) -> Option<RuntimeTaskId> {
        let batched = LOCAL_QUEUE_OWNER.with(|slot| {
            let slot = slot.borrow();
            let owner = slot
                .as_ref()
                .filter(|owner| owner.queue == thief as *const _ as usize)?;
            // Leave room for the bounded victim batch. A busy thief with a
            // fuller spawn lane takes one task directly instead of retaining
            // another batch above the publication bound.
            if owner.spawned.len() > SPAWN_LANE_CAPACITY / 2 {
                return None;
            }
            let mut spawned = true;
            let id = loop {
                let source = if spawned {
                    &self.spawned_stealer
                } else {
                    &self.stealer
                };
                match source.steal_batch_with_limit_and_pop(&owner.stolen, SPAWN_LANE_CAPACITY / 2)
                {
                    Steal::Success(id) => break id,
                    Steal::Empty if spawned => spawned = false,
                    Steal::Empty => return None,
                    Steal::Retry => std::hint::spin_loop(),
                }
            };
            // Count at the thief before the victim gives its count up, so an
            // idle-stop snapshot cannot miss a task in flight between them.
            let moved = owner.stolen.len();
            thief.len.fetch_add(moved, Ordering::AcqRel);
            while let Some(stolen) = owner.stolen.pop() {
                if spawned {
                    owner.spawned.push(stolen);
                } else {
                    // Crossbeam reverses FIFO input into the LIFO landing
                    // buffer, so these pops restore its original FIFO order.
                    owner.worker.push(stolen);
                }
            }
            self.len.fetch_sub(moved + 1, Ordering::AcqRel);
            Some(id)
        });
        batched.or_else(|| self.steal())
    }

    pub(super) fn pop(&self) -> Option<RuntimeTaskId> {
        let mut counted = true;
        let from_owner = LOCAL_QUEUE_OWNER.with(|slot| {
            let slot = slot.borrow();
            let owner = slot
                .as_ref()
                .filter(|context| context.queue == self as *const _ as usize)?;
            let turn = owner.pops.get().wrapping_add(1);
            owner.pops.set(turn);
            // A non-inherited slot gets a bounded turn without adding another
            // source to every FIFO/pinned selection. Inherited handoffs keep
            // the original deadline and budget, bounding their priority.
            if self.runnext.load(Ordering::Relaxed) != 0
                && turn % RUNNEXT_TURN == 0
                && let Some(id) = self.take_runnext()
            {
                counted = false;
                return Some(id);
            }
            let pinned = || steal_retry(&self.pinned, &self.retry_observation);
            let inbox = || steal_retry_batch(&self.inbox, &owner.worker, &self.retry_observation);
            // Pinned tasks share the FIFO lane's turns; alternating which of
            // the two goes first keeps either from starving the other.
            let fifo = || {
                if turn & 2 == 0 {
                    owner.worker.pop().or_else(pinned).or_else(inbox)
                } else {
                    pinned().or_else(|| owner.worker.pop()).or_else(inbox)
                }
            };
            let oldest_spawned = || steal_retry(&self.spawned_stealer, &self.retry_observation);
            // Newest-first alone could starve older spawns and the FIFO deque
            // behind an endless spawn chain, so each gets a bounded turn.
            if turn % OLDEST_SPAWN_TURN == 0 {
                oldest_spawned().or_else(fifo)
            } else if turn % 2 == 0 {
                fifo().or_else(|| owner.spawned.pop())
            } else {
                owner.spawned.pop().or_else(fifo)
            }
        });
        // Only this queue's worker pops it, so its pinned tasks are fair game
        // even while another drive holds the owner deque.
        let id = from_owner
            .or_else(|| steal_retry(&self.pinned, &self.retry_observation))
            .or_else(|| self.steal_without_count());
        if counted && id.is_some() {
            self.len.fetch_sub(1, Ordering::AcqRel);
        }
        id.or_else(|| self.take_runnext())
    }

    pub(super) fn steal_without_count(&self) -> Option<RuntimeTaskId> {
        steal_retry(&self.spawned_stealer, &self.retry_observation)
            .or_else(|| steal_retry(&self.stealer, &self.retry_observation))
            .or_else(|| steal_retry(&self.inbox, &self.retry_observation))
    }
}

/// At most 64 retained spawns after publication; FIFO wake and pinned lanes
/// remain independently sized by runnable work. Overflow transfers 32 IDs.
pub(super) const SPAWN_LANE_CAPACITY: usize = 64;
pub(super) const BUSY_SPAWN_TURN: u32 = 32;
pub(super) const FRESH_ADMISSION_TURN: u32 = 256;
pub(super) const RUNNEXT_TURN: u32 = 8;

/// Every this many owner pops the oldest spawned task goes first. It bounds
/// starvation inside the lane; each such turn starts a subtree out of depth
/// order, so frequent turns would give up the bounded live set.
pub(super) const OLDEST_SPAWN_TURN: u32 = 1024;

pub(super) fn steal_retry_batch<T>(
    inbox: &Injector<T>,
    owner: &Worker<T>,
    observation: &RuntimeRetryObservation,
) -> Option<T> {
    let mut probe = observation.begin(1);
    loop {
        match inbox.steal_batch_and_pop(owner) {
            Steal::Success(id) => return Some(id),
            Steal::Empty => return None,
            Steal::Retry => {
                probe.retry();
                std::hint::spin_loop();
            }
        }
    }
}

pub(super) fn steal_retry<T>(
    stealer: &impl FnSteal<T>,
    observation: &RuntimeRetryObservation,
) -> Option<T> {
    let mut probe = observation.begin(0);
    loop {
        match stealer.steal_one() {
            Steal::Success(id) => return Some(id),
            Steal::Empty => return None,
            Steal::Retry => {
                probe.retry();
                std::hint::spin_loop();
            }
        }
    }
}

pub(super) trait FnSteal<T> {
    fn steal_one(&self) -> Steal<T>;
}

impl<T> FnSteal<T> for Injector<T> {
    fn steal_one(&self) -> Steal<T> {
        self.steal()
    }
}
impl<T> FnSteal<T> for Stealer<T> {
    fn steal_one(&self) -> Steal<T> {
        self.steal()
    }
}

pub(super) struct LocalOwner {
    pub(super) queue: usize,
    pub(super) worker: Worker<RuntimeTaskId>,
    pub(super) spawned: Worker<RuntimeTaskId>,
    /// Private landing buffer that counts a batch steal exactly before the
    /// batch becomes visible to other thieves; empty between steals.
    pub(super) stolen: Worker<RuntimeTaskId>,
    pub(super) pops: Cell<u32>,
}
thread_local! {
    static OVERFLOW_PINNED_TURN: Cell<bool> = const { Cell::new(false) };
    pub(super) static LOCAL_QUEUE_OWNER: RefCell<Option<LocalOwner>> = const { RefCell::new(None) };
}

pub(super) struct LocalOwnerGuard<'a> {
    pub(super) queue: &'a LocalRunQueue,
    pub(super) active: bool,
}

impl Drop for LocalOwnerGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let owner =
                LOCAL_QUEUE_OWNER.with(|slot| slot.borrow_mut().take().expect("owner missing"));
            *willow_abi::sync::recover_lock(self.queue.owner.lock()) = Some(owner.worker);
            *willow_abi::sync::recover_lock(self.queue.spawned_owner.lock()) = Some(owner.spawned);
        }
    }
}

impl RunQueues {
    pub(super) fn new(worker_count: usize) -> Self {
        Self::with_parking(worker_count, Arc::clone(&crate::runtime::current().parking))
    }

    pub(super) fn with_parking(worker_count: usize, parking: Arc<parking::Parking>) -> Self {
        let worker_count = worker_count.max(1);
        let retry_observation = RuntimeRetryObservation::default();
        Self {
            parking,
            observation: RuntimeQueueObservation::default(),
            locals: (0..worker_count)
                .map(|_| LocalRunQueue::new(retry_observation.clone()))
                .collect(),
            retry_observation,
            global: Injector::new(),
            global_len: AtomicUsize::new(0),
            fresh: Injector::new(),
            fresh_len: AtomicUsize::new(0),
            overflow_pinned: Mutex::new(std::collections::HashMap::new()),
            overflow_len: AtomicUsize::new(0),
            metrics: crate::observability::RunQueueMetrics::default(),
            worker_metrics: (0..worker_count)
                .map(|_| crate::observability::RunQueueMetrics::default())
                .collect(),
        }
    }

    pub(super) fn with_owner<R>(&self, worker: usize, f: impl FnOnce() -> R) -> R {
        let Some(queue) = self.locals.get(worker) else {
            return f();
        };
        let nested = LOCAL_QUEUE_OWNER.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|owner| owner.queue == queue as *const _ as usize)
        });
        if nested {
            return f();
        }
        if LOCAL_QUEUE_OWNER.with(|slot| slot.borrow().is_some()) {
            return f();
        }
        let taken = willow_abi::sync::recover_lock(queue.owner.lock()).take();
        let Some(owner) = taken else { return f() };
        let spawned = willow_abi::sync::recover_lock(queue.spawned_owner.lock())
            .take()
            .expect("the spawn lane travels with the queue owner");
        LOCAL_QUEUE_OWNER.with(|slot| {
            *slot.borrow_mut() = Some(LocalOwner {
                queue: queue as *const _ as usize,
                worker: owner,
                spawned,
                stolen: Worker::new_lifo(),
                pops: Cell::new(0),
            });
        });
        let _guard = LocalOwnerGuard {
            queue,
            active: true,
        };
        f()
    }

    pub(super) fn worker_count(&self) -> usize {
        self.locals.len()
    }

    pub(super) fn notify_idle(&self) {
        self.observation.idle_notification();
        self.parking.notify_idle();
    }

    pub(super) fn push_global(&self, id: RuntimeTaskId) {
        self.push_global_batch(std::slice::from_ref(&id));
    }

    pub(super) fn push_global_batch(&self, ids: &[RuntimeTaskId]) {
        self.publish_global_batch(ids, true);
    }

    pub(super) fn push_spawned(&self, id: RuntimeTaskId) -> bool {
        let defer = SCHED_RUN_DEPTH.with(|depth| depth.get() > 0);
        if defer {
            let worker = current_worker();
            if let Some(queue) = self.locals.get(worker)
                && let Some(overflow) = queue.publish_spawned_with_overflow(id, self)
            {
                SPAWN_NOTIFICATION_PENDING.with(|pending| pending.set(true));
                self.worker_metrics[worker]
                    .local_pushes
                    .fetch_add(1, Ordering::Relaxed);
                return overflow;
            }
        }
        self.publish_fresh_batch(std::slice::from_ref(&id), !defer);
        if defer {
            SPAWN_NOTIFICATION_PENDING.with(|pending| pending.set(true));
        }
        false
    }

    /// A preempted spawner may immediately resume its pinned continuation.
    /// Share the residual bounded lane before it holds that worker again.
    /// Ordinary short spawn/join polls keep their LIFO lane unchanged.
    #[inline(never)]
    pub(super) fn share_preempted_spawns(&self, worker: usize) {
        if let Some(queue) = self.locals.get(worker) {
            for _ in 0..2 {
                if queue.spawned_stealer.is_empty() {
                    break;
                }
                queue.export_spawned(self);
            }
        }
    }

    pub(super) fn redistribute_spawn(&self, id: RuntimeTaskId) {
        self.publish_fresh_batch(std::slice::from_ref(&id), true);
    }

    fn publish_fresh_batch(&self, ids: &[RuntimeTaskId], notify: bool) {
        if ids.is_empty() {
            return;
        }
        self.observation.before_global_publish();
        let previous = self.fresh_len.fetch_add(ids.len(), Ordering::AcqRel);
        for &id in ids {
            self.fresh.push(id);
        }
        self.metrics
            .global_pushes
            .fetch_add(ids.len() as u64, Ordering::Relaxed);
        if notify && previous == 0 {
            self.notify_idle();
        }
    }

    fn pop_fresh(
        &self,
        worker: usize,
        metrics: &crate::observability::RunQueueMetrics,
        refill: bool,
    ) -> Option<RuntimeTaskId> {
        if self.fresh_len.load(Ordering::Acquire) == 0 {
            return None;
        }
        metrics.global_pop_attempts.fetch_add(1, Ordering::Relaxed);
        let id = steal_retry(&self.fresh, &self.retry_observation)?;
        self.fresh_len.fetch_sub(1, Ordering::AcqRel);
        if refill {
            self.refill_local(worker, metrics, &self.fresh, &self.fresh_len, true);
        }
        metrics.global_pop_hits.fetch_add(1, Ordering::Relaxed);
        Some(id)
    }

    // Preserve neighboring task controls on one worker. Fresh admission
    // refills the LIFO lane only after its previous batch has been consumed;
    // its sparse ordinary cadence preserves the active yield working set.
    #[inline(never)]
    fn refill_local(
        &self,
        worker: usize,
        metrics: &crate::observability::RunQueueMetrics,
        source: &Injector<RuntimeTaskId>,
        source_len: &AtomicUsize,
        spawned: bool,
    ) {
        if self.locals.len() <= 1 {
            return;
        }
        let Some(local) = self.locals.get(worker).filter(|queue| {
            if spawned {
                queue.spawned_stealer.is_empty()
            } else {
                queue.looks_empty()
            }
        }) else {
            return;
        };
        LOCAL_QUEUE_OWNER.with(|slot| {
            let slot = slot.borrow();
            let Some(owner) = slot
                .as_ref()
                .filter(|owner| owner.queue == local as *const _ as usize)
            else {
                return;
            };
            let destination = if spawned {
                &owner.spawned
            } else {
                &owner.worker
            };
            let count = (source_len.load(Ordering::Acquire) / 2).min(31);
            let mut transferred = 0;
            for _ in 0..count {
                let Some(id) = steal_retry(source, &self.retry_observation) else {
                    break;
                };
                local.len.fetch_add(1, Ordering::AcqRel);
                destination.push(id);
                source_len.fetch_sub(1, Ordering::AcqRel);
                transferred += 1;
            }
            if transferred > 0 {
                metrics
                    .local_pushes
                    .fetch_add(transferred, Ordering::Relaxed);
                self.notify_idle();
            }
        });
    }

    pub(super) fn publish_global_batch(&self, ids: &[RuntimeTaskId], notify: bool) {
        if ids.is_empty() {
            return;
        }
        self.observation.before_global_publish();
        let previous_len = self.global_len.fetch_add(ids.len(), Ordering::AcqRel);
        for &id in ids {
            self.global.push(id);
        }
        let backlog = previous_len + ids.len();
        if notify {
            let threshold = if SCHED_RUN_DEPTH.with(|depth| depth.get() > 0) {
                2
            } else {
                1
            };
            if previous_len < threshold && backlog >= threshold {
                self.notify_idle();
            }
        }
        self.metrics
            .global_pushes
            .fetch_add(ids.len() as u64, Ordering::Relaxed);
    }

    pub(super) fn push_local(&self, worker: usize, id: RuntimeTaskId) {
        match self.locals.get(worker) {
            Some(queue) => {
                let backlog = queue.publish(id);
                if SCHED_RUN_DEPTH.with(|depth| depth.get() > 0) && worker == current_worker() {
                    if backlog > 1 {
                        // Requeueing the current poll already publishes the
                        // deferred batch; do not notify twice at its boundary.
                        LOCAL_WAKE_NOTIFICATION_PENDING.with(|pending| pending.set(false));
                    }
                    queue.advertise(&self.parking, backlog);
                } else {
                    self.notify_idle();
                }
                self.worker_metrics[worker]
                    .local_pushes
                    .fetch_add(1, Ordering::Relaxed);
            }
            None => self.push_global(id),
        }
    }

    /// Whether more than `waiting` workers other than `worker` have an empty
    /// local queue. Stops at the first `waiting + 1` such peers: O(workers).
    pub(super) fn idle_peers_exceed(&self, worker: usize, waiting: usize) -> bool {
        self.locals
            .iter()
            .enumerate()
            .filter(|&(index, queue)| index != worker && queue.looks_empty())
            .nth(waiting)
            .is_some()
    }

    /// Make the worker's next pop local-first, so a task it just spread to the
    /// shared queue goes to an idle peer before this worker can take it back.
    pub(super) fn defer_global_pop(&self, worker: usize) {
        if let Some(queue) = self.locals.get(worker) {
            let previous = queue.selection.load(Ordering::Relaxed);
            queue.selection.store(previous & !1, Ordering::Relaxed);
        }
    }

    /// Requeue a still-runnable task that only `worker` may poll. Thieves
    /// cannot take it, so no peer is woken for it.
    pub(super) fn push_pinned(&self, worker: usize, id: RuntimeTaskId) {
        let Some(queue) = self.locals.get(worker) else {
            return self.push_rerouted(worker, id);
        };
        queue.publish_pinned(id);
        if worker != current_worker() || SCHED_RUN_DEPTH.with(|depth| depth.get() == 0) {
            self.observation.owner_notification();
            self.parking.notify_worker(worker);
        }
        self.worker_metrics[worker]
            .local_pushes
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Return a pinned task to its owner and wake only that owner: an idle
    /// thief would just steal it and reroute it again.
    pub(super) fn push_rerouted(&self, owner: usize, id: RuntimeTaskId) {
        match self.locals.get(owner) {
            Some(queue) => {
                queue.publish_pinned(id);
                self.observation.owner_notification();
                self.parking.notify_worker(owner);
                self.worker_metrics[owner]
                    .local_pushes
                    .fetch_add(1, Ordering::Relaxed);
            }
            None => {
                let mut queues = willow_abi::sync::recover_lock(self.overflow_pinned.lock());
                self.overflow_len.fetch_add(1, Ordering::AcqRel);
                queues.entry(owner).or_default().push(id);
                drop(queues);
                self.observation.owner_notification();
                self.parking.notify_worker(owner);
            }
        }
    }

    /// Channel-only publication. A single-channel partner can inherit the
    /// current quantum even with ordinary work queued. An occupied slot is
    /// never replaced, and multi-channel waiters retain FIFO batching.
    pub(super) fn push_channel_wake(&self, id: RuntimeTaskId, allow_handoff: bool) {
        let worker = SCHED_RUN_DEPTH.with(|depth| (depth.get() > 0).then(current_worker));
        let Some(worker) = worker.filter(|&worker| worker < self.locals.len()) else {
            return self.push_global(id);
        };
        let queue = &self.locals[worker];
        let previous = queue.total_len();
        let backlog = if allow_handoff
            && queue.runnext.load(Ordering::Relaxed) == 0
            && LOCAL_QUEUE_OWNER.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|owner| owner.queue == queue as *const _ as usize)
            }) {
            queue.publish_runnext(id)
        } else {
            // Keep the single-wake fallback here: re-entering the batch path
            // would reload TLS, queue length and metrics on every busy wake.
            queue.publish(id);
            previous + 1
        };
        self.worker_metrics[worker]
            .local_pushes
            .fetch_add(1, Ordering::Relaxed);
        if backlog >= 32 {
            self.parking.notify_local(backlog);
        } else if backlog > 1 {
            LOCAL_WAKE_NOTIFICATION_PENDING.with(|pending| pending.set(true));
        }
    }

    pub(super) fn has_runnext(&self, worker: usize) -> bool {
        self.locals
            .get(worker)
            .is_some_and(|queue| queue.runnext.load(Ordering::Relaxed) != 0)
    }

    pub(super) fn pop_runnext(&self, worker: usize) -> Option<RuntimeTaskId> {
        let queue = self.locals.get(worker)?;
        let id = queue.take_runnext()?;
        self.worker_metrics[worker]
            .local_pop_hits
            .fetch_add(1, Ordering::Relaxed);
        Some(id)
    }

    pub(super) fn push_woken_batch(&self, ids: &[RuntimeTaskId]) {
        if ids.is_empty() {
            return;
        }
        let worker = SCHED_RUN_DEPTH.with(|depth| (depth.get() > 0).then(current_worker));
        if let Some(worker) = worker.filter(|&worker| worker < self.locals.len()) {
            let queue = &self.locals[worker];
            let previous = queue.total_len();
            for &id in ids {
                queue.publish(id);
            }
            self.worker_metrics[worker]
                .local_pushes
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            let backlog = previous + ids.len();
            // A small channel fan-in can wake several producers in one poll.
            // Coalesce thief notifications until its boundary; all tasks are
            // already published and stealable. Large fanouts notify promptly.
            if backlog >= 32 {
                self.parking.notify_local(backlog);
            } else if backlog > 1 {
                LOCAL_WAKE_NOTIFICATION_PENDING.with(|pending| pending.set(true));
            }
        } else {
            self.push_global_batch(ids);
        }
    }

    pub(super) fn flush_local_wake_notification(&self, worker: usize) -> bool {
        if LOCAL_WAKE_NOTIFICATION_PENDING.with(|pending| pending.replace(false))
            && let Some(queue) = self.locals.get(worker)
        {
            let backlog = queue.total_len();
            self.parking.notify_local(backlog);
            return backlog > 1;
        }
        false
    }

    #[cfg(test)]
    pub(super) fn push_local_front(&self, worker: usize, id: RuntimeTaskId) {
        self.push_local(worker, id);
    }
    #[cfg(test)]
    pub(super) fn force_push_global(&self, id: RuntimeTaskId) {
        self.push_global(id);
    }

    pub(super) fn pop_global(
        &self,
        worker: usize,
        metrics: &crate::observability::RunQueueMetrics,
        refill: bool,
    ) -> Option<RuntimeTaskId> {
        metrics.global_pop_attempts.fetch_add(1, Ordering::Relaxed);
        if self.global_len.load(Ordering::Acquire) == 0 {
            return None;
        }
        let id = steal_retry(&self.global, &self.retry_observation)?;
        self.global_len.fetch_sub(1, Ordering::AcqRel);
        if refill {
            self.refill_local(worker, metrics, &self.global, &self.global_len, false);
        }
        metrics.global_pop_hits.fetch_add(1, Ordering::Relaxed);
        Some(id)
    }

    fn pop_overflow_pinned(&self, worker: usize) -> Option<RuntimeTaskId> {
        if self.overflow_len.load(Ordering::Acquire) == 0 {
            return None;
        }
        let queues = willow_abi::sync::recover_lock(self.overflow_pinned.lock());
        let id = queues
            .get(&worker)
            .and_then(|queue| steal_retry(queue, &self.retry_observation))?;
        self.overflow_len.fetch_sub(1, Ordering::AcqRel);
        self.metrics.local_pop_hits.fetch_add(1, Ordering::Relaxed);
        Some(id)
    }

    pub(super) fn pop_for_worker(&self, worker: usize) -> Option<RuntimeTaskId> {
        self.pop_for_worker_admitting(worker, false, false, false)
    }

    pub(super) fn pop_for_worker_admitting(
        &self,
        worker: usize,
        handoff: bool,
        quantum_expired: bool,
        released_slot: bool,
    ) -> Option<RuntimeTaskId> {
        let overflow = worker >= self.locals.len();
        // A pinned continuation and shared work each receive bounded turns.
        if overflow
            && OVERFLOW_PINNED_TURN.with(|turn| turn.replace(!turn.get()))
            && let Some(id) = self.pop_overflow_pinned(worker)
        {
            return Some(id);
        }
        let metrics = self.worker_metrics.get(worker).unwrap_or(&self.metrics);
        // Reuse the existing owner-only preference load/store for a bounded
        // peer-probe cadence, without another TLS borrow on every selection.
        let selection = self.locals.get(worker).map(|queue| {
            let previous = queue.selection.load(Ordering::Relaxed);
            queue
                .selection
                .store(previous.wrapping_add(2) ^ 1, Ordering::Relaxed);
            previous
        });
        if quantum_expired && let Some(id) = self.pop_quantum_turn(worker, metrics) {
            return Some(id);
        }
        let retained_spawns = self
            .locals
            .get(worker)
            .is_some_and(|queue| !queue.spawned_stealer.is_empty());
        // Between periodic admissions, preserve the retained depth-first subtree.
        // Channel handoffs may bypass it to service a busy spawner's backlog.
        let accelerate = self.fresh_len.load(Ordering::Relaxed) != 0
            && (handoff
                || !retained_spawns
                    && (released_slot
                        || self
                            .locals
                            .get(worker)
                            .is_some_and(|queue| !queue.looks_empty())));
        let prefer_global = if accelerate && selection.is_some_and(|turn| (turn >> 1) % 8 == 7) {
            false
        } else {
            selection.is_none_or(|turn| turn & 1 != 0)
        };
        // The periodic turn cannot be masked by a replenished LIFO lane.
        let admission_turn = selection.is_none_or(|turn| {
            (turn >> 1).wrapping_add(1) % FRESH_ADMISSION_TURN == FRESH_ADMISSION_TURN / 2
        });
        // Admission and peer probes use different turns. Freed slots and
        // handoffs service a spawn burst on three turns out of four; the
        // remaining turns alternate local/global work. This drains first
        // polls before old channel traffic can fill another nursery, while
        // preserving a bounded turn for both existing-work lanes.
        let handoff_turn = accelerate && selection.is_none_or(|turn| (turn >> 1) % 4 != 3);
        // Admit one replacement on bounded turns, even with retained local
        // spawns: those must not mask the older shared backlog. Reserve local
        // and global turns between admissions so repeated completions cannot
        // starve existing work. Idle workers retain batched locality.
        if (handoff_turn || admission_turn)
            && let Some(id) = self.pop_fresh(worker, metrics, false)
        {
            return Some(id);
        }
        if let Some(turn) = selection
            && self.locals.len() > 1
            && (turn >> 1).wrapping_add(1) % BUSY_SPAWN_TURN == 0
        {
            let probe = ((turn >> 1).wrapping_add(1) / BUSY_SPAWN_TURN).wrapping_sub(1);
            if let Some(id) = self.probe_busy_peer(worker, probe, metrics) {
                return Some(id);
            }
        }

        if prefer_global {
            if let Some(id) = self.pop_global(worker, metrics, false) {
                return Some(id);
            }
            if let Some(queue) = self.locals.get(worker).filter(|queue| !queue.looks_empty())
                && let Some(id) = queue.pop()
            {
                metrics.local_pop_hits.fetch_add(1, Ordering::Relaxed);
                return Some(id);
            }
        } else {
            if let Some(queue) = self.locals.get(worker).filter(|queue| !queue.looks_empty())
                && let Some(id) = queue.pop()
            {
                metrics.local_pop_hits.fetch_add(1, Ordering::Relaxed);
                return Some(id);
            }
            if let Some(id) = self.pop_global(worker, metrics, true) {
                return Some(id);
            }
        }
        if let Some(id) = self.pop_fresh(worker, metrics, true) {
            return Some(id);
        }
        if overflow && let Some(id) = self.pop_overflow_pinned(worker) {
            return Some(id);
        }
        metrics.steal_attempts.fetch_add(1, Ordering::Relaxed);
        let first = usize::from(worker < self.locals.len());
        for offset in first..self.locals.len() {
            let victim = (worker + offset) % self.locals.len();
            let queue = &self.locals[victim];
            // Pair with publication's exchange before checking either count
            // or deque. If publication precedes us, its queue writes are
            // visible; otherwise it sees false and notifies our generation.
            // A false hint needs no write. The drive's generation snapshot
            // observes any earlier first advertisement; a later first
            // advertisement advances that generation before a waiter parks.
            if queue.advertised.load(Ordering::Acquire) {
                queue.advertised.swap(false, Ordering::AcqRel);
            }
            if queue.looks_empty() {
                continue;
            }
            if let Some(id) = queue.steal_into(&self.locals[worker % self.locals.len()]) {
                metrics.steal_successes.fetch_add(1, Ordering::Relaxed);
                return Some(id);
            }
        }
        metrics.steal_failures.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Quantum service has its own cold-path cadence: intervening ordinary
    /// selections cannot repeatedly align expiry with a fresh-only turn.
    /// Two initial fresh turns preserve pair service; recurring local/global
    /// turns bound existing work between fresh turns. Local pop already bounds
    /// service among retained spawns, pinned continuations, FIFO and runnext.
    #[inline(never)]
    fn pop_quantum_turn(
        &self,
        worker: usize,
        metrics: &crate::observability::RunQueueMetrics,
    ) -> Option<RuntimeTaskId> {
        let local = self.locals.get(worker)?;
        let turn = local.quantum_selection.fetch_add(1, Ordering::Relaxed);
        match turn % 5 {
            2 => {
                let id = local.pop()?;
                metrics.local_pop_hits.fetch_add(1, Ordering::Relaxed);
                Some(id)
            }
            4 => self.pop_global(worker, metrics, false),
            _ => self
                .pop_fresh(worker, metrics, false)
                .or_else(|| self.probe_quantum_boundary(worker, metrics)),
        }
    }

    /// A quantum boundary checks all lanes, including our own oldest spawn.
    /// This rare O(workers) check also covers busy handoff chains that skip
    /// ordinary selection turns. It adds no clock read to the poll path.
    #[inline(never)]
    fn probe_quantum_boundary(
        &self,
        worker: usize,
        metrics: &crate::observability::RunQueueMetrics,
    ) -> Option<RuntimeTaskId> {
        for offset in 0..self.locals.len() {
            let queue = &self.locals[(worker + offset) % self.locals.len()];
            if queue.spawned_stealer.is_empty() {
                continue;
            }
            metrics.steal_attempts.fetch_add(1, Ordering::Relaxed);
            if let Some(id) = steal_retry(&queue.spawned_stealer, &self.retry_observation) {
                queue.len.fetch_sub(1, Ordering::AcqRel);
                metrics.steal_successes.fetch_add(1, Ordering::Relaxed);
                return Some(id);
            }
            metrics.steal_failures.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    #[inline(never)]
    fn probe_busy_peer(
        &self,
        worker: usize,
        probe: u32,
        metrics: &crate::observability::RunQueueMetrics,
    ) -> Option<RuntimeTaskId> {
        let peer = (worker + 1 + probe as usize % (self.locals.len() - 1)) % self.locals.len();
        let victim = &self.locals[peer];
        // Empty spawn lanes are common during steady yields. Do not write
        // another worker's cache line just to observe that it has no spawns.
        if victim.spawned_stealer.is_empty() {
            return None;
        }
        let current = victim.selection.load(Ordering::Relaxed);
        let previous = victim.observed_selection.load(Ordering::Relaxed);
        if current != previous {
            victim.observed_selection.store(current, Ordering::Relaxed);
            return None;
        }
        metrics.steal_attempts.fetch_add(1, Ordering::Relaxed);
        // Transfer a bounded batch from a stalled spawner, just as an idle
        // thief does. Taking only one ID per rotating probe leaves the rest
        // behind for another full pool rotation despite available workers.
        if let Some(id) = victim.steal_into(&self.locals[worker]) {
            metrics.steal_successes.fetch_add(1, Ordering::Relaxed);
            Some(id)
        } else {
            metrics.steal_failures.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    pub(super) fn metrics_snapshot(&self) -> crate::observability::RunQueueMetricsSnapshot {
        let mut snapshot = self.metrics.snapshot();
        for metrics in &self.worker_metrics {
            snapshot.add(metrics.snapshot());
        }
        snapshot
    }

    pub(super) fn remove(&self, id: RuntimeTaskId) -> bool {
        if Self::remove_from(
            &self.retry_observation,
            &self.fresh,
            &self.fresh,
            self.fresh.len(),
            &self.fresh_len,
            id,
        ) {
            return true;
        }
        if self.overflow_len.load(Ordering::Acquire) != 0 {
            let queues = willow_abi::sync::recover_lock(self.overflow_pinned.lock());
            if queues.values().any(|queue| {
                Self::remove_from(
                    &self.retry_observation,
                    queue,
                    queue,
                    queue.len(),
                    &self.overflow_len,
                    id,
                )
            }) {
                return true;
            }
        }
        if Self::remove_from(
            &self.retry_observation,
            &self.global,
            &self.global,
            self.global.len(),
            &self.global_len,
            id,
        ) {
            return true;
        }
        self.locals.iter().any(|queue| {
            if queue
                .runnext
                .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return true;
            }
            // Only an accessible owner can rotate its deque in place. Never
            // drain a foreign active owner's deque into its newer inbox.
            let removed_from_owner = LOCAL_QUEUE_OWNER.with(|slot| {
                let local = slot.borrow();
                if let Some(owner) = local
                    .as_ref()
                    .filter(|owner| owner.queue == queue as *const _ as usize)
                {
                    Some(
                        Self::remove_from_owner(&owner.worker, &queue.len, id)
                            || Self::remove_from_spawned(&owner.spawned, &queue.len, id),
                    )
                } else {
                    let owner = willow_abi::sync::recover_lock(queue.owner.lock());
                    owner.as_ref().map(|worker| {
                        Self::remove_from_owner(worker, &queue.len, id)
                            || willow_abi::sync::recover_lock(queue.spawned_owner.lock())
                                .as_ref()
                                .is_some_and(|spawned| {
                                    Self::remove_from_spawned(spawned, &queue.len, id)
                                })
                    })
                }
            });
            // Physical removal is best-effort when another drive owns this
            // queue. Leave both sources untouched; normal claim processing
            // discards tokens made stale by placeholder state transitions.
            let Some(removed_from_owner) = removed_from_owner else {
                return false;
            };
            removed_from_owner
                || [&queue.inbox, &queue.pinned].into_iter().any(|source| {
                    Self::remove_from(
                        &self.retry_observation,
                        source,
                        source,
                        source.len(),
                        &queue.len,
                        id,
                    )
                })
        })
    }

    // Maintenance only: preserve LIFO order, including when the removed token
    // is not the newest. The spawn lane bounds this temporary storage.
    fn remove_from_spawned(
        worker: &Worker<RuntimeTaskId>,
        len: &AtomicUsize,
        id: RuntimeTaskId,
    ) -> bool {
        let mut retained = Vec::with_capacity(worker.len());
        let mut found = false;
        while let Some(next) = worker.pop() {
            if next == id && !found {
                found = true;
                len.fetch_sub(1, Ordering::AcqRel);
            } else {
                retained.push(next);
            }
        }
        for next in retained.into_iter().rev() {
            worker.push(next);
        }
        found
    }

    pub(super) fn remove_from_owner(
        worker: &Worker<RuntimeTaskId>,
        len: &AtomicUsize,
        id: RuntimeTaskId,
    ) -> bool {
        let mut found = false;
        for _ in 0..worker.len() {
            let Some(next) = worker.pop() else { break };
            if next == id && !found {
                found = true;
                len.fetch_sub(1, Ordering::AcqRel);
            } else {
                worker.push(next);
            }
        }
        found
    }

    // Placeholder-only maintenance. Length stays elevated while retained
    // tokens are in transit, preserving the idle-stop invariant.
    pub(super) fn remove_from(
        observation: &RuntimeRetryObservation,
        source: &impl FnSteal<RuntimeTaskId>,
        destination: &Injector<RuntimeTaskId>,
        count: usize,
        len: &AtomicUsize,
        id: RuntimeTaskId,
    ) -> bool {
        let mut found = false;
        for _ in 0..count {
            let Some(next) = steal_retry(source, observation) else {
                break;
            };
            if next == id && !found {
                found = true;
                len.fetch_sub(1, Ordering::AcqRel);
            } else {
                destination.push(next);
            }
        }
        found
    }

    pub(super) fn len(&self) -> usize {
        self.global_len.load(Ordering::Acquire)
            + self.fresh_len.load(Ordering::Acquire)
            + self.overflow_len.load(Ordering::Acquire)
            + self
                .locals
                .iter()
                .map(LocalRunQueue::total_len)
                .sum::<usize>()
    }

    #[cfg(test)]
    pub(super) fn contains(&self, id: RuntimeTaskId) -> bool {
        self.snapshot().contains(&id)
    }
    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Vec<RuntimeTaskId> {
        fn inspect(
            observation: &RuntimeRetryObservation,
            source: &impl FnSteal<RuntimeTaskId>,
            dest: &Injector<RuntimeTaskId>,
            n: usize,
            out: &mut Vec<RuntimeTaskId>,
        ) {
            let start = out.len();
            for _ in 0..n {
                let Some(id) = steal_retry(source, observation) else {
                    break;
                };
                out.push(id);
            }
            for &id in &out[start..] {
                dest.push(id);
            }
        }
        let mut ids = Vec::with_capacity(self.len());
        inspect(
            &self.retry_observation,
            &self.fresh,
            &self.fresh,
            self.fresh.len(),
            &mut ids,
        );
        for queue in willow_abi::sync::recover_lock(self.overflow_pinned.lock()).values() {
            inspect(&self.retry_observation, queue, queue, queue.len(), &mut ids);
        }
        inspect(
            &self.retry_observation,
            &self.global,
            &self.global,
            self.global.len(),
            &mut ids,
        );
        for queue in &self.locals {
            let next = queue.runnext.load(Ordering::Acquire);
            if next != 0 {
                ids.push(next);
            }
            // Test-only, quiescent inspection: restore each source in place.
            // A Stealer cannot restore an active foreign owner's deque.
            let inspect_owner = |worker: &Worker<RuntimeTaskId>, ids: &mut Vec<RuntimeTaskId>| {
                for _ in 0..worker.len() {
                    let id = worker.pop().expect("snapshot requires quiescent queues");
                    ids.push(id);
                    worker.push(id);
                }
            };
            // Popping a LIFO deque and pushing back would see one entry forever.
            let inspect_spawned = |worker: &Worker<RuntimeTaskId>, ids: &mut Vec<RuntimeTaskId>| {
                let newest_first: Vec<_> = std::iter::from_fn(|| worker.pop()).collect();
                ids.extend(newest_first.iter().copied());
                newest_first
                    .into_iter()
                    .rev()
                    .for_each(|id| worker.push(id));
            };
            LOCAL_QUEUE_OWNER.with(|slot| {
                let local = slot.borrow();
                if let Some(owner) = local
                    .as_ref()
                    .filter(|owner| owner.queue == queue as *const _ as usize)
                {
                    inspect_owner(&owner.worker, &mut ids);
                    inspect_spawned(&owner.spawned, &mut ids);
                } else {
                    let owner = queue.owner.lock().unwrap_or_else(|e| e.into_inner());
                    let worker = owner
                        .as_ref()
                        .expect("snapshot requires inactive or current-thread owners");
                    inspect_owner(worker, &mut ids);
                    let spawned = queue
                        .spawned_owner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(spawned) = spawned.as_ref() {
                        inspect_spawned(spawned, &mut ids);
                    }
                }
            });
            for source in [&queue.inbox, &queue.pinned] {
                inspect(
                    &self.retry_observation,
                    source,
                    source,
                    source.len(),
                    &mut ids,
                );
            }
        }
        ids
    }

    #[cfg(test)]
    pub(super) fn clear(&self) {
        while steal_retry(&self.fresh, &self.retry_observation).is_some() {
            self.fresh_len.fetch_sub(1, Ordering::AcqRel);
        }
        for queue in willow_abi::sync::recover_lock(self.overflow_pinned.lock()).values() {
            while steal_retry(queue, &self.retry_observation).is_some() {
                self.overflow_len.fetch_sub(1, Ordering::AcqRel);
            }
        }
        while steal_retry(&self.global, &self.retry_observation).is_some() {
            self.global_len.fetch_sub(1, Ordering::AcqRel);
        }
        for queue in &self.locals {
            queue.take_runnext();
            while queue
                .steal_without_count()
                .or_else(|| steal_retry(&queue.pinned, &self.retry_observation))
                .is_some()
            {
                queue.len.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}
