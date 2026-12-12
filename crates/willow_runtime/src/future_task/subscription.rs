use super::*;

type ResultValue = Result<Value, String>;
pub(super) struct CompletionState {
    result: Option<ResultValue>,
    closed: bool,
    exclusive: bool,
    subscribed: bool,
    pub(super) subscribers: Queue<Option<Waker>>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
}
pub(super) struct CompletionCore {
    pub(super) state: Mutex<CompletionState>,
}
impl CompletionCore {
    fn publish(&self, result: ResultValue, cancel_task: bool) -> Result<(), Status> {
        let (mut subscribers, cancel) = {
            let mut state = recover_lock(self.state.lock());
            if state.closed {
                return Err(Status::InvalidState);
            }
            state.closed = true;
            state.result = Some(result);
            (
                std::mem::replace(&mut state.subscribers, Queue::new(u32::MAX as usize)),
                state.cancel.take(),
            )
        };
        // Waker wake/drop and cancellation closure destruction may reenter.
        // Never call any of them under the completion mutex.
        if cancel_task {
            if let Some(cancel) = cancel {
                notify(cancel);
            }
        } else {
            notify(|| drop(cancel));
        }
        while let Some(waker) = subscribers.pop() {
            if let Some(waker) = waker {
                notify(|| waker.wake());
            }
        }
        Ok(())
    }
}
/// Completion endpoint for a Willow task's explicit native conversion trampoline.
/// Publish only native owned values after the task's result is ready. Managed
/// values must be copied by that trampoline on a registered Willow mutator.
/// Dropping the endpoint closes pending subscriptions, including at shutdown.
pub struct CompletionSource {
    pub(super) core: Arc<CompletionCore>,
}
impl CompletionSource {
    pub fn shared() -> Self {
        Self::new(false, None)
    }
    /// The caller owns the task exclusively. The cancellation callback must
    /// request scheduler cancellation using a native task ID, never free a frame.
    pub fn exclusive(cancel: impl FnOnce() + Send + 'static) -> Self {
        Self::new(true, Some(Box::new(cancel)))
    }
    fn new(exclusive: bool, cancel: Option<Box<dyn FnOnce() + Send>>) -> Self {
        Self {
            core: Arc::new(CompletionCore {
                state: Mutex::new(CompletionState {
                    result: None,
                    closed: false,
                    exclusive,
                    subscribed: false,
                    subscribers: Queue::new(u32::MAX as usize),
                    cancel,
                }),
            }),
        }
    }
    /// One exclusive subscriber, or independently owned copies for shared ones.
    pub fn subscribe(&self) -> Result<TaskFuture, Status> {
        let mut state = recover_lock(self.core.state.lock());
        if state.exclusive && state.subscribed {
            return Err(Status::InvalidState);
        }
        state.subscribed = true;
        let id = if state.closed {
            None
        } else {
            Some(state.subscribers.push(None).expect("subscription capacity"))
        };
        Ok(TaskFuture {
            core: self.core.clone(),
            id,
            consumed: false,
        })
    }
    pub fn complete(&self, result: ResultValue) -> Result<(), Status> {
        self.core.publish(result, false)
    }
    pub fn close(&self) -> Result<(), Status> {
        self.core
            .publish(Err("Willow task subscription closed".into()), true)
    }
}
impl Drop for CompletionSource {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
/// Rust Future over a Willow task completion. Poll replaces exactly one Waker;
/// result publication and registration share a mutex, preventing a lost wake.
pub struct TaskFuture {
    core: Arc<CompletionCore>,
    id: Option<Token>,
    pub(super) consumed: bool,
}
impl Future for TaskFuture {
    type Output = ResultValue;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.consumed {
            return Poll::Ready(Err("Willow task result already consumed".into()));
        }
        // Clone outside the lock: custom RawWakers may call back into this source.
        let mut next = Some(cx.waker().clone());
        let (result, old) = {
            let mut state = recover_lock(self.core.state.lock());
            if state.closed {
                let result = if state.exclusive {
                    state.result.take()
                } else {
                    state.result.clone()
                };
                (
                    Some(
                        result.unwrap_or_else(|| Err("Willow task result already consumed".into())),
                    ),
                    None,
                )
            } else {
                let slot = state
                    .subscribers
                    .get_mut(self.id.expect("pending subscription identity"))
                    .expect("live subscription");
                (None, std::mem::replace(slot, next.take()))
            }
        };
        notify(|| {
            drop(old);
            drop(next);
        });
        if let Some(result) = result {
            self.consumed = true;
            Poll::Ready(result)
        } else {
            Poll::Pending
        }
    }
}
impl Drop for TaskFuture {
    fn drop(&mut self) {
        let (old, cancel) = {
            let mut state = recover_lock(self.core.state.lock());
            let old = self.id.and_then(|id| state.subscribers.remove(id));
            let cancel = if state.exclusive && !state.closed {
                state.cancel.take()
            } else {
                None
            };
            (old, cancel)
        };
        notify(|| drop(old));
        if let Some(cancel) = cancel {
            notify(cancel);
        }
    }
}
