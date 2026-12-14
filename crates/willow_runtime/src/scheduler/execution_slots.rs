//! Execution permits are independent of persistent OS worker identities.
//! A call shorter than two monitor periods adds only TLS and atomic operations.
//! The driver scans once per period; no clock, lock or allocation on call entry.
use super::*;

const RUNNING: u64 = 0;
const BORROWED: u64 = 1;
const WAITING: u64 = 2;
const DONE: u64 = 3;
const BLOCKED: u64 = 4;
pub(super) const MONITOR_PERIOD: Duration = Duration::from_millis(5);

#[derive(Debug)]
pub(super) struct ExecutionSlots {
    limit: usize,
    #[cfg(test)]
    visits: AtomicUsize,
    free: AtomicUsize,
    waiting: AtomicUsize,
    tick: AtomicU64,
    records: Mutex<Vec<Arc<AtomicU64>>>,
    wait: Mutex<VecDeque<std::thread::Thread>>,
    parking: Arc<parking::Parking>,
}

thread_local! {
    static CURRENT: RefCell<Option<(Arc<ExecutionSlots>, Arc<AtomicU64>)>> = const { RefCell::new(None) };
}

impl ExecutionSlots {
    pub(super) fn new(limit: usize, parking: Arc<parking::Parking>) -> Self {
        Self {
            limit,
            #[cfg(test)]
            visits: AtomicUsize::new(0),
            free: AtomicUsize::new(limit),
            waiting: AtomicUsize::new(0),
            tick: AtomicU64::new(0),
            records: Mutex::new(Vec::new()),
            wait: Mutex::new(VecDeque::new()),
            parking,
        }
    }

    pub(super) fn add_worker(&self) {
        // Reserve completion membership separately before sending the drive.
        willow_abi::sync::recover_lock(self.records.lock()).push(Arc::new(AtomicU64::new(WAITING)));
    }

    pub(super) fn monitor(&self) -> usize {
        let tick = self.tick.fetch_add(1, Ordering::AcqRel) + 1;
        let records = willow_abi::sync::recover_lock(self.records.lock());
        let mut available_workers = 0;
        for record in records.iter() {
            #[cfg(test)]
            self.visits.fetch_add(1, Ordering::Relaxed);
            let value = record.load(Ordering::Acquire);
            if value >= BLOCKED
                && tick.saturating_sub(value - BLOCKED) >= 3
                && record
                    .compare_exchange(value, BORROWED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.release();
                continue;
            }
            if !matches!(record.load(Ordering::Acquire), BORROWED | DONE) {
                available_workers += 1;
            }
        }
        // A non-worker sharing the parking service may consume the targeted
        // wake. The already-linear monitor scan also bounds permit handoff
        // latency in that case, without broadcasting on each returning call.
        if self.waiting.load(Ordering::Acquire) != 0 {
            self.parking.notify_all();
        }
        self.limit.saturating_sub(available_workers)
    }

