//! Feature-gated relocation research, deliberately disconnected from the production ABI.
//! Stable object identities mediate every access. See the adjacent README.md for the protocol.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, TryLockError};
use std::time::Instant;
use willow_abi::sync::recover_lock;

/// A forwarding word embedded beside the stable object header, or a separate directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Barrier {
    Brooks,
    SideTable,
}

/// References are arena-local identities, never tagged native addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum Value {
    Scalar(u64),
    Reference(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveResult {
    Moved,
    Busy,
    Budget,
    Retired,
}

#[derive(Default)]
struct Phase {
    epoch: u64,
    marking: bool,
}

struct Object {
    payloads: [Option<Box<[Value]>>; 2],
    retired_epoch: Option<u64>,
    retired_at: u64,
    epoch: u64,
}

struct BrooksEntry {
    forward: AtomicUsize,
    body: Mutex<Object>,
}

enum Directory {
    Brooks(Vec<BrooksEntry>),
    SideTable {
        bodies: Vec<Mutex<Object>>,
        forwards: Vec<AtomicUsize>,
    },
}

#[derive(Default)]
struct Counters {
    loads: AtomicU64,
    stores: AtomicU64,
    cas: AtomicU64,
    cas_failures: AtomicU64,
    moved: AtomicU64,
    busy: AtomicU64,
    budget: AtomicU64,
    retired: AtomicU64,
    copied_values: AtomicU64,
    traced_values: AtomicU64,
    root_visits: AtomicU64,
    reclaimed: AtomicU64,
    pins: AtomicUsize,
    pinned_bytes: AtomicUsize,
    peak_pinned_bytes: AtomicUsize,
    longest_pin_ns: AtomicU64,
    move_ns: AtomicU64,
    max_retired_ns: AtomicU64,
}

/// Counts are diagnostic only and never participate in correctness decisions.
#[derive(Debug)]
pub struct Statistics {
    pub loads: u64,
    pub stores: u64,
    pub cas: u64,
    pub cas_failures: u64,
    pub moved: u64,
    pub busy: u64,
    pub budget_failures: u64,
    pub retired_failures: u64,
    pub copied_values: u64,
    pub traced_values: u64,
    pub root_visits: u64,
    pub reclaimed: u64,
    pub pins: usize,
    pub pinned_bytes: usize,
    pub peak_pinned_bytes: usize,
    pub longest_pin_ns: u64,
    pub move_ns: u64,
    pub max_retired_ns: u64,
    pub payload_bytes: usize,
    pub peak_payload_bytes: usize,
    pub metadata_bytes: usize,
    pub reserved_bytes: usize,
    pub peak_reserved_bytes: usize,
}

/// A fixed-capacity arena: every identity is a root until arena destruction.
/// The collector reclaims superseded *physical copies*, never logical identities.
/// This conservative model makes stale stack/frame/interior handles safe without
/// changing compiler layouts. It is not a replacement production collector.
pub struct Heap {
    directory: Directory,
    phase: RwLock<Phase>,
    marked: Vec<AtomicBool>,
    remembered: Vec<AtomicBool>,
    old: Vec<AtomicBool>,
    fields: usize,
    bytes: usize,
    limit: usize,
    metadata: usize,
    used: AtomicUsize,
    peak: AtomicUsize,
    counters: Counters,
    clock: Instant,
}

impl Heap {
    /// Requested storage, including fixed metadata (allocator bookkeeping is external).
    pub fn required_bytes(barrier: Barrier, objects: usize, fields: usize) -> usize {
        Self::metadata_bytes(barrier, objects)
            .checked_add(
                objects
                    .checked_mul(fields)
                    .and_then(|n| n.checked_mul(size_of::<Value>()))
                    .expect("payload size"),
            )
            .expect("arena size")
    }

    fn metadata_bytes(barrier: Barrier, objects: usize) -> usize {
        let entry = match barrier {
            Barrier::Brooks => size_of::<BrooksEntry>(),
            Barrier::SideTable => size_of::<Mutex<Object>>() + size_of::<AtomicUsize>(),
        };
        size_of::<Self>()
            .checked_add(
                objects
                    .checked_mul(entry + 3 * size_of::<AtomicBool>())
                    .expect("metadata size"),
            )
            .expect("metadata size")
    }

    pub fn new(barrier: Barrier, objects: usize, fields: usize, limit: usize) -> Self {
        assert!(
            objects > 0 && fields > 0,
            "nonempty research arena required"
        );
        let bytes = fields
            .checked_mul(size_of::<Value>())
            .expect("payload size");
        let metadata = Self::metadata_bytes(barrier, objects);
        let used = Self::required_bytes(barrier, objects, fields);
        assert!(
            used <= limit,
            "initial arena exceeds hard reservation budget"
        );
        let object = || {
            Mutex::new(Object {
                payloads: [
                    Some(vec![Value::Scalar(0); fields].into_boxed_slice()),
                    None,
                ],
                retired_epoch: None,
                retired_at: 0,
                epoch: 0,
            })
        };
        let directory = match barrier {
            Barrier::Brooks => Directory::Brooks(
                (0..objects)
                    .map(|_| BrooksEntry {
                        forward: AtomicUsize::new(0),
                        body: object(),
                    })
                    .collect(),
            ),
            Barrier::SideTable => Directory::SideTable {
                bodies: (0..objects).map(|_| object()).collect(),
                forwards: (0..objects).map(|_| AtomicUsize::new(0)).collect(),
            },
        };
        Self {
            directory,
            phase: RwLock::new(Phase::default()),
            marked: (0..objects).map(|_| AtomicBool::new(false)).collect(),
            remembered: (0..objects).map(|_| AtomicBool::new(false)).collect(),
            old: (0..objects).map(|_| AtomicBool::new(false)).collect(),
            fields,
            bytes,
            limit,
            metadata,
            used: AtomicUsize::new(used),
            peak: AtomicUsize::new(used),
            counters: Counters::default(),
            clock: Instant::now(),
        }
    }

    pub fn objects(&self) -> usize {
        self.marked.len()
    }

    fn entry(&self, id: usize) -> (&Mutex<Object>, &AtomicUsize) {
        match &self.directory {
            Directory::Brooks(entries) => (&entries[id].body, &entries[id].forward),
            Directory::SideTable { bodies, forwards } => (&bodies[id], &forwards[id]),
        }
    }

    fn validate(&self, id: usize, field: usize, value: Value) {
        assert!(
            id < self.objects() && field < self.fields,
            "invalid handle or offset"
        );
        if let Value::Reference(target) = value {
            assert!(target < self.objects(), "foreign reference");
        }
    }

    pub fn load(&self, id: usize, field: usize) -> Value {
        #[cfg(test)]
        tests::checkpoint(tests::Point::LoadGate);
        let (body, forward) = self.entry(id);
        let object = recover_lock(body.lock());
        let slot = forward.load(Ordering::Acquire);
        self.counters.loads.fetch_add(1, Ordering::Relaxed);
        object.payloads[slot].as_ref().expect("current copy")[field]
    }

    fn barrier(&self, phase: &Phase, id: usize, previous: Value, next: Value) {
        if phase.marking
            && let Value::Reference(target) = previous
        {
            self.marked[target].store(true, Ordering::Release);
        }
        if self.old[id].load(Ordering::Acquire) && matches!(next, Value::Reference(_)) {
            // Conservative cards stay dirty until the next root finalization.
            self.remembered[id].store(true, Ordering::Release);
        }
    }

    pub fn store(&self, id: usize, field: usize, value: Value) {
        self.validate(id, field, value);
        let phase = recover_lock(self.phase.read());
        #[cfg(test)]
        tests::checkpoint(tests::Point::StoreGate);
        let (body, forward) = self.entry(id);
        let mut object = recover_lock(body.lock());
        let slot = forward.load(Ordering::Acquire);
        let payload = object.payloads[slot].as_mut().expect("current copy");
        self.barrier(&phase, id, payload[field], value);
        payload[field] = value;
        #[cfg(test)]
        tests::checkpoint(tests::Point::Written);
        self.counters.stores.fetch_add(1, Ordering::Relaxed);
    }

    /// Strong CAS; the value comparison and replacement are one object critical section.
    pub fn compare_exchange(
        &self,
        id: usize,
        field: usize,
        expected: Value,
        next: Value,
    ) -> Result<Value, Value> {
        self.validate(id, field, next);
        let phase = recover_lock(self.phase.read());
        #[cfg(test)]
        tests::checkpoint(tests::Point::CasGate);
        let (body, forward) = self.entry(id);
        let mut object = recover_lock(body.lock());
        let slot = forward.load(Ordering::Acquire);
        let payload = object.payloads[slot].as_mut().expect("current copy");
        self.counters.cas.fetch_add(1, Ordering::Relaxed);
        let previous = payload[field];
        if previous == expected {
            self.barrier(&phase, id, previous, next);
            payload[field] = next;
            #[cfg(test)]
            tests::checkpoint(tests::Point::Written);
            Ok(previous)
        } else {
            self.counters.cas_failures.fetch_add(1, Ordering::Relaxed);
            Err(previous)
        }
    }

    /// Try once, never wait for a mutator or pin. A failed attempt leaves R2-style
    /// stable storage in place. Callers choose whether/when to try again.
    pub fn evacuate(&self, id: usize, promote: bool) -> MoveResult {
        let started = Instant::now();
        let phase = match self.phase.try_read() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return self.failed(MoveResult::Busy),
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        #[cfg(test)]
        tests::checkpoint(tests::Point::EvacuationGate);
        let (body, forward) = self.entry(id);
        let mut object = match body.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return self.failed(MoveResult::Busy),
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if object.retired_epoch.is_some() {
            return self.failed(MoveResult::Retired);
        }
        let epoch = object
            .epoch
            .checked_add(1)
            .expect("relocation epoch overflow");
        let previous = self.used.load(Ordering::Acquire);
        let Some(next) = previous
            .checked_add(self.bytes)
            .filter(|next| *next <= self.limit)
        else {
            return self.failed(MoveResult::Budget);
        };
        if self
            .used
            .compare_exchange(previous, next, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.failed(MoveResult::Busy);
        }
        self.peak.fetch_max(next, Ordering::Relaxed);
        let source = forward.load(Ordering::Acquire);
        let target = 1 - source;
        let copied = object.payloads[source]
            .as_ref()
            .expect("source copy")
            .clone();
        if promote {
            self.old[id].store(true, Ordering::Release);
            if phase.marking {
                self.marked[id].store(true, Ordering::Release);
            }
            for value in copied.iter() {
                if let Value::Reference(child) = *value {
                    self.remembered[id].store(true, Ordering::Release);
                    if phase.marking {
                        self.marked[child].store(true, Ordering::Release);
                    }
                }
            }
            self.counters
                .traced_values
                .fetch_add(self.fields as u64, Ordering::Relaxed);
        }
        object.payloads[target] = Some(copied);
        object.epoch = epoch;
        object.retired_epoch = Some(object.epoch);
        // The release publication is after payload initialization and mark/card transfer.
        forward.store(target, Ordering::Release);
        #[cfg(test)]
        tests::checkpoint(tests::Point::Forwarded);
        self.counters.moved.fetch_add(1, Ordering::Relaxed);
        self.counters
            .copied_values
            .fetch_add(self.fields as u64, Ordering::Relaxed);
        self.counters
            .move_ns
            .fetch_add(nanos(started), Ordering::Relaxed);
        object.retired_at = self.now();
        MoveResult::Moved
    }

    fn failed(&self, result: MoveResult) -> MoveResult {
        match result {
            MoveResult::Busy => &self.counters.busy,
            MoveResult::Budget => &self.counters.budget,
            MoveResult::Retired => &self.counters.retired,
            MoveResult::Moved => unreachable!(),
        }
        .fetch_add(1, Ordering::Relaxed);
        result
    }

    /// The object gate is its quiescent boundary. No payload pointer escapes it
    /// except a pin lease, which holds the same gate. No reader can span this free.
    pub fn reclaim(&self, id: usize) -> bool {
        let (body, forward) = self.entry(id);
        let mut object = match body.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return false,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if object.retired_epoch.take().is_none() {
            return false;
        }
        let slot = forward.load(Ordering::Acquire);
        object.payloads[1 - slot] = None;
        #[cfg(test)]
        tests::checkpoint(tests::Point::Reclaimed);
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
        self.counters.reclaimed.fetch_add(1, Ordering::Relaxed);
        self.counters.max_retired_ns.fetch_max(
            self.now().saturating_sub(object.retired_at),
            Ordering::Relaxed,
        );
        true
    }

    fn now(&self) -> u64 {
        nanos(self.clock)
    }

    /// Begin a conservative mark epoch. This research phase transition excludes
    /// stores, promotion and pins; it is explicitly a stop, not a pauseless claim.
    pub fn begin_mark(&self) -> u64 {
        #[cfg(test)]
        tests::checkpoint(tests::Point::BeginMarkAttempt);
        let mut phase = recover_lock(self.phase.write());
        assert!(!phase.marking, "nested mark");
        phase.epoch = phase.epoch.checked_add(1).expect("mark epoch overflow");
        phase.marking = true;
        for mark in &self.marked {
            mark.store(false, Ordering::Release);
        }
        #[cfg(test)]
        tests::checkpoint(tests::Point::MarkActive);
        phase.epoch
    }

    /// Every registered identity is a root. Finalization therefore marks identities
    /// and consumes cards in O(objects), without redundantly scanning all payloads.
    /// The phase writer excludes stores, pins and promotion during this transition.
    pub fn finish_mark(&self) {
        #[cfg(test)]
        tests::checkpoint(tests::Point::FinishMarkAttempt);
        let mut phase = recover_lock(self.phase.write());
        assert!(phase.marking, "mark not active");
        for id in 0..self.objects() {
            self.marked[id].store(true, Ordering::Release);
            self.remembered[id].store(false, Ordering::Release);
        }
        self.counters
            .root_visits
            .fetch_add(self.objects() as u64, Ordering::Relaxed);
        phase.marking = false;
        #[cfg(test)]
        tests::checkpoint(tests::Point::MarkFinished);
    }

    pub fn is_marked(&self, id: usize) -> bool {
        self.marked[id].load(Ordering::Acquire)
    }
    pub fn is_remembered(&self, id: usize) -> bool {
        self.remembered[id].load(Ordering::Acquire)
    }
    pub fn is_old(&self, id: usize) -> bool {
        self.old[id].load(Ordering::Acquire)
    }

    /// A pin owns the object gate and a phase lease. The owner thread, epoch and
    /// reason are explicit; Drop releases it, including during unwinding.
    pub fn pin(&self, id: usize, reason: PinReason) -> PinLease<'_> {
        let phase = recover_lock(self.phase.read());
        #[cfg(test)]
        tests::checkpoint(tests::Point::PinGate);
        let (body, forward) = self.entry(id);
        let object = recover_lock(body.lock());
        let slot = forward.load(Ordering::Acquire);
        self.counters.pins.fetch_add(1, Ordering::Relaxed);
        let bytes = self
            .counters
            .pinned_bytes
            .fetch_add(self.bytes, Ordering::Relaxed)
            + self.bytes;
        self.counters
            .peak_pinned_bytes
            .fetch_max(bytes, Ordering::Relaxed);
        PinLease {
            heap: self,
            id,
            slot,
            object,
            phase,
            started: Instant::now(),
            owner: std::thread::current().id(),
            reason,
        }
    }

    pub fn statistics(&self) -> Statistics {
        let c = &self.counters;
        Statistics {
            loads: c.loads.load(Ordering::Relaxed),
            stores: c.stores.load(Ordering::Relaxed),
            cas: c.cas.load(Ordering::Relaxed),
            cas_failures: c.cas_failures.load(Ordering::Relaxed),
            moved: c.moved.load(Ordering::Relaxed),
            busy: c.busy.load(Ordering::Relaxed),
            budget_failures: c.budget.load(Ordering::Relaxed),
            retired_failures: c.retired.load(Ordering::Relaxed),
            copied_values: c.copied_values.load(Ordering::Relaxed),
            traced_values: c.traced_values.load(Ordering::Relaxed),
            root_visits: c.root_visits.load(Ordering::Relaxed),
            reclaimed: c.reclaimed.load(Ordering::Relaxed),
            pins: c.pins.load(Ordering::Relaxed),
            pinned_bytes: c.pinned_bytes.load(Ordering::Relaxed),
            peak_pinned_bytes: c.peak_pinned_bytes.load(Ordering::Relaxed),
            longest_pin_ns: c.longest_pin_ns.load(Ordering::Relaxed),
            move_ns: c.move_ns.load(Ordering::Relaxed),
            max_retired_ns: c.max_retired_ns.load(Ordering::Relaxed),
            payload_bytes: self.used.load(Ordering::Acquire) - self.metadata,
            peak_payload_bytes: self.peak.load(Ordering::Relaxed) - self.metadata,
            metadata_bytes: self.metadata,
            reserved_bytes: self.used.load(Ordering::Acquire),
            peak_reserved_bytes: self.peak.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinReason {
    Ffi,
    Interior,
    NativeArray,
    String,
    Dispatch,
    Specialized,
}

/// Thread-confined exclusive native loan. Addresses are valid only until Drop.
/// Foreign code may read Values; writes must use `store` so SATB/cards are retained.
/// No managed call, reentrant pin or mark transition is allowed while holding it.
pub struct PinLease<'a> {
    heap: &'a Heap,
    id: usize,
    slot: usize,
    object: MutexGuard<'a, Object>,
    phase: RwLockReadGuard<'a, Phase>,
    started: Instant,
    owner: std::thread::ThreadId,
    reason: PinReason,
}

impl PinLease<'_> {
    pub fn owner(&self) -> std::thread::ThreadId {
        self.owner
    }
    pub fn reason(&self) -> PinReason {
        self.reason
    }
    pub fn epoch(&self) -> u64 {
        self.object.epoch
    }
    pub fn mark_epoch(&self) -> u64 {
        self.phase.epoch
    }
    pub fn values(&self) -> &[Value] {
        self.object.payloads[self.slot]
            .as_ref()
            .expect("pinned copy")
    }
    pub fn store(&mut self, field: usize, next: Value) {
        self.heap.validate(self.id, field, next);
        let payload = self.object.payloads[self.slot]
            .as_mut()
            .expect("pinned copy");
        self.heap
            .barrier(&self.phase, self.id, payload[field], next);
        payload[field] = next;
        #[cfg(test)]
        tests::checkpoint(tests::Point::Written);
    }
}

impl Drop for PinLease<'_> {
    fn drop(&mut self) {
        self.heap.counters.pins.fetch_sub(1, Ordering::Relaxed);
        self.heap
            .counters
            .pinned_bytes
            .fetch_sub(self.heap.bytes, Ordering::Relaxed);
        self.heap
            .counters
            .longest_pin_ns
            .fetch_max(nanos(self.started), Ordering::Relaxed);
    }
}

fn nanos(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests;
