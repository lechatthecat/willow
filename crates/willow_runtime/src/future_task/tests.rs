use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, mpsc};
use std::time::Duration;

fn executor() -> Executor {
    Executor::new(|| {})
}
fn ready() -> impl Future<Output = Result<Value, String>> {
    std::future::ready(Ok(Value::I64(42)))
}
fn pending() -> impl Future<Output = Result<Value, String>> {
    std::future::pending()
}
fn next(e: &Executor) -> Outcome {
    e.drive_one().expect("queued work").1
}
struct CountWake(AtomicUsize);
impl Wake for CountWake {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
fn counter() -> (Arc<CountWake>, Waker) {
    let count = Arc::new(CountWake(AtomicUsize::new(0)));
    (count.clone(), Waker::from(count))
}
fn poll(f: &mut TaskFuture, w: &Waker) -> Poll<Result<Value, String>> {
    Pin::new(f).poll(&mut Context::from_waker(w))
}
struct DropFuture {
    drops: Arc<AtomicUsize>,
    panic_poll: bool,
    panic_drop: bool,
}
impl Future for DropFuture {
    type Output = Result<Value, String>;
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        assert!(!self.panic_poll, "poll panic");
        Poll::Pending
    }
}
impl Drop for DropFuture {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
        assert!(!self.panic_drop, "drop panic");
    }
}

#[test]
fn immediate_owned_result_transfers_once() {
    let e = executor();
    let h = e.create_send(ready).unwrap();
    assert_eq!(e.poll(&h), Outcome::Ready(Value::I64(42)));
    assert_eq!(e.poll(&h), Outcome::InvalidState);
    assert!(e.drive_one().is_none());
    h.cancel();
    assert!(e.drive_one().is_none());
}
#[test]
fn pending_is_idle_until_explicit_wake() {
    let e = executor();
    let h = e.create_send(pending).unwrap();
    for _ in 0..8 {
        assert_eq!(next(&e), Outcome::Pending);
        assert!(e.drive_one().is_none());
        h.waker().wake();
    }
}
#[test]
fn wake_before_first_poll_coalesces() {
    let e = executor();
    let h = e.create_local(ready).unwrap();
    for _ in 0..4096 {
        h.waker().wake();
    }
    assert_eq!(recover_lock(e.core.state.lock()).queue.len(), 1);
    assert_eq!(next(&e), Outcome::Ready(Value::I64(42)));
    assert!(e.drive_one().is_none());
}
#[test]
fn wake_during_poll_retains_exactly_one_notification() {
    let e = executor();
    let mut calls = 0;
    let _h = e
        .create_send(|| {
            std::future::poll_fn(move |cx| {
                calls += 1;
                if calls == 1 {
                    for _ in 0..64 {
                        cx.waker().wake_by_ref();
                    }
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(Value::I64(calls)))
                }
            })
        })
        .unwrap();
    assert_eq!(next(&e), Outcome::Pending);
    assert_eq!(next(&e), Outcome::Ready(Value::I64(2)));
    assert!(e.drive_one().is_none());
}
#[test]
fn concurrent_wakes_have_one_queue_entry() {
    let e = executor();
    let h = e.create_send(pending).unwrap();
    assert_eq!(next(&e), Outcome::Pending);
    std::thread::scope(|s| {
        for _ in 0..8 {
            let w = h.waker();
            s.spawn(move || {
                for _ in 0..512 {
                    w.wake_by_ref();
                }
            });
        }
    });
    assert_eq!(recover_lock(e.core.state.lock()).queue.len(), 1);
    assert_eq!(next(&e), Outcome::Pending);
    assert!(e.drive_one().is_none());
}
#[test]
fn cancellation_before_poll_drops_once() {
    let e = executor();
    let drops = Arc::new(AtomicUsize::new(0));
    let h = e
        .create_send(|| DropFuture {
            drops: drops.clone(),
            panic_poll: false,
            panic_drop: false,
        })
        .unwrap();
    h.cancel();
    assert_eq!(next(&e), Outcome::Cancelled);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(e.poll(&h), Outcome::InvalidState);
    drop(h);
    next(&e);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}
