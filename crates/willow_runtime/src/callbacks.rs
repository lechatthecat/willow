//! Retained, owned callbacks dispatched by a selected Willow scheduler.
//!
//! Registration is a mutator operation. Foreign threads receive only native
//! tokens, values and completion handles. A queue owns one ordinary scheduler
//! task; the host drives that scheduler as usual and shuts the queue down before
//! ending its drive. No callback syntax or legacy bridge ABI is changed here.
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::native_frame::{NativeFrameSpec, NativeTaskFrame};
use willow_abi::callback::{self as abi, Descriptor, Status, Token as Identity};
use willow_abi::sync::recover_lock;
use willow_abi::{NativeFrameLayout, SlotKind};

mod storage;
#[cfg(test)]
mod tests;
pub mod wire;
use storage::{Queue, Slots};

/// Native-owned wire values. Cloning strings/bytes copies their storage; no
/// managed borrow or address is encoded in these variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Unit,
    I64(i64),
    String(String),
    Bytes(Vec<u8>),
}
impl Value {
    pub fn schema(&self) -> u32 {
        match self {
            Self::Unit => abi::UNIT,
            Self::I64(_) => abi::I64,
            Self::String(_) => abi::STRING,
            Self::Bytes(_) => abi::BYTES,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub status: Status,
    pub message: String,
}
impl From<Status> for Failure {
    fn from(status: Status) -> Self {
        Self {
            status,
            message: String::new(),
        }
    }
}
fn failed(message: &str) -> Failure {
    // Diagnostics are bounded and printable; native panic payloads never cross
    // the ABI. Preserve Unicode while removing controls (including terminal ESC).
    Failure {
        status: Status::CallbackFailed,
        message: message
            .chars()
            .filter(|c| !c.is_control())
            .take(1024)
            .collect(),
    }
}

/// Available only during scheduler dispatch. Adapters reload the environment
/// after every safepoint and root any managed temporaries they create.
pub struct Environment<'a> {
    root: &'a crate::gc::CallbackRoot,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl Environment<'_> {
    pub fn load(&self) -> *mut u8 {
        self.root.load()
    }
}

/// Adapter code is static; managed captures live in the registered environment.
pub type Invoke = unsafe fn(&Environment<'_>, Value) -> Result<Value, String>;
struct Entry {
    root: crate::gc::CallbackRoot,
    descriptor: Descriptor,
    invoke: Invoker,
}
#[derive(Clone, Copy)]
enum Invoker {
    Rust(Invoke),
    Wire(wire::Invoke),
}
struct Registration {
    entry: Arc<Entry>,
    owned: bool,
    open: bool,
    in_flight: usize,
}
struct Job {
    token: Identity,
    entry: Arc<Entry>,
    value: Value,
    completion: Arc<Completion>,
}
enum Progress {
    Queued(Identity),
    Running,
    Done(Result<Value, Failure>),
    Consumed,
}
struct Completion {
    progress: Mutex<Progress>,
    changed: Condvar,
}
struct State {
    stopped: bool,
    entries: Slots<Registration>,
    queue: Queue<Job>,
    running: usize,
    admitted: u64,
    released: u64,
    dispatched: u64,
}
struct Core {
    owner: &'static crate::runtime::Runtime,
    identity: u64,
    task: AtomicU64,
    state: Mutex<State>,
    idle: Condvar,
}
/// Owned-resource counts independent of collector timing.
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub roots: usize,
    pub slots: usize,
    pub queued: usize,
    pub running: usize,
    pub admitted: u64,
    pub released: u64,
    pub dispatched: u64,
}
/// Owns admission to one bounded queue. Drop closes it. The host keeps driving
/// its selected scheduler until shutdown; tokens may safely outlive this owner.
pub struct Scheduler {
    core: Arc<Core>,
}
static NEXT_SCHEDULER: AtomicU64 = AtomicU64::new(1);
impl Scheduler {
    pub fn new(capacity: usize) -> Result<Self, Status> {
        if !crate::gc::callback_mutator_registered() {
            return Err(Status::InvalidContext);
        }
        if capacity == 0 || capacity > u32::MAX as usize {
            return Err(Status::QueueFull);
        }
        let identity = NEXT_SCHEDULER
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Status::ResourceExhausted)?;
        let core = Arc::new(Core {
            owner: crate::runtime::current(),
            identity,
            task: AtomicU64::new(0),
            state: Mutex::new(State {
                stopped: false,
                entries: Slots::default(),
                queue: Queue::new(capacity),
                running: 0,
                admitted: 0,
                released: 0,
                dispatched: 0,
            }),
            idle: Condvar::new(),
        });
        let frame = NativeTaskFrame::<Dispatcher>::allocate().ok_or(Status::ResourceExhausted)?;
        frame.store_native(0, Box::into_raw(Box::new(Arc::clone(&core))));
        // SAFETY: this poll/cancel pair owns the initialized nonmoving frame.
        // Publish the ID before the scheduler can run either callback.
        unsafe {
            crate::scheduler::spawn_global_task_initialized(
                poll,
                frame.as_raw(),
                Some(cancel),
                |id| core.task.store(id, Ordering::Release),
            );
        }
        Ok(Self { core })
    }
    pub fn descriptor(&self, argument: u32, result: u32, capability: u32) -> Descriptor {
        Descriptor {
            revision: abi::REVISION,
            argument,
            result,
            capability,
            scheduler: self.core.identity,
        }
    }
    /// Register on the selected mutator.
    ///
    /// # Safety
    /// The environment is null or a live managed payload in this runtime, rooted
    /// through registration. The adapter obeys Willow root/safepoint and panic
    /// return rules, retains no raw managed pointers, and remains callable until
    /// final token and invocation release. Rust unwind is contained by dispatch.
    pub unsafe fn register(
        &self,
        descriptor: Descriptor,
        environment: *mut u8,
        invoke: Invoke,
    ) -> Result<Token, Status> {
        self.register_inner(descriptor, environment, Invoker::Rust(invoke))
    }
    fn register_inner(
        &self,
        descriptor: Descriptor,
        environment: *mut u8,
        invoke: Invoker,
    ) -> Result<Token, Status> {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        if !std::ptr::eq(self.core.owner, crate::runtime::current())
            || !crate::gc::callback_mutator_registered()
        {
            return Err(Status::InvalidContext);
        }
        if !valid_descriptor(descriptor, self.core.identity) {
            return Err(Status::SchemaMismatch);
        }
        let entry = Arc::new(Entry {
            root: crate::gc::CallbackRoot::new(environment),
            descriptor,
            invoke,
        });
        let mut state = recover_lock(self.core.state.lock());
        if state.stopped {
            return Err(Status::RuntimeStopped);
        }
        let id = state.entries.insert(Registration {
            entry,
            owned: true,
            open: true,
            in_flight: 0,
        })?;
        Ok(Token {
            lease: Arc::new(Lease {
                core: Arc::clone(&self.core),
                id,
                descriptor,
            }),
        })
    }
    /// Copied identities confer no ownership. Validate before accessing a root.
    pub fn request(
        &self,
        token: Identity,
        descriptor: Descriptor,
        value: Value,
    ) -> Result<Request, Status> {
        self.core.submit(token, descriptor, value, abi::REQUEST)
    }
    pub fn notify(&self, token: Identity, descriptor: Descriptor, value: Value) -> Status {
        match self.core.submit(token, descriptor, value, abi::NOTIFY) {
            Ok(request) => {
                request.into_notification();
                Status::Accepted
            }
            Err(status) => status,
        }
    }
    pub fn stop(&self) {
        self.core.stop();
    }
    pub fn shutdown(&self) -> Status {
        self.stop();
        self.core.wait_idle()
    }
    pub fn snapshot(&self) -> Snapshot {
        self.core.snapshot()
    }
}
impl Drop for Scheduler {
    fn drop(&mut self) {
        self.stop();
    }
}
fn valid_descriptor(d: Descriptor, scheduler: u64) -> bool {
    d.revision == abi::REVISION
        && d.scheduler == scheduler
        && d.argument <= abi::BYTES
        && d.result <= abi::BYTES
        && (d.capability == abi::REQUEST || (d.capability == abi::NOTIFY && d.result == abi::UNIT))
}
struct Lease {
    core: Arc<Core>,
    id: Identity,
    descriptor: Descriptor,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let retired = {
            let mut state = recover_lock(self.core.state.lock());
            if let Some(entry) = state.entries.get_mut(self.id) {
                entry.owned = false;
                entry.open = false;
            }
            retire(&mut state, self.id)
        };
        drop(retired);
    }
}
/// Clones share an ownership lease; final drop closes admission. An admitted
/// job keeps its slot and root alive until its own final cleanup.
#[derive(Clone)]
pub struct Token {
    lease: Arc<Lease>,
}
impl Token {
    pub fn identity(&self) -> Identity {
        self.lease.id
    }
    pub fn descriptor(&self) -> Descriptor {
        self.lease.descriptor
    }
    pub fn close(&self) -> Status {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let mut state = recover_lock(self.lease.core.state.lock());
        if let Some(entry) = state.entries.get_mut(self.identity()) {
            entry.open = false;
            Status::Closed
        } else {
            Status::InvalidCallback
        }
    }
    pub fn request(&self, value: Value) -> Result<Request, Status> {
        self.lease
            .core
            .submit(self.identity(), self.descriptor(), value, abi::REQUEST)
    }
    pub fn notify(&self, value: Value) -> Status {
        match self
            .lease
            .core
            .submit(self.identity(), self.descriptor(), value, abi::NOTIFY)
        {
            Ok(request) => {
                request.into_notification();
                Status::Accepted
            }
            Err(status) => status,
        }
    }
}
/// Poll consumes completion once. Drop cancels queued work or discards a
/// running callback's result after that callback performs normal cleanup.
pub struct Request {
    core: Arc<Core>,
    completion: Arc<Completion>,
    cancel_on_drop: bool,
}
impl Request {
    fn into_notification(mut self) {
        self.cancel_on_drop = false;
    }
    pub fn poll(&self) -> Result<Value, Failure> {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let mut progress = recover_lock(self.completion.progress.lock());
        match &*progress {
            Progress::Queued(_) | Progress::Running => Err(Status::Pending.into()),
            Progress::Consumed => Err(Status::Consumed.into()),
            Progress::Done(_) => {
                let Progress::Done(result) = std::mem::replace(&mut *progress, Progress::Consumed)
                else {
                    unreachable!()
                };
                result
            }
        }
    }
    pub fn cancel(&self) -> bool {
        self.core.cancel_request(&self.completion)
    }
    pub fn wait(&self) -> Result<Value, Failure> {
        if cannot_wait() {
            return Err(Status::WouldBlock.into());
        }
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let mut progress = recover_lock(self.completion.progress.lock());
        while matches!(*progress, Progress::Queued(_) | Progress::Running) {
            progress = recover_lock(self.completion.changed.wait(progress));
        }
        drop(progress);
        self.poll()
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.cancel();
        }
    }
}
fn cannot_wait() -> bool {
    crate::scheduler::willow_sched_current_task() != 0 || crate::gc::callback_mutator_registered()
}
fn retire(state: &mut State, id: Identity) -> Option<Registration> {
    if state
        .entries
        .get(id)
        .is_some_and(|e| !e.owned && e.in_flight == 0)
    {
        state.entries.remove(id)
    } else {
        None
    }
}
fn release_job(state: &mut State, id: Identity) -> Option<Registration> {
    state
        .entries
        .get_mut(id)
        .expect("admitted callback retains its slot")
        .in_flight -= 1;
    state.released += 1;
    retire(state, id)
}
impl Core {
    fn wake(&self) {
        crate::scheduler::wake_callback_task(self.owner, self.task.load(Ordering::Acquire));
    }
    fn submit(
        self: &Arc<Self>,
        id: Identity,
        descriptor: Descriptor,
        value: Value,
        capability: u32,
    ) -> Result<Request, Status> {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let completion = Arc::new(Completion {
            progress: Mutex::new(Progress::Running),
            changed: Condvar::new(),
        });
        {
            let mut state = recover_lock(self.state.lock());
            let registration = state.entries.get(id).ok_or(Status::InvalidCallback)?;
            if descriptor != registration.entry.descriptor
                || descriptor.capability != capability
                || value.schema() != descriptor.argument
            {
                return Err(Status::SchemaMismatch);
            }
            if state.stopped {
                return Err(Status::RuntimeStopped);
            }
            if !registration.open {
                return Err(Status::Closed);
            }
            if state.queue.full() {
                return Err(Status::QueueFull);
            }
            let entry = Arc::clone(&registration.entry);
            let queued = state.queue.push(Job {
                token: id,
                entry,
                value,
                completion: Arc::clone(&completion),
            })?;
            state
                .entries
                .get_mut(id)
                .expect("validated callback")
                .in_flight += 1;
            state.admitted += 1;
            *recover_lock(completion.progress.lock()) = Progress::Queued(queued);
        }
        self.wake();
        Ok(Request {
            core: Arc::clone(self),
            completion,
            cancel_on_drop: true,
        })
    }
    fn cancel_request(&self, completion: &Completion) -> bool {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let (job, retired) = {
            let mut state = recover_lock(self.state.lock());
            let mut progress = recover_lock(completion.progress.lock());
            let job = match *progress {
                Progress::Queued(id) => state.queue.remove(id),
                Progress::Running => None,
                Progress::Done(_) | Progress::Consumed => return false,
            };
            *progress = Progress::Done(Err(Status::Cancelled.into()));
            completion.changed.notify_all();
            let retired = job
                .as_ref()
                .and_then(|job| release_job(&mut state, job.token));
            (job, retired)
        };
        drop((job, retired));
        true
    }
    fn stop(&self) {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        {
            recover_lock(self.state.lock()).stopped = true;
        }
        loop {
            let item = {
                let mut state = recover_lock(self.state.lock());
                state.queue.pop().map(|job| {
                    *recover_lock(job.completion.progress.lock()) =
                        Progress::Done(Err(Status::RuntimeStopped.into()));
                    job.completion.changed.notify_all();
                    let retired = release_job(&mut state, job.token);
                    (job, retired)
                })
            };
            if item.is_none() {
                break;
            }
            drop(item);
        }
        self.wake();
    }
    fn wait_idle(&self) -> Status {
        if cannot_wait() {
            return Status::WouldBlock;
        }
        let mut state = recover_lock(self.state.lock());
        while state.running != 0 {
            state = recover_lock(self.idle.wait(state));
        }
        Status::Closed
    }
    fn snapshot(&self) -> Snapshot {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let state = recover_lock(self.state.lock());
        Snapshot {
            roots: state.entries.len,
            slots: state.entries.len,
            queued: state.queue.len(),
            running: state.running,
            admitted: state.admitted,
            released: state.released,
            dispatched: state.dispatched,
        }
    }
}
struct Dispatcher;
impl NativeFrameSpec for Dispatcher {
    const LAYOUT: NativeFrameLayout<'static> = NativeFrameLayout::new(&[SlotKind::NativePtr]);
    const NAME: &'static str = "retained callback dispatcher";
}
#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn poll(raw: *mut c_void) -> i32 {
    // SAFETY: Scheduler::new registers only this matching frame/poll/cancel pair.
    let frame = unsafe { NativeTaskFrame::<Dispatcher>::from_raw(raw) };
    // SAFETY: frame owns the Arc until this task completes or is cancelled.
    let core = unsafe { &*frame.load_native::<Arc<Core>>(0) };
    let job = {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        let mut state = recover_lock(core.state.lock());
        if state.stopped {
            None
        } else {
            state.queue.pop().inspect(|job| {
                *recover_lock(job.completion.progress.lock()) = Progress::Running;
                state.running += 1;
                state.dispatched += 1;
            })
        }
    };
    if let Some(job) = job {
        let result = dispatch(&job.entry, job.value);
        let retired = {
            let _no_preempt = crate::preempt::NoPreemptGuard::enter();
            let mut state = recover_lock(core.state.lock());
            let mut progress = recover_lock(job.completion.progress.lock());
            if matches!(*progress, Progress::Running) {
                *progress = Progress::Done(result);
            }
            state.running -= 1;
            let retired = release_job(&mut state, job.token);
            job.completion.changed.notify_all();
            core.idle.notify_all();
            retired
        };
        drop((retired, job.entry));
        core.wake();
        return crate::task::RUNTIME_POLL_PENDING;
    }
    let stopped = {
        let _no_preempt = crate::preempt::NoPreemptGuard::enter();
        recover_lock(core.state.lock()).stopped
    };
    if stopped {
        // SAFETY: exclusive terminal poll takes the frame box exactly once.
        unsafe {
            drop(Box::from_raw(frame.take_native::<Arc<Core>>(0)));
        }
        crate::task::RUNTIME_POLL_READY
    } else {
        crate::task::RUNTIME_POLL_PENDING
    }
}
#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn cancel(raw: *mut c_void) {
    // SAFETY: scheduler serializes cancellation and poll for the matching frame.
    let frame = unsafe { NativeTaskFrame::<Dispatcher>::from_raw(raw) };
    let raw = frame.take_native::<Arc<Core>>(0);
    if !raw.is_null() {
        // SAFETY: take_native transferred the uniquely owned box.
        let core = unsafe { Box::from_raw(raw) };
        core.stop();
    }
}
fn dispatch(entry: &Entry, value: Value) -> Result<Value, Failure> {
    let environment = Environment {
        root: &entry.root,
        _thread: std::marker::PhantomData,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _roots = crate::gc::NativeGcScope::enter();
        // SAFETY: registration binds this adapter to its live rooted environment.
        unsafe {
            match entry.invoke {
                Invoker::Rust(invoke) => invoke(&environment, value),
                Invoker::Wire(invoke) => wire::invoke_adapter(invoke, &environment, value),
            }
        }
    }));
    let outcome = match result {
        Ok(Ok(value)) if value.schema() == entry.descriptor.result => Ok(value),
        Ok(Ok(_)) => Err(Status::SchemaMismatch.into()),
        Ok(Err(message)) => Err(failed(&message)),
        Err(payload) => {
            // A second panic while destroying the panic payload is a fatal
            // double panic, like Rust unwinding. Do not leak arbitrary payloads.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload))).is_err() {
                crate::failure::fatal_invariant("callback panic payload destructor panicked");
            }
            Err(failed("Rust callback panicked"))
        }
    };
    let mut language_error = None;
    while crate::panic_context::willow_panic_active() != 0 {
        crate::panic_context::willow_panic_enter_defer();
        let info = crate::panic_context::willow_panic_recover();
        if !info.is_null() {
            // SAFETY: recover retains the PanicInfo until matching release.
            language_error = Some(failed(unsafe {
                crate::panic_context::panic_info_message(info)
            }));
            crate::panic_context::willow_panic_release_recovered(info);
        }
        crate::panic_context::willow_panic_leave_defer();
    }
    language_error.map_or(outcome, Err)
}