    fn try_acquire(&self) -> bool {
        self.free
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |free| {
                free.checked_sub(1)
            })
            .is_ok()
    }

    fn acquire(&self) {
        let thread = std::thread::current();
        {
            let mut wait = willow_abi::sync::recover_lock(self.wait.lock());
            if wait.is_empty() && self.try_acquire() {
                return;
            }
            wait.push_back(thread.clone());
            self.waiting.fetch_add(1, Ordering::Release);
        }
        self.parking.notify_idle();
        loop {
            {
                let mut wait = willow_abi::sync::recover_lock(self.wait.lock());
                if wait.front().is_some_and(|first| first.id() == thread.id()) && self.try_acquire()
                {
                    wait.pop_front();
                    self.waiting.fetch_sub(1, Ordering::Release);
                    if self.free.load(Ordering::Acquire) != 0
                        && let Some(next) = wait.front()
                    {
                        next.unpark();
                    }
                    return;
                }
            }
            // The token survives a release before park; unrelated unparks are
            // harmless because both queue position and availability are rechecked.
            std::thread::park();
        }
    }

    fn release(&self) {
        let wait = willow_abi::sync::recover_lock(self.wait.lock());
        let before = self.free.fetch_add(1, Ordering::Release);
        debug_assert!(before < self.limit, "execution permit overflow");
        if let Some(next) = wait.front() {
            next.unpark();
        }
    }

    pub(super) fn enter(self: &Arc<Self>, worker: usize) -> SlotOwner {
        let record = willow_abi::sync::recover_lock(self.records.lock())[worker].clone();
        self.acquire();
        record.store(RUNNING, Ordering::Release);
        CURRENT.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some((self.clone(), record.clone()));
        });
        SlotOwner {
            slots: self.clone(),
            record,
            _thread: std::marker::PhantomData,
        }
    }

    /// Only a cold permit acquisition raises this flag. Ordinary poll boundaries
    /// read it, retaining their permit without contending on a shared counter.
    pub(super) fn yield_to_returner(
        &self,
        owner: &crate::runtime::Runtime,
        before_wait: impl FnOnce(),
    ) {
        if self.waiting.load(Ordering::Acquire) == 0 {
            return;
        }
        before_wait();
        // SAFETY: native permit synchronization only until GC ownership resumes.
        let idle = unsafe { crate::gc::IdleMutator::enter_in(owner) };
        self.release();
        self.acquire();
        drop(idle);
    }
}