#[test]
fn cancellation_during_poll_waits_for_owner() {
    let e = executor();
    let gate = Arc::new(Barrier::new(2));
    let drops = Arc::new(AtomicUsize::new(0));
    let guard = DropFuture {
        drops: drops.clone(),
        panic_poll: false,
        panic_drop: false,
    };
    let inside = gate.clone();
    let h = e
        .create_send(|| {
            std::future::poll_fn(move |_| {
                let _ = &guard;
                inside.wait();
                inside.wait();
                Poll::Ready(Ok(Value::String("owned".into())))
            })
        })
        .unwrap();
    std::thread::scope(|s| {
        let h = h.clone();
        let drops = drops.clone();
        s.spawn(move || {
            gate.wait();
            h.cancel();
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            gate.wait();
        });
        assert_eq!(next(&e), Outcome::Cancelled);
    });
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(e.poll(&h), Outcome::InvalidState);
}
#[test]
fn dropping_waiter_requests_owner_cleanup() {
    let e = executor();
    let drops = Arc::new(AtomicUsize::new(0));
    let h = e
        .create_send(|| DropFuture {
            drops: drops.clone(),
            panic_poll: false,
            panic_drop: false,
        })
        .unwrap();
    let w = h.waker();
    std::thread::spawn(move || drop(h)).join().unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert_eq!(next(&e), Outcome::Cancelled);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    w.wake();
    assert!(e.drive_one().is_none());
}
#[test]
fn stale_generation_and_late_waker_do_not_reach_reused_future() {
    let e = executor();
    let old = e.create_send(pending).unwrap();
    let id = old.identity();
    let w = old.waker();
    drop(old);
    next(&e);
    // Force the next slot-bit wrap; generation must distinguish the old Waker.
    recover_lock(e.core.state.lock()).controls.next = 2 << 32;
    let new = e.create_send(pending).unwrap();
    assert_eq!(id.slot, new.identity().slot);
    assert_ne!(id.generation, new.identity().generation);
    assert_eq!(e.poll_id(id), Outcome::InvalidHandle);
    next(&e);
    std::thread::spawn(move || {
        let clone = w.clone();
        clone.wake();
        drop(w);
    })
    .join()
    .unwrap();
    assert!(e.drive_one().is_none());
}
#[test]
fn wrong_executor_rejects_poll() {
    let a = executor();
    let b = executor();
    let h = a.create_send(ready).unwrap();
    assert_eq!(b.poll(&h), Outcome::InvalidHandle);
    assert_eq!(a.poll(&h), Outcome::Ready(Value::I64(42)));
}
#[test]
fn recursive_poll_and_shutdown_are_rejected() {
    let e = std::rc::Rc::new(executor());
    let inner = e.clone();
    let h = e
        .create_local(|| {
            std::future::poll_fn(move |_| {
                assert_eq!(inner.shutdown(), Err(Status::InvalidState));
                assert!(inner.drive_one().is_none());
                assert_eq!(inner.poll_id(Token::default()), Outcome::InvalidState);
                Poll::Ready(Ok(Value::Unit))
            })
        })
        .unwrap();
    assert_eq!(next(&e), Outcome::Ready(Value::Unit));
    drop(h);
}
#[test]
fn non_send_local_factory_poll_and_drop_stay_on_owner() {
    struct Local {
        owner: std::thread::ThreadId,
        seen: std::rc::Rc<Cell<usize>>,
    }
    impl Future for Local {
        type Output = Result<Value, String>;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            assert_eq!(self.owner, std::thread::current().id());
            self.seen.set(1);
            Poll::Ready(Ok(Value::Unit))
        }
    }
    impl Drop for Local {
        fn drop(&mut self) {
            assert_eq!(self.owner, std::thread::current().id());
            self.seen.set(2);
        }
    }
    let e = executor();
    let seen = std::rc::Rc::new(Cell::new(0));
    let owner = std::thread::current().id();
    let h = e
        .create_local(|| {
            assert_eq!(owner, std::thread::current().id());
            Local {
                owner,
                seen: seen.clone(),
            }
        })
        .unwrap();
    assert_eq!(h.descriptor().affinity, LOCAL);
    assert_eq!(next(&e), Outcome::Ready(Value::Unit));
    assert_eq!(seen.get(), 2);
}
#[test]
fn send_without_sync_is_supported() {
    let cell = Cell::new(41);
    let e = executor();
    let h = e
        .create_send(|| async move {
            cell.set(cell.get() + 1);
            Ok(Value::I64(cell.get()))
        })
        .unwrap();
    assert_eq!(h.descriptor().affinity, SEND);
    assert_eq!(next(&e), Outcome::Ready(Value::I64(42)));
}
#[test]
fn create_poll_and_destructor_panics_become_owned_failures() {
    let e = executor();
    let h = e
        .create_send(|| -> std::future::Ready<Result<Value, String>> { panic!("create panic") })
        .unwrap();
    assert!(matches!(e.poll(&h), Outcome::Failed(_)));
    assert_eq!(e.poll(&h), Outcome::InvalidState);
    for (panic_poll, panic_drop) in [(true, false), (false, true)] {
        let drops = Arc::new(AtomicUsize::new(0));
        let h = e
            .create_send(|| DropFuture {
                drops: drops.clone(),
                panic_poll,
                panic_drop,
            })
            .unwrap();
        if panic_drop {
            h.cancel();
        }
        assert!(matches!(e.poll(&h), Outcome::Failed(_)));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
#[test]
fn shutdown_closes_pending_and_retained_wakers() {
    let e = executor();
    let drops = Arc::new(AtomicUsize::new(0));
    let h = e
        .create_local(|| DropFuture {
            drops: drops.clone(),
            panic_poll: false,
            panic_drop: false,
        })
        .unwrap();
    let w = h.waker();
    e.shutdown().unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(e.poll(&h), Outcome::InvalidHandle);
    assert_eq!(e.create_local(ready).err(), Some(Status::InvalidState));
    std::thread::spawn(move || {
        w.wake();
        drop(h);
    })
    .join()
    .unwrap();
    assert!(e.drive_one().is_none());
}
#[test]
fn wake_and_poll_operation_counts_scale_with_live_futures() {
    for count in [1, 8, 64] {
        for wakes in [1, 64, 4096] {
            let e = executor();
            let handles: Vec<_> = (0..count)
                .map(|_| e.create_send(pending).unwrap())
                .collect();
            for _ in 0..count {
                assert_eq!(next(&e), Outcome::Pending);
            }
            for h in &handles {
                let w = h.waker();
                for _ in 0..wakes {
                    w.wake_by_ref();
                }
            }
            {
                let state = recover_lock(e.core.state.lock());
                assert_eq!(state.queue.len(), count);
                assert_eq!(*state.counts, [count * (wakes + 1), count * 2, count]);
            }
            for _ in 0..count {
                assert_eq!(next(&e), Outcome::Pending);
            }
            assert!(e.drive_one().is_none());
            assert_eq!(recover_lock(e.core.state.lock()).counts[2], count * 2);
        }
    }
}
#[test]
fn reverse_immediate_and_pending_owned_results() {
    for immediate in [false, true] {
        let source = CompletionSource::shared();
        let (_, w) = counter();
        let mut f = source.subscribe().unwrap();
        if !immediate {
            assert!(poll(&mut f, &w).is_pending());
        }
        source.complete(Ok(Value::String("日本".into()))).unwrap();
        assert_eq!(
            poll(&mut f, &w),
            Poll::Ready(Ok(Value::String("日本".into())))
        );
        assert!(matches!(poll(&mut f, &w), Poll::Ready(Err(_))));
        assert_eq!(source.complete(Ok(Value::Unit)), Err(Status::InvalidState));
    }
}
#[test]
fn reverse_waker_replacement_notifies_only_latest() {
    let source = CompletionSource::shared();
    let mut f = source.subscribe().unwrap();
    let (a, wa) = counter();
    let (b, wb) = counter();
    assert!(poll(&mut f, &wa).is_pending());
    assert!(poll(&mut f, &wb).is_pending());
    source.complete(Ok(Value::I64(42))).unwrap();
    assert_eq!(a.0.load(Ordering::SeqCst), 0);
    assert_eq!(b.0.load(Ordering::SeqCst), 1);
}
#[test]
fn reverse_completion_and_replacement_race_has_no_lost_result() {
    for _ in 0..64 {
        let source = CompletionSource::shared();
        let mut f = source.subscribe().unwrap();
        let (_, first) = counter();
        let (_, second) = counter();
        assert!(poll(&mut f, &first).is_pending());
        let gate = Arc::new(Barrier::new(2));
        let other = gate.clone();
        std::thread::scope(|s| {
            s.spawn(|| {
                other.wait();
                source.complete(Ok(Value::I64(42))).unwrap();
            });
            gate.wait();
            let _ = poll(&mut f, &second);
        });
        if !f.consumed {
            assert_eq!(poll(&mut f, &second), Poll::Ready(Ok(Value::I64(42))));
        }
    }
}
#[test]
fn reverse_drop_unsubscribes_and_shared_copies_are_independent() {
    let source = CompletionSource::shared();
    let (count, w) = counter();
    let mut a = source.subscribe().unwrap();
    let mut b = source.subscribe().unwrap();
    let mut removed = source.subscribe().unwrap();
    assert!(poll(&mut removed, &w).is_pending());
    drop(removed);
    source.complete(Ok(Value::Bytes(vec![1, 2, 3]))).unwrap();
    assert_eq!(count.0.load(Ordering::SeqCst), 0);
    let Poll::Ready(Ok(Value::Bytes(mut bytes))) = poll(&mut a, &w) else {
        panic!("result");
    };
    bytes[0] = 9;
    assert_eq!(
        poll(&mut b, &w),
        Poll::Ready(Ok(Value::Bytes(vec![1, 2, 3])))
    );
}
#[test]
fn exclusive_drop_cancels_once_and_completion_never_cancels() {
    for complete in [false, true] {
        let cancelled = Arc::new(AtomicUsize::new(0));
        let c = cancelled.clone();
        let source = CompletionSource::exclusive(move || {
            c.fetch_add(1, Ordering::SeqCst);
        });
        let f = source.subscribe().unwrap();
        assert_eq!(
            source.subscribe().err().map(|_| Status::InvalidState),
            Some(Status::InvalidState)
        );
        if complete {
            source.complete(Ok(Value::Unit)).unwrap();
        }
        drop(f);
        assert_eq!(cancelled.load(Ordering::SeqCst), usize::from(!complete));
    }
}
#[test]
fn reverse_source_shutdown_wakes_and_closes_subscriptions() {
    let source = CompletionSource::shared();
    let mut f = source.subscribe().unwrap();
    let (count, w) = counter();
    assert!(poll(&mut f, &w).is_pending());
    drop(source);
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    assert!(matches!(poll(&mut f, &w), Poll::Ready(Err(_))));
}
#[test]
fn reverse_wake_can_reenter_publication_without_deadlock() {
    struct Reentrant(Arc<CompletionSource>, mpsc::Sender<()>);
    impl Wake for Reentrant {
        fn wake(self: Arc<Self>) {
            assert_eq!(self.0.complete(Ok(Value::Unit)), Err(Status::InvalidState));
            self.1.send(()).unwrap();
        }
    }
    let source = Arc::new(CompletionSource::shared());
    let (tx, rx) = mpsc::channel();
    let w = Waker::from(Arc::new(Reentrant(source.clone(), tx)));
    let mut f = source.subscribe().unwrap();
    assert!(poll(&mut f, &w).is_pending());
    source.complete(Ok(Value::Unit)).unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
}

async fn adapter_value(value: Value) -> Result<Value, String> {
    Ok(value)
}
crate::export_future_adapter!(test_future_create_v1, create_send, adapter_value);
#[test]
fn versioned_wire_create_poll_release_and_invalid_metadata() {
    let e = executor();
    let mut h = Token::default();
    let mut result = std::ptr::null_mut();
    let input = willow_abi::callback::View {
        schema: willow_abi::callback::I64,
        scalar: 42,
        data: std::ptr::null(),
        len: 0,
    };
    let descriptor = Descriptor {
        revision: REVISION,
        affinity: SEND,
    };
    // SAFETY: stack outputs and live executor; the generated adapter owns a copied scalar.
    unsafe {
        assert_eq!(
            wire::willow_future_create_v1(
                &e,
                Descriptor {
                    revision: 99,
                    ..descriptor
                },
                test_future_create_v1,
                input,
                &mut h
            ),
            Status::InvalidMetadata
        );
        assert_eq!(h, Token::default());
        assert_eq!(
            wire::willow_future_create_v1(&e, descriptor, test_future_create_v1, input, &mut h),
            Status::Ready
        );
        assert_eq!(
            wire::willow_future_poll_v1(&e, h, &mut result),
            Status::Ready
        );
        assert_eq!(*result.cast::<Value>(), Value::I64(42));
        crate::callbacks::wire::willow_callback_value_release(result);
        assert_eq!(
            wire::willow_future_poll_v1(&e, h, &mut result),
            Status::InvalidState
        );
        assert!(result.is_null());
        assert_eq!(wire::willow_future_release_v1(&e, h), Status::Ready);
        assert_eq!(wire::willow_future_release_v1(&e, h), Status::InvalidHandle);
        assert_eq!(
            wire::willow_future_poll_v1(&e, h, &mut result),
            Status::InvalidHandle
        );
        assert_eq!(
            wire::willow_future_poll_v1(&e, Token::default(), &mut result),
            Status::InvalidHandle
        );
    }
    next(&e);
}
#[test]
fn foreign_thread_cannot_poll_local_executor() {
    let e = executor();
    let h = e.create_local(ready).unwrap();
    let address = (&e as *const Executor) as usize;
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut output = std::ptr::null_mut();
            // SAFETY: owner keeps executor/handle alive; the wire entry checks the
            // immutable owner ID before touching any thread-local future storage.
            assert_eq!(
                // SAFETY: live borrowed pointers; wrong-owner call is rejected before access.
                unsafe {
                    wire::willow_future_poll_v1(
                        address as *const Executor,
                        h.identity(),
                        &mut output,
                    )
                },
                Status::InvalidState
            );
        })
        .join()
        .unwrap();
    });
    assert_eq!(e.poll(&h), Outcome::Ready(Value::I64(42)));
}

