//! Explicit, owner-driven Future/Task adapters. No implicit async runtime is created.
//!
//! An executor is pinned to its creating thread. Its notification callback must
//! enqueue owner work, never poll recursively. Local factories execute there;
//! Send factories additionally prove the concrete future's Send bound. Handles
//! and Wakers contain native identities only. Drive queued work until idle, and
//! destroy the executor on its owner before stopping that event loop. A poll
//! that never returns cannot be forcibly cancelled or shut down.
use crate::callbacks::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use storage::{Queue, Slots};
use willow_abi::callback::Token;
use willow_abi::future_task::{Descriptor, LOCAL, REVISION, SEND, Status};
use willow_abi::sync::recover_lock;

mod storage;
mod subscription;
pub use subscription::{CompletionSource, TaskFuture};
#[cfg(test)]
mod tests;
pub mod wire;

type NativeFuture = Pin<Box<dyn Future<Output = Result<Value, String>>>>;
/// A terminal value is transferred once; a second poll returns InvalidState.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Ready(Value),
    Failed(String),
    Cancelled,
    InvalidState,
    InvalidHandle,
}
impl Outcome {
    pub fn status(&self) -> Status {
        match self {
            Self::Pending => Status::Pending,
            Self::Ready(_) => Status::Ready,
            Self::Failed(_) => Status::Failed,
            Self::Cancelled => Status::Cancelled,
            Self::InvalidState => Status::InvalidState,
            Self::InvalidHandle => Status::InvalidHandle,
        }
    }
}