pub(super) struct SlotOwner {
    slots: Arc<ExecutionSlots>,
    record: Arc<AtomicU64>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl Drop for SlotOwner {
    fn drop(&mut self) {
        CURRENT.with(|slot| {
            slot.borrow_mut().take();
        });
        self.record.store(DONE, Ordering::Release);
        self.slots.release();
    }
}

/// Called only after publishing GC idle roots, before entering native work.
pub(crate) fn blocking_enter() {
    CURRENT.with(|slot| {
        if let Some((slots, record)) = slot.borrow().as_ref() {
            debug_assert_eq!(record.load(Ordering::Relaxed), RUNNING);
            record.store(
                BLOCKED + slots.tick.load(Ordering::Acquire),
                Ordering::Release,
            );
        }
    });
}

/// Called while still GC-idle; never let managed code return without a permit.
pub(crate) fn blocking_exit() -> bool {
    CURRENT.with(|slot| {
        let binding = slot.borrow();
        let Some((slots, record)) = binding.as_ref() else {
            return false;
        };
        let value = record.load(Ordering::Acquire);
        if value == RUNNING {
            return false;
        } // explicit GC reentry outside a foreign call
        if value >= BLOCKED
            && record
                .compare_exchange(value, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return true;
        }
        // The monitor owns the old permit once BORROWED is published.
        record.store(WAITING, Ordering::Release);
        #[cfg(test)]
        crate::test_sync::reached("execution_slot_return_wait");
        slots.acquire();
        record.store(RUNNING, Ordering::Release);
        true
    })
}

pub(crate) struct BlockingCall;
impl BlockingCall {
    pub(crate) fn enter() -> Self {
        blocking_enter();
        Self
    }
}
impl Drop for BlockingCall {
    fn drop(&mut self) {
        blocking_exit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_calls_and_threshold_have_exact_permit_counts() {
        let _runtime = crate::gc::isolated_runtime();
        for count in [1, 8, 64, 1024] {
            let slots = Arc::new(ExecutionSlots::new(
                1,
                Arc::new(parking::Parking::default()),
            ));
            slots.add_worker();
            let owner = slots.enter(0);
            for _ in 0..count {
                blocking_enter();
                blocking_exit();
            }
            assert_eq!(slots.free.load(Ordering::Acquire), 0);
            assert_eq!(slots.monitor(), 0);
            blocking_enter();
            assert_eq!(slots.monitor(), 0);
            assert_eq!(slots.monitor(), 0);
            assert_eq!(slots.monitor(), 1);
            assert_eq!(slots.free.load(Ordering::Acquire), 1);
            assert_eq!(slots.monitor(), 1);
            assert_eq!(slots.free.load(Ordering::Acquire), 1);
            blocking_exit();
            assert_eq!(slots.free.load(Ordering::Acquire), 0);
            drop(owner);
            assert_eq!(slots.free.load(Ordering::Acquire), 1);
            eprintln!("short_calls={count} released_before_threshold=0 released_after_threshold=1");
        }
    }

    #[test]
    fn repeated_blocking_resets_the_threshold_and_never_duplicates_a_permit() {
        let _runtime = crate::gc::isolated_runtime();
        let slots = Arc::new(ExecutionSlots::new(
            1,
            Arc::new(parking::Parking::default()),
        ));
        slots.add_worker();
        let owner = slots.enter(0);
        for _ in 0..128 {
            blocking_enter();
            slots.monitor();
            slots.monitor();
            blocking_exit();
            blocking_enter();
            assert_eq!(slots.monitor(), 0);
            assert_eq!(slots.monitor(), 0);
            assert_eq!(slots.monitor(), 1);
            blocking_exit();
            assert_eq!(slots.free.load(Ordering::Acquire), 0);
        }
        drop(owner);
        assert_eq!(slots.free.load(Ordering::Acquire), 1);
    }

    #[test]
    fn monitor_scales_linearly_and_counts_adverse_blocked_shapes() {
        for workers in [1, 8, 64, 1024] {
            let slots = ExecutionSlots::new(workers, Arc::new(parking::Parking::default()));
            for _ in 0..workers {
                slots.add_worker();
                assert!(slots.try_acquire());
            }
            let records = willow_abi::sync::recover_lock(slots.records.lock());
            for (i, record) in records.iter().enumerate() {
                record.store(
                    if i % 2 == 0 { BLOCKED } else { RUNNING },
                    Ordering::Release,
                );
            }
            drop(records);
            assert_eq!(slots.monitor(), 0);
            assert_eq!(slots.monitor(), 0);
            let blocked = workers.div_ceil(2);
            assert_eq!(slots.monitor(), blocked);
            assert_eq!(slots.free.load(Ordering::Acquire), blocked);
            for _ in 0..8 {
                assert_eq!(slots.monitor(), blocked);
            }
            assert_eq!(slots.free.load(Ordering::Acquire), blocked);
            assert_eq!(slots.visits.load(Ordering::Relaxed), workers * 11);
            eprintln!(
                "records={workers} scans=11 visits={} reclaimed={blocked}",
                slots.visits.load(Ordering::Relaxed)
            );
        }
    }
    #[test]
    fn returning_thread_waits_until_compensator_releases_its_permit() {
        let _runtime = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("return permit");
        let slots = Arc::new(ExecutionSlots::new(
            1,
            Arc::new(parking::Parking::default()),
        ));
        slots.add_worker();
        slots.add_worker();
        let original = slots.enter(0);
        blocking_enter();
        slots.monitor();
        slots.monitor();
        slots.monitor();
        let (held, receiver) = std::sync::mpsc::channel();
        let other = slots.clone();
        let compensator = std::thread::spawn(move || {
            let owner = other.enter(1);
            held.send(()).unwrap();
            crate::test_sync::until("returner did not request its permit", || {
                other.waiting.load(Ordering::Acquire) == 1
            });
            assert_eq!(other.free.load(Ordering::Acquire), 0);
            drop(owner);
        });
        receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(slots.free.load(Ordering::Acquire), 0);
        assert!(blocking_exit());
        assert_eq!(slots.free.load(Ordering::Acquire), 0);
        compensator.join().unwrap();
        drop(original);
        assert_eq!(slots.free.load(Ordering::Acquire), 1);
    }

    #[test]
    fn contended_permits_admit_exactly_the_configured_count() {
        let _runtime = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("execution permit contention");
        for limit in [1, 2, 8] {
            let total = limit * 4;
            let slots = Arc::new(ExecutionSlots::new(
                limit,
                Arc::new(parking::Parking::default()),
            ));
            let (entered, entries) = std::sync::mpsc::channel();
            let mut releases = Vec::new();
            let mut threads = Vec::new();
            for worker in 0..total {
                slots.add_worker();
                let (release, released) = std::sync::mpsc::channel();
                releases.push(release);
                let slots = slots.clone();
                let entered = entered.clone();
                threads.push(std::thread::spawn(move || {
                    let owner = slots.enter(worker);
                    entered.send(worker).unwrap();
                    released.recv_timeout(Duration::from_secs(10)).unwrap();
                    drop(owner);
                }));
            }
            let mut active = Vec::new();
            for _ in 0..limit {
                active.push(entries.recv_timeout(Duration::from_secs(10)).unwrap());
            }
            crate::test_sync::until("not all surplus threads queued", || {
                slots.waiting.load(Ordering::Acquire) == total - limit
            });
            assert_eq!(slots.free.load(Ordering::Acquire), 0);
            assert!(entries.try_recv().is_err());
            for _ in limit..total {
                releases[active.pop().unwrap()].send(()).unwrap();
                active.push(entries.recv_timeout(Duration::from_secs(10)).unwrap());
                assert_eq!(slots.free.load(Ordering::Acquire), 0);
                assert!(entries.try_recv().is_err());
            }
            for worker in active {
                releases[worker].send(()).unwrap();
            }
            for thread in threads {
                thread.join().unwrap();
            }
            assert_eq!(slots.free.load(Ordering::Acquire), limit);
        }
    }
    #[test]
    fn monitor_return_races_never_duplicate_or_lose_a_permit() {
        let _runtime = crate::gc::isolated_runtime();
        let _watchdog = crate::test_sync::Watchdog::new("monitor return race");
        let slots = Arc::new(ExecutionSlots::new(
            1,
            Arc::new(parking::Parking::default()),
        ));
        slots.add_worker();
        let owner = slots.enter(0);
        let gate = Arc::new(std::sync::Barrier::new(2));
        let monitor_slots = slots.clone();
        let monitor_gate = gate.clone();
        let monitor = std::thread::spawn(move || {
            for _ in 0..1024 {
                monitor_gate.wait();
                monitor_slots.monitor();
                monitor_slots.monitor();
                monitor_slots.monitor();
                monitor_gate.wait();
            }
        });
        for _ in 0..1024 {
            blocking_enter();
            gate.wait();
            blocking_exit();
            gate.wait();
            assert_eq!(slots.free.load(Ordering::Acquire), 0);
        }
        monitor.join().unwrap();
        drop(owner);
        assert_eq!(slots.free.load(Ordering::Acquire), 1);
    }

    #[test]
    fn blocking_unwind_restores_the_slot_and_plain_gc_idle_does_not_mark_blocked() {
        let _runtime = crate::gc::isolated_runtime();
        let slots = Arc::new(ExecutionSlots::new(
            1,
            Arc::new(parking::Parking::default()),
        ));
        slots.add_worker();
        let owner = slots.enter(0);
        let _mutator = crate::gc::MutatorRegistration::new();
        let failure = std::panic::catch_unwind(|| {
            // SAFETY: the closure only unwinds, and both native guards restore ownership.
            unsafe { crate::gc::run_blocking(|| panic!("native failure")) };
        });
        assert!(failure.is_err());
        assert!(!blocking_exit());
        // SAFETY: the GC API explicitly supports collection from a foreign idle region.
        let idle = unsafe { crate::gc::IdleMutator::enter() };
        crate::gc::willow_gc_collect();
        drop(idle);
        assert!(!blocking_exit());
        slots.monitor();
        slots.monitor();
        slots.monitor();
        assert_eq!(slots.free.load(Ordering::Acquire), 0);
        drop(owner);
    }
}