#[test]
fn shutdown_drains_after_recoverable_destructor_panic() {
    let e = executor();
    let drops = Arc::new(AtomicUsize::new(0));
    let _a = e
        .create_local(|| DropFuture {
            drops: drops.clone(),
            panic_poll: false,
            panic_drop: true,
        })
        .unwrap();
    let _b = e
        .create_local(|| DropFuture {
            drops: drops.clone(),
            panic_poll: false,
            panic_drop: false,
        })
        .unwrap();
    assert_eq!(e.shutdown(), Err(Status::Failed));
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    assert!(e.drive_one().is_none());
}
#[test]
fn exclusive_source_shutdown_requests_task_cancellation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let source = CompletionSource::exclusive(move || {
        c.fetch_add(1, Ordering::SeqCst);
    });
    let mut f = source.subscribe().unwrap();
    source.close().unwrap();
    let (_, w) = counter();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(poll(&mut f, &w), Poll::Ready(Err(_))));
    drop(f);
    drop(source);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[test]
fn second_panic_aborts_at_fatal_boundary() {
    const CHILD: &str = "WILLOW_TEST_FUTURE_DOUBLE_PANIC";
    if std::env::var_os(CHILD).is_some() {
        let e = executor();
        let _h = e
            .create_send(|| DropFuture {
                drops: Arc::new(AtomicUsize::new(0)),
                panic_poll: true,
                panic_drop: true,
            })
            .unwrap();
        next(&e);
        panic!("fatal boundary returned");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "future_task::tests::second_panic_aborts_at_fatal_boundary",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("second panic in Rust future cleanup")
    );
}
#[test]
fn reverse_subscription_churn_and_fanout_have_linear_operation_counts() {
    for count in [1, 8, 64] {
        let source = CompletionSource::shared();
        let mut live: Vec<_> = (0..count).map(|_| source.subscribe().unwrap()).collect();
        let (notifications, w) = counter();
        for f in &mut live {
            assert!(poll(f, &w).is_pending());
        }
        for _ in 0..4096 {
            drop(source.subscribe().unwrap());
        }
        {
            let state = recover_lock(source.core.state.lock());
            assert_eq!(state.subscribers.len(), count);
            assert!(state.subscribers.operations() <= 10 * (count + 4096));
        }
        source.complete(Ok(Value::Bytes(vec![0; 64]))).unwrap();
        assert_eq!(notifications.0.load(Ordering::SeqCst), count);
        for f in &mut live {
            assert_eq!(poll(f, &w), Poll::Ready(Ok(Value::Bytes(vec![0; 64]))));
        }
    }
}
#[test]
fn reverse_completion_during_waker_clone_is_observed() {
    use std::task::{RawWaker, RawWakerVTable};
    struct Hook(Arc<CompletionSource>);
    unsafe fn clone(raw: *const ()) -> RawWaker {
        // SAFETY: every raw pointer owns one Arc<Hook>; ManuallyDrop keeps the borrowed count.
        let hook = std::mem::ManuallyDrop::new(unsafe { Arc::from_raw(raw.cast::<Hook>()) });
        let _ = hook.0.complete(Ok(Value::I64(42)));
        RawWaker::new(Arc::into_raw(Arc::clone(&hook)).cast(), &TABLE)
    }
    unsafe fn wake(raw: *const ()) {
        // SAFETY: consuming wake owns one Arc reference.
        unsafe {
            drop(Arc::from_raw(raw.cast::<Hook>()));
        }
    }
    unsafe fn wake_ref(_: *const ()) {}
    static TABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_ref, wake);
    let source = Arc::new(CompletionSource::shared());
    let mut f = source.subscribe().unwrap();
    let raw = RawWaker::new(Arc::into_raw(Arc::new(Hook(source))).cast(), &TABLE);
    // SAFETY: vtable balances Arc ownership and uses only thread-safe fields.
    let w = unsafe { Waker::from_raw(raw) };
    assert_eq!(poll(&mut f, &w), Poll::Ready(Ok(Value::I64(42))));
}
#[test]
fn reverse_completion_racing_unsubscribe_releases_waker() {
    for _ in 0..64 {
        let source = CompletionSource::shared();
        let mut f = source.subscribe().unwrap();
        let (count, w) = counter();
        assert!(poll(&mut f, &w).is_pending());
        let gate = Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                gate.wait();
                source.complete(Ok(Value::Unit)).unwrap();
            });
            gate.wait();
            drop(f);
        });
        assert!(count.0.load(Ordering::SeqCst) <= 1);
        assert_eq!(Arc::strong_count(&count), 2);
    }
}
#[test]
fn reverse_wire_transfers_values_and_balances_notifications() {
    extern "C" fn retain(id: u64) {
        // SAFETY: the test retains a live Arc<CountWake> until all native Wakers release it.
        unsafe {
            Arc::increment_strong_count(id as *const CountWake);
        }
    }
    extern "C" fn release(id: u64) {
        // SAFETY: balances one native retain, never the test's own Arc.
        unsafe {
            Arc::decrement_strong_count(id as *const CountWake);
        }
    }
    extern "C" fn wake(id: u64) {
        // SAFETY: notification retains the Arc for its entire invocation.
        unsafe { &*(id as *const CountWake) }
            .0
            .fetch_add(1, Ordering::SeqCst);
    }
    extern "C" fn cancel(_: u64) {
        panic!("shared subscriptions must not cancel");
    }
    let count = Arc::new(CountWake(AtomicUsize::new(0)));
    let notification = willow_abi::future_task::Notification {
        context: Arc::as_ptr(&count) as u64,
        retain,
        release,
        wake,
    };
    let mut source = std::ptr::null_mut();
    let mut subscription = std::ptr::null_mut();
    let mut result = std::ptr::null_mut();
    let view = willow_abi::callback::View {
        schema: willow_abi::callback::I64,
        scalar: 42,
        data: std::ptr::null(),
        len: 0,
    };
    // SAFETY: live borrowed handles, native notification ownership, writable outputs; each owned box released once.
    unsafe {
        assert_eq!(
            wire::willow_task_source_v1(0, 0, cancel, &mut source),
            Status::Ready
        );
        assert_eq!(
            wire::willow_task_subscribe_v1(source, &mut subscription),
            Status::Ready
        );
        assert_eq!(
            wire::willow_task_poll_v1(subscription, notification, &mut result),
            Status::Pending
        );
        assert_eq!(Arc::strong_count(&count), 2);
        assert_eq!(
            wire::willow_task_complete_v1(source, view, 0),
            Status::Ready
        );
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(Arc::strong_count(&count), 1);
        assert_eq!(
            wire::willow_task_poll_v1(subscription, notification, &mut result),
            Status::Ready
        );
        assert_eq!(*result.cast::<Value>(), Value::I64(42));
        crate::callbacks::wire::willow_callback_value_release(result);
        assert_eq!(
            wire::willow_task_poll_v1(subscription, notification, &mut result),
            Status::InvalidState
        );
        assert!(result.is_null());
        wire::willow_task_release_v1(subscription);
        wire::willow_task_source_release_v1(source);
    }
    assert_eq!(Arc::strong_count(&count), 1);
}