// Contain user factories, polls and destructors independently. A panic while
// destroying a panic payload is a second panic and follows the fatal policy.
fn contained<T>(f: impl FnOnce() -> T) -> Result<T, ()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|payload| {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload))).is_err() {
            crate::failure::fatal_invariant("second panic in Rust task adapter cleanup");
        }
    })
}
thread_local! { static NOTIFYING: Cell<bool> = const { Cell::new(false) }; }
fn notify(f: impl FnOnce()) {
    let previous = NOTIFYING.replace(true);
    let result = contained(f);
    NOTIFYING.set(previous);
    if result.is_err() {
        crate::failure::fatal_invariant("Rust task adapter notification panicked");
    }
}
struct Control {
    queued: Option<Token>,
    polling: bool,
    terminal: bool,
    cancelled: bool,
    released: bool,
}
struct State {
    stopped: bool,
    controls: Slots<Control>,
    queue: Queue<Token>,
    counts: crate::observation::Value<[usize; 3]>, // wakes, insertions, polls
}
struct Core {
    state: Mutex<State>,
    notify: Box<dyn Fn() + Send + Sync>,
}
impl Core {
    fn signal(&self, id: Token, cancel: bool, release: bool) -> bool {
        let queued = {
            let mut state = recover_lock(self.state.lock());
            if state.stopped {
                return false;
            }
            state.counts.observe_mut(|n| n[0] += 1);
            let Some(control) = state.controls.get_mut(id) else {
                return false;
            };
            if control.released {
                return false;
            }
            control.cancelled |= cancel;
            control.released |= release;
            if (control.terminal && !release) || control.queued.is_some() {
                return false;
            }
            let node = state
                .queue
                .push(id)
                .expect("one notification per allocated future");
            state.controls.get_mut(id).expect("live control").queued = Some(node);
            state.counts.observe_mut(|n| n[1] += 1);
            true
        };
        if queued {
            notify(|| (self.notify)());
        }
        queued
    }
}
struct WakeControl {
    core: Weak<Core>,
    id: Token,
}
impl Wake for WakeControl {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(core) = self.core.upgrade() {
            core.signal(self.id, false, false);
        }
    }
}
struct Lease {
    core: Arc<Core>,
    id: Token,
    descriptor: Descriptor,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.core.signal(self.id, true, true);
    }
}
/// Clones share ownership. Dropping the last clone requests owner-thread cleanup.
#[derive(Clone)]
pub struct Handle {
    lease: Arc<Lease>,
}
impl Handle {
    pub fn identity(&self) -> Token {
        self.lease.id
    }
    pub fn descriptor(&self) -> Descriptor {
        self.lease.descriptor
    }
    pub fn cancel(&self) {
        self.lease.core.signal(self.lease.id, true, false);
    }
    pub fn waker(&self) -> Waker {
        Waker::from(Arc::new(WakeControl {
            core: Arc::downgrade(&self.lease.core),
            id: self.lease.id,
        }))
    }
}
struct Entry {
    future: Option<NativeFuture>,
    failed: bool,
}
fn key(id: Token) -> u64 {
    (u64::from(id.generation) << 32) | u64::from(id.slot)
}
/// Explicit owner executor; !Send and !Sync, including for Send futures.
/// Each admitted future costs one entry and at most one queued notification.
pub struct Executor {
    core: Arc<Core>,
    entries: RefCell<HashMap<u64, Entry>>,
    wire_handles: Mutex<HashMap<u64, Handle>>,
    active: Cell<bool>,
    owner: std::thread::ThreadId,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl Executor {
    pub fn new(notification: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            core: Arc::new(Core {
                state: Mutex::new(State {
                    stopped: false,
                    controls: Slots::default(),
                    queue: Queue::new(u32::MAX as usize),
                    counts: Default::default(),
                }),
                notify: Box::new(notification),
            }),
            entries: RefCell::new(HashMap::new()),
            wire_handles: Mutex::new(HashMap::new()),
            active: Cell::new(false),
            owner: std::thread::current().id(),
            _local: std::marker::PhantomData,
        }
    }
    fn owner(&self) -> bool {
        self.owner == std::thread::current().id()
    }
    /// The future is constructed, pinned, polled and destroyed on this owner.
    pub fn create_local<F>(&self, factory: impl FnOnce() -> F) -> Result<Handle, Status>
    where
        F: Future<Output = Result<Value, String>> + 'static,
    {
        self.create(LOCAL, || Box::pin(factory()))
    }
    /// Compile-time Send proof on the concrete future; Sync is not required.
    ///
    /// ```compile_fail
    /// use willow_runtime::{future_task::Executor, callbacks::Value};
    /// let executor = Executor::new(|| {});
    /// let local = std::rc::Rc::new(42);
    /// executor.create_send(|| async move { Ok(Value::I64(*local)) });
    /// ```
    pub fn create_send<F>(&self, factory: impl FnOnce() -> F) -> Result<Handle, Status>
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        self.create(SEND, || Box::pin(factory()))
    }
    fn create(
        &self,
        affinity: u32,
        factory: impl FnOnce() -> NativeFuture,
    ) -> Result<Handle, Status> {
        if !self.owner() || self.active.get() || recover_lock(self.core.state.lock()).stopped {
            return Err(Status::InvalidState);
        }
        // Factory reentry is rejected before it can shut down this admission.
        self.active.set(true);
        let future = contained(factory);
        self.active.set(false);
        let id = recover_lock(self.core.state.lock())
            .controls
            .insert(Control {
                queued: None,
                polling: false,
                terminal: false,
                cancelled: false,
                released: false,
            })
            .expect("future handle capacity");
        let failed = future.is_err();
        self.entries.borrow_mut().insert(
            key(id),
            Entry {
                future: future.ok(),
                failed,
            },
        );
        let handle = Handle {
            lease: Arc::new(Lease {
                core: self.core.clone(),
                id,
                descriptor: Descriptor {
                    revision: REVISION,
                    affinity,
                },
            }),
        };
        self.core.signal(id, false, false);
        Ok(handle)
    }
    pub fn poll(&self, handle: &Handle) -> Outcome {
        if !Arc::ptr_eq(&self.core, &handle.lease.core) {
            return Outcome::InvalidHandle;
        }
        self.poll_id(handle.identity())
    }
    /// Poll one queued notification. No idle scan or busy polling is performed.
    pub fn drive_one(&self) -> Option<(Token, Outcome)> {
        if !self.owner() || self.active.get() || NOTIFYING.get() {
            return None;
        }
        let id = {
            let mut state = recover_lock(self.core.state.lock());
            let id = state.queue.pop()?;
            state
                .controls
                .get_mut(id)
                .expect("queued live control")
                .queued = None;
            id
        };
        Some((id, self.poll_inner(id, true)))
    }
    fn poll_id(&self, id: Token) -> Outcome {
        self.poll_inner(id, false)
    }
    fn poll_inner(&self, id: Token, cleanup: bool) -> Outcome {
        if !self.owner() || self.active.get() || NOTIFYING.get() {
            return Outcome::InvalidState;
        }
        let (cancelled, released) = {
            let mut state = recover_lock(self.core.state.lock());
            let Some(control) = state.controls.get_mut(id) else {
                return Outcome::InvalidHandle;
            };
            if control.released && !cleanup {
                return Outcome::InvalidHandle;
            }
            if control.polling || (control.terminal && !control.released) {
                return Outcome::InvalidState;
            }
            control.polling = true;
            let values = (control.cancelled, control.released);
            let queued = control.queued.take();
            if let Some(queued) = queued {
                state.queue.remove(queued);
            }
            state.counts.observe_mut(|n| n[2] += 1);
            values
        };
        self.active.set(true);
        let mut entry = self
            .entries
            .borrow_mut()
            .remove(&key(id))
            .expect("owner entry");
        let mut outcome = if entry.failed {
            Outcome::Failed("Rust future creation panicked".into())
        } else if cancelled || released {
            Outcome::Cancelled
        } else {
            let waker = Waker::from(Arc::new(WakeControl {
                core: Arc::downgrade(&self.core),
                id,
            }));
            match contained(|| {
                entry
                    .future
                    .as_mut()
                    .expect("live future")
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
            }) {
                Ok(Poll::Pending) => Outcome::Pending,
                Ok(Poll::Ready(Ok(value))) => Outcome::Ready(value),
                Ok(Poll::Ready(Err(error))) => Outcome::Failed(error),
                Err(()) => {
                    entry.failed = true;
                    Outcome::Failed("Rust future poll panicked".into())
                }
            }
        };
        // This lock is the completion/cancel linearization point. Wakes during
        // poll already occupy one queue slot and survive the Pending transition.
        let (terminal, released) = {
            let mut state = recover_lock(self.core.state.lock());
            let control = state.controls.get_mut(id).expect("poll owns control");
            if control.cancelled && !entry.failed {
                outcome = Outcome::Cancelled;
            }
            let terminal = outcome != Outcome::Pending;
            control.terminal = terminal;
            control.polling = false;
            let released = control.released;
            let queued = if terminal {
                control.queued.take()
            } else {
                None
            };
            if let Some(queued) = queued {
                state.queue.remove(queued);
            }
            (terminal, released)
        };
        if terminal {
            if contained(|| drop(entry.future.take())).is_err() {
                if entry.failed {
                    crate::failure::fatal_invariant("second panic in Rust future cleanup");
                }
                outcome = Outcome::Failed("Rust future destructor panicked".into());
            }
            if released {
                recover_lock(self.core.state.lock()).controls.remove(id);
                storage::compact(&mut self.entries.borrow_mut());
            } else {
                self.entries.borrow_mut().insert(key(id), entry);
            }
        } else {
            self.entries.borrow_mut().insert(key(id), entry);
        }
        self.active.set(false);
        outcome
    }
    /// Close admission and Wakers before owner-thread destruction. A reentrant
    /// shutdown during a poll is rejected; the caller must retry after it returns.
    pub fn shutdown(&self) -> Result<(), Status> {
        if !self.owner() || self.active.get() || NOTIFYING.get() {
            return Err(Status::InvalidState);
        }
        {
            let mut state = recover_lock(self.core.state.lock());
            state.stopped = true;
            state.queue = Queue::new(u32::MAX as usize);
            state.controls = Slots::default();
        }
        self.active.set(true);
        let handles = std::mem::take(&mut *recover_lock(self.wire_handles.lock()));
        drop(handles);
        let entries = std::mem::take(&mut *self.entries.borrow_mut());
        let mut failed = false;
        for (_, entry) in entries {
            let already_failed = entry.failed;
            if contained(|| drop(entry)).is_err() {
                if already_failed {
                    crate::failure::fatal_invariant("second panic in Rust future cleanup");
                }
                failed = true;
            }
        }
        self.active.set(false);
        if failed { Err(Status::Failed) } else { Ok(()) }
    }
}
impl Drop for Executor {
    fn drop(&mut self) {
        if self.shutdown() == Err(Status::InvalidState) {
            crate::failure::fatal_invariant("Rust future executor dropped during poll");
        }
    }
}

/// Emit a versioned C creation entry with a checked concrete Future bound.
/// The factory takes an owned callbacks::Value and returns a Future yielding
/// Result<Value, String>. Choose `create_send` or `create_local` explicitly.
#[macro_export]
macro_rules! export_future_adapter {
    ($name:ident, $create:ident, $factory:path) => {
        /// # Safety
        /// Executor/input/output satisfy the explicit native adapter ABI.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            executor: *const $crate::future_task::Executor,
            input: willow_abi::callback::View,
            out: *mut willow_abi::callback::Token,
        ) -> willow_abi::future_task::Status {
            // SAFETY: forward the caller's native pointer contracts. The owner
            // contains factory/poll/drop panics and proves the selected bound.
            unsafe {
                $crate::future_task::wire::create(executor, input, out, |executor, input| {
                    executor.$create(|| $factory(input))
                })
            }
        }
    };
}