#[test]
fn released_peaks_do_not_retain_historical_storage() {
    let e = executor();
    let mut handles: Vec<_> = (0..4096).map(|_| e.create_send(pending).unwrap()).collect();
    let survivor = handles.pop().unwrap();
    drop(handles);
    while e.drive_one().is_some() {}
    {
        let state = recover_lock(e.core.state.lock());
        assert!(state.controls.capacity() <= 8);
        assert!(state.queue.capacity() <= 8);
    }
    assert!(e.entries.borrow().capacity() <= 8);
    drop(survivor);
    next(&e);
    let source = CompletionSource::shared();
    let mut futures: Vec<_> = (0..4096).map(|_| source.subscribe().unwrap()).collect();
    let survivor = futures.pop().unwrap();
    drop(futures);
    assert!(
        recover_lock(source.core.state.lock())
            .subscribers
            .capacity()
            <= 8
    );
    drop(survivor);
}

fn panic_adapter(value: Value) -> DropFuture {
    let Value::I64(mode) = value else {
        panic!("integer mode");
    };
    assert_ne!(mode, 0, "factory panic");
    DropFuture {
        drops: Arc::new(AtomicUsize::new(0)),
        panic_poll: mode == 1,
        panic_drop: mode == 2,
    }
}
crate::export_future_adapter!(test_panicking_future_v1, create_send, panic_adapter);
#[test]
fn create_poll_drop_panics_stay_inside_versioned_c_boundary() {
    let e = executor();
    for mode in [0, 1, 2] {
        let mut handle = Token::default();
        let mut result = std::ptr::null_mut();
        let input = willow_abi::callback::View {
            schema: willow_abi::callback::I64,
            scalar: mode,
            data: std::ptr::null(),
            len: 0,
        };
        // SAFETY: generated adapter and live executor with native scalar input,
        // writable outputs and exactly one release of each transferred value.
        unsafe {
            assert_eq!(
                wire::willow_future_create_v1(
                    &e,
                    Descriptor {
                        revision: REVISION,
                        affinity: SEND
                    },
                    test_panicking_future_v1,
                    input,
                    &mut handle
                ),
                Status::Ready
            );
            if mode == 2 {
                assert_eq!(wire::willow_future_cancel_v1(&e, handle), Status::Ready);
            }
            assert_eq!(
                wire::willow_future_poll_v1(&e, handle, &mut result),
                Status::Failed
            );
            assert!(
                matches!(&*result.cast::<Value>(), Value::String(message) if message.contains("panicked"))
            );
            crate::callbacks::wire::willow_callback_value_release(result);
            assert_eq!(wire::willow_future_release_v1(&e, handle), Status::Ready);
        }
        next(&e);
    }
}
#[test]
fn local_creation_requires_executor_and_advertised_affinity_matches_proof() {
    let e = executor();
    let mut handle = Token::default();
    let input = willow_abi::callback::View {
        schema: willow_abi::callback::I64,
        scalar: 42,
        data: std::ptr::null(),
        len: 0,
    };
    // SAFETY: valid output and input; null executor is an explicit validation case.
    unsafe {
        assert_eq!(
            wire::willow_future_create_v1(
                std::ptr::null(),
                Descriptor {
                    revision: REVISION,
                    affinity: LOCAL
                },
                test_future_create_v1,
                input,
                &mut handle
            ),
            Status::InvalidState
        );
        assert_eq!(
            wire::willow_future_create_v1(
                &e,
                Descriptor {
                    revision: REVISION,
                    affinity: LOCAL
                },
                test_future_create_v1,
                input,
                &mut handle
            ),
            Status::InvalidMetadata
        );
    }
    assert_eq!(handle, Token::default());
    assert_eq!(next(&e), Outcome::Cancelled);
}

#[test]
fn cancellation_does_not_hide_a_contained_panic() {
    let e = executor();
    let h = e
        .create_send(|| -> std::future::Ready<Result<Value, String>> {
            panic!("factory");
        })
        .unwrap();
    h.cancel();
    assert!(matches!(e.poll(&h), Outcome::Failed(_)));
    let gate = Arc::new(Barrier::new(2));
    let inner = gate.clone();
    let h = e
        .create_send(|| {
            std::future::poll_fn(move |_| -> Poll<Result<Value, String>> {
                inner.wait();
                inner.wait();
                panic!("poll");
            })
        })
        .unwrap();
    std::thread::scope(|s| {
        let h = h.clone();
        s.spawn(move || {
            gate.wait();
            h.cancel();
            gate.wait();
        });
        assert!(matches!(next(&e), Outcome::Failed(_)));
    });
}

#[test]
fn notification_callback_cannot_recursively_poll_or_destroy_owner() {
    thread_local! { static OWNER: RefCell<Option<std::rc::Rc<Executor>>> = const { RefCell::new(None) }; }
    let executor = std::rc::Rc::new(Executor::new(|| {
        OWNER.with(|owner| {
            if let Some(owner) = owner.borrow().as_ref() {
                assert_eq!(owner.poll_id(Token::default()), Outcome::InvalidState);
                assert!(owner.drive_one().is_none());
                assert_eq!(owner.shutdown(), Err(Status::InvalidState));
            }
        })
    }));
    OWNER.with(|owner| *owner.borrow_mut() = Some(executor.clone()));
    let handle = executor.create_local(pending).unwrap();
    assert_eq!(next(&executor), Outcome::Pending);
    handle.waker().wake();
    assert_eq!(next(&executor), Outcome::Pending);
    OWNER.with(|owner| *owner.borrow_mut() = None);
    drop(handle);
    assert_eq!(next(&executor), Outcome::Cancelled);
}
