use super::*;
use crate::gc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, mpsc};
use std::time::Duration;

fn fixture(capacity: usize, test: impl FnOnce(&Scheduler)) {
    let _runtime = gc::isolated_runtime();
    crate::scheduler::reset_global_scheduler_for_test();
    // SAFETY: this isolated fixture has no live tasks, roots or other mutators.
    unsafe {
        gc::reset_internal_for_test();
    }
    let _worker = crate::scheduler::single_worker_for_test();
    let registration = gc::MutatorRegistration::new();
    let before = gc::runtime_root_count();
    let scheduler = Scheduler::new(capacity).unwrap();
    test(&scheduler);
    scheduler.stop();
    drive();
    let snapshot = scheduler.snapshot();
    assert_eq!(snapshot.slots, 0, "{snapshot:?}");
    assert_eq!(snapshot.queued, 0);
    assert_eq!(snapshot.running, 0);
    assert_eq!(snapshot.admitted, snapshot.released);
    drop(scheduler);
    assert_eq!(gc::runtime_root_count(), before);
    drop(registration);
    gc::willow_gc_collect();
}
fn drive() {
    crate::scheduler::willow_sched_run();
}
unsafe fn echo(_: &Environment<'_>, value: Value) -> Result<Value, String> {
    Ok(value)
}
fn token(scheduler: &Scheduler, schema: u32) -> Token {
    // SAFETY: echo has no managed captures and transfers the owned value back.
    unsafe {
        scheduler.register(
            scheduler.descriptor(schema, schema, abi::REQUEST),
            std::ptr::null_mut(),
            echo,
        )
    }
    .unwrap()
}
fn status<T>(result: Result<T, Status>) -> Status {
    result.err().expect("rejection")
}

#[test]
fn scalar_roundtrip_completion_is_consumed_once() {
    fixture(1, |s| {
        let token = token(s, abi::I64);
        let request = token.request(Value::I64(-73)).unwrap();
        assert_eq!(request.poll().unwrap_err().status, Status::Pending);
        drive();
        assert_eq!(request.poll().unwrap(), Value::I64(-73));
        assert_eq!(request.poll().unwrap_err().status, Status::Consumed);
        assert!(!request.cancel());
    });
}
#[test]
fn string_and_bytes_are_owned_independent_copies() {
    for value in [
        Value::String("a\0日本".into()),
        Value::Bytes(vec![0, 255, 7]),
    ] {
        fixture(1, |s| {
            let token = token(s, value.schema());
            let request = token.request(value.clone()).unwrap();
            drive();
            assert_eq!(request.poll().unwrap(), value);
        });
    }
}
#[test]
fn clones_and_inflight_keep_root_until_final_release() {
    fixture(1, |s| {
        let a = token(s, abi::I64);
        let b = a.clone();
        let request = a.request(Value::I64(9)).unwrap();
        drop(a);
        assert_eq!(s.snapshot().roots, 1);
        drop(b);
        assert_eq!(s.snapshot().roots, 1);
        drive();
        assert_eq!(request.poll().unwrap(), Value::I64(9));
        assert_eq!(s.snapshot().roots, 0);
    });
}
#[test]
fn collected_and_relocated_environment_is_reloaded_at_dispatch() {
    fixture(1, |s| {
        let tls = gc::tlab_state_for_test();
        // SAFETY: initialized scalar nursery payload retained by the callback below.
        let value = unsafe { gc::willow_gc_alloc_slow(tls.as_ptr(), 901, 0, 8, 0) };
        // SAFETY: allocation contains one aligned i64.
        unsafe {
            value.cast::<i64>().write(73);
        }
        unsafe fn read(environment: &Environment<'_>, _: Value) -> Result<Value, String> {
            assert!(gc::callback_mutator_registered());
            // SAFETY: registered adapter's environment contains a rooted scalar word.
            let before = unsafe { environment.load().cast::<i64>().read() };
            let _relocation = gc::RelocationSafeScope::enter();
            gc::willow_gc_minor_collect();
            gc::willow_gc_collect();
            // SAFETY: reload the current root after both collections.
            assert_eq!(unsafe { environment.load().cast::<i64>().read() }, before);
            Ok(Value::I64(before))
        }
        // SAFETY: matching scalar adapter, live rooted input with no intervening safepoint.
        let token =
            unsafe { s.register(s.descriptor(abi::UNIT, abi::I64, abi::REQUEST), value, read) }
                .unwrap();
        {
            let _relocation = gc::RelocationSafeScope::enter();
            gc::willow_gc_minor_collect();
        }
        let moved = recover_lock(s.core.state.lock())
            .entries
            .get(token.identity())
            .unwrap()
            .entry
            .root
            .load();
        assert_ne!(moved, value);
        let request = token.request(Value::Unit).unwrap();
        drive();
        assert_eq!(request.poll().unwrap(), Value::I64(73));
    });
}
#[test]
fn unattached_producers_execute_only_on_selected_mutator() {
    fixture(64, |s| {
        unsafe fn check(_: &Environment<'_>, value: Value) -> Result<Value, String> {
            assert!(gc::callback_mutator_registered());
            assert_ne!(crate::scheduler::willow_sched_current_task(), 0);
            if let Value::I64(owner) = value {
                assert_eq!(
                    std::ptr::from_ref(crate::runtime::current()) as usize as i64,
                    owner
                );
            } else {
                panic!("scalar");
            }
            Ok(value)
        }
        let descriptor = s.descriptor(abi::I64, abi::I64, abi::REQUEST);
        // SAFETY: no captured environment, adapter checks scheduler ownership.
        let token = unsafe { s.register(descriptor, std::ptr::null_mut(), check) }.unwrap();
        let owner = std::ptr::from_ref(crate::runtime::current()) as usize as i64;
        let requests = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..8)
                .map(|_| {
                    let token = token.clone();
                    scope.spawn(move || {
                        assert!(!gc::callback_mutator_registered());
                        let requests: Vec<_> = (0..8)
                            .map(|_| token.request(Value::I64(owner)).unwrap())
                            .collect();
                        assert!(!gc::callback_mutator_registered());
                        requests
                    })
                })
                .collect();
            tasks
                .into_iter()
                .flat_map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        drive();
        for request in requests {
            assert_eq!(request.poll().unwrap(), Value::I64(owner));
        }
        assert_eq!(s.snapshot().dispatched, 64);
    });
}
#[test]
fn bounded_request_admission_and_queued_cancel_reuse_capacity() {
    fixture(2, |s| {
        let token = token(s, abi::BYTES);
        let a = token.request(Value::Bytes(vec![1])).unwrap();
        let b = token.request(Value::Bytes(vec![2])).unwrap();
        assert_eq!(
            status(token.request(Value::Bytes(vec![3]))),
            Status::QueueFull
        );
        assert!(a.cancel());
        assert!(!a.cancel());
        assert_eq!(a.poll().unwrap_err().status, Status::Cancelled);
        let c = token.request(Value::Bytes(vec![3])).unwrap();
        drive();
        assert_eq!(b.poll().unwrap(), Value::Bytes(vec![2]));
        assert_eq!(c.poll().unwrap(), Value::Bytes(vec![3]));
        assert_eq!(s.snapshot().dispatched, 2);
    });
}
#[test]
fn dropping_request_cancels_promptly_without_dispatch() {
    fixture(1, |s| {
        let token = token(s, abi::STRING);
        drop(token.request(Value::String("owned".into())).unwrap());
        assert_eq!(s.snapshot().queued, 0);
        drive();
        assert_eq!(s.snapshot().dispatched, 0);
    });
}
#[test]
fn close_is_idempotent_and_admitted_calls_finish() {
    fixture(1, |s| {
        let token = token(s, abi::I64);
        let request = token.request(Value::I64(7)).unwrap();
        assert_eq!(token.close(), Status::Closed);
        assert_eq!(token.close(), Status::Closed);
        assert_eq!(status(token.request(Value::I64(8))), Status::Closed);
        drive();
        assert_eq!(request.poll().unwrap(), Value::I64(7));
    });
}
#[test]
fn stale_generation_and_cross_scheduler_descriptor_rejected() {
    fixture(1, |s| {
        let a = token(s, abi::I64);
        let old = a.identity();
        let descriptor = a.descriptor();
        drop(a);
        let b = token(s, abi::I64);
        assert_eq!(old.slot, b.identity().slot);
        assert_ne!(old.generation, b.identity().generation);
        assert_eq!(
            status(s.request(old, descriptor, Value::I64(1))),
            Status::InvalidCallback
        );
        let mut wrong = b.descriptor();
        wrong.scheduler += 1;
        assert_eq!(
            status(s.request(b.identity(), wrong, Value::I64(1))),
            Status::SchemaMismatch
        );
    });
}
#[test]
fn exhausted_slots_retire_without_aba() {
    let mut slots = Slots::default();
    let first = slots.insert(11).unwrap();
    let last = slots.exhaust_generation(first);
    assert_eq!(slots.remove(last), Some(11));
    let fresh = slots.insert(12).unwrap();
    assert_ne!(fresh.slot, first.slot);
    assert!(slots.get(first).is_none());
    assert!(slots.get(last).is_none());
}
#[test]
fn schema_revision_capability_and_result_mismatch() {
    fixture(1, |s| {
        for change in 0..5 {
            let mut d = s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST);
            match change {
                0 => d.revision += 1,
                1 => d.argument = 99,
                2 => d.result = 99,
                3 => d.capability = 99,
                _ => d.scheduler += 1,
            }
            // SAFETY: no environment; invalid descriptors must reject before use.
            assert_eq!(
                // SAFETY: null environment and rejected descriptor.
                status(unsafe { s.register(d, std::ptr::null_mut(), echo) }),
                Status::SchemaMismatch
            );
        }
        let t = token(s, abi::I64);
        assert_eq!(
            status(t.request(Value::String("wrong".into()))),
            Status::SchemaMismatch
        );
        assert_eq!(t.notify(Value::I64(1)), Status::SchemaMismatch);
        unsafe fn wrong(_: &Environment<'_>, _: Value) -> Result<Value, String> {
            Ok(Value::Unit)
        }
        // SAFETY: no captures; deliberately wrong owned output for schema test.
        let t = unsafe { s.register(t.descriptor(), std::ptr::null_mut(), wrong) }.unwrap();
        let request = t.request(Value::I64(1)).unwrap();
        drive();
        assert_eq!(request.poll().unwrap_err().status, Status::SchemaMismatch);
    });
}
#[test]
fn registration_failure_after_root_acquisition_rolls_back() {
    fixture(1, |s| {
        s.stop();
        let before = gc::runtime_root_count();
        // SAFETY: a real managed scalar exercises root acquisition/rollback.
        let object = unsafe { gc::willow_alloc_object(0, 8) };
        // SAFETY: echo ignores the environment; stopped admission unwinds ownership.
        assert_eq!(
            // SAFETY: initialized environment retained across the validated call.
            status(unsafe {
                s.register(
                    s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                    object,
                    echo,
                )
            }),
            Status::RuntimeStopped
        );
        assert_eq!(gc::runtime_root_count(), before);
    });
}
#[test]
fn shutdown_resolves_queued_requests_and_tokens_outlive_owner() {
    let _runtime = gc::isolated_runtime();
    let registration = gc::MutatorRegistration::new();
    let s = Scheduler::new(2).unwrap();
    let token = token(&s, abi::I64);
    let request = token.request(Value::I64(1)).unwrap();
    s.stop();
    assert_eq!(request.poll().unwrap_err().status, Status::RuntimeStopped);
    assert_eq!(status(token.request(Value::I64(2))), Status::RuntimeStopped);
    drop(s);
    drive();
    drop(registration);
    std::thread::spawn(move || {
        drop(token);
        drop(request);
    })
    .join()
    .unwrap();
    assert_eq!(gc::runtime_root_count(), 0);
}
#[test]
fn close_acquire_race_has_one_admission_linearization() {
    fixture(64, |s| {
        let token = token(s, abi::I64);
        let barrier = Barrier::new(3);
        let requests = std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                barrier.wait();
                (0..64)
                    .map(|i| token.request(Value::I64(i)))
                    .collect::<Vec<_>>()
            });
            let closer = scope.spawn(|| {
                barrier.wait();
                token.close();
            });
            barrier.wait();
            closer.join().unwrap();
            producer.join().unwrap()
        });
        drive();
        for request in requests {
            match request {
                Ok(r) => {
                    r.poll().unwrap();
                }
                Err(e) => assert_eq!(e, Status::Closed),
            }
        }
        assert_eq!(status(token.request(Value::I64(0))), Status::Closed);
    });
}

struct Gate {
    entered: mpsc::SyncSender<()>,
    release: mpsc::Receiver<()>,
}
static GATE: crate::runtime::PerRuntime<Mutex<Option<Gate>>> =
    crate::runtime::PerRuntime::new(|| Mutex::new(None));
unsafe fn gated(_: &Environment<'_>, value: Value) -> Result<Value, String> {
    let gate = recover_lock(GATE.lock()).take().unwrap();
    gate.entered.send(()).unwrap();
    // SAFETY: only native channel values survive this test's explicit idle region.
    let _idle = unsafe { gc::IdleMutator::enter() };
    gate.release
        .recv_timeout(Duration::from_secs(20))
        .expect("test release signal");
    Ok(value)
}
fn gated_token(s: &Scheduler) -> (Token, mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    *recover_lock(GATE.lock()) = Some(Gate {
        entered: entered_tx,
        release: release_rx,
    });
    // SAFETY: adapter holds no managed capture and waits only on native signals.
    let token = unsafe {
        s.register(
            s.descriptor(abi::I64, abi::I64, abi::REQUEST),
            std::ptr::null_mut(),
            gated,
        )
    }
    .unwrap();
    (token, entered_rx, release_tx)
}
#[test]
fn cancel_running_discards_result_after_normal_cleanup() {
    fixture(1, |s| {
        let (token, entered, release) = gated_token(s);
        let request = token.request(Value::I64(8)).unwrap();
        std::thread::scope(|scope| {
            let request = &request;
            scope.spawn(move || {
                entered.recv_timeout(Duration::from_secs(20)).unwrap();
                assert_eq!(s.snapshot().running, 1);
                assert!(request.cancel());
                assert_eq!(request.poll().unwrap_err().status, Status::Cancelled);
                release.send(()).unwrap();
            });
            drive();
        });
        assert_eq!(request.poll().unwrap_err().status, Status::Consumed);
        assert_eq!(s.snapshot().released, 1);
    });
}
#[test]
fn shutdown_waits_for_running_and_rejects_racing_wakes() {
    fixture(2, |s| {
        let (token, entered, release) = gated_token(s);
        let running = token.request(Value::I64(8)).unwrap();
        let queued = token.request(Value::I64(9)).unwrap();
        std::thread::scope(|scope| {
            let token = &token;
            let queued = &queued;
            scope.spawn(move || {
                entered.recv_timeout(Duration::from_secs(20)).unwrap();
                s.stop();
                assert_eq!(s.snapshot().running, 1);
                assert_eq!(queued.poll().unwrap_err().status, Status::RuntimeStopped);
                assert_eq!(
                    status(token.request(Value::I64(10))),
                    Status::RuntimeStopped
                );
                release.send(()).unwrap();
                assert_eq!(s.shutdown(), Status::Closed);
                assert_eq!(s.snapshot().running, 0);
            });
            drive();
        });
        assert_eq!(running.poll().unwrap(), Value::I64(8));
    });
}
#[test]
fn foreign_wait_uses_completion_signal() {
    fixture(1, |s| {
        let token = token(s, abi::I64);
        let request = token.request(Value::I64(42)).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| request.wait());
            drive();
            assert_eq!(waiter.join().unwrap().unwrap(), Value::I64(42));
        });
    });
}
#[test]
fn attached_thread_cannot_block_or_bypass_affinity() {
    fixture(1, |s| {
        let token = token(s, abi::I64);
        let request = token.request(Value::I64(42)).unwrap();
        assert_eq!(request.wait().unwrap_err().status, Status::WouldBlock);
        assert_eq!(s.shutdown(), Status::WouldBlock);
        assert_eq!(request.poll().unwrap_err().status, Status::RuntimeStopped);
    });
}
#[test]
fn registration_requires_selected_mutator() {
    fixture(1, |s| {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert_eq!(status(Scheduler::new(1)), Status::InvalidContext);
                    // SAFETY: null environment; context validation must reject.
                    assert_eq!(
                        // SAFETY: initialized environment retained across the validated call.
                        status(unsafe {
                            s.register(
                                s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                                std::ptr::null_mut(),
                                echo,
                            )
                        }),
                        Status::InvalidContext
                    );
                    let _registration = gc::MutatorRegistration::new();
                    // SAFETY: attached to another runtime, still rejected before root access.
                    assert_eq!(
                        // SAFETY: initialized environment retained across the validated call.
                        status(unsafe {
                            s.register(
                                s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                                std::ptr::null_mut(),
                                echo,
                            )
                        }),
                        Status::InvalidContext
                    );
                })
                .join()
                .unwrap();
        });
    });
}
#[test]
fn rust_panic_is_contained_and_error_message_sanitized() {
    fixture(1, |s| {
        unsafe fn panic_adapter(_: &Environment<'_>, _: Value) -> Result<Value, String> {
            panic!("private panic payload");
        }
        unsafe fn error_adapter(_: &Environment<'_>, _: Value) -> Result<Value, String> {
            Err("bad\n\u{1b}[31m".repeat(300))
        }
        for invoke in [panic_adapter as Invoke, error_adapter] {
            // SAFETY: no managed captures; deliberately failing Rust adapters.
            let token = unsafe {
                s.register(
                    s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                    std::ptr::null_mut(),
                    invoke,
                )
            }
            .unwrap();
            let request = token.request(Value::Unit).unwrap();
            drive();
            let failure = request.poll().unwrap_err();
            assert_eq!(failure.status, Status::CallbackFailed);
            assert!(!failure.message.chars().any(char::is_control));
            assert!(failure.message.chars().count() <= 1024);
            assert!(!failure.message.contains("private panic payload"));
        }
    });
}
#[test]
fn recoverable_willow_panic_is_consumed_before_poll_returns() {
    fixture(1, |s| {
        unsafe fn raises(_: &Environment<'_>, _: Value) -> Result<Value, String> {
            crate::panic_context::raise_language_message("callback\nfailed");
            Ok(Value::Unit)
        }
        // SAFETY: standard language-panic return protocol, no captured pointers.
        let token = unsafe {
            s.register(
                s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                std::ptr::null_mut(),
                raises,
            )
        }
        .unwrap();
        let request = token.request(Value::Unit).unwrap();
        drive();
        assert_eq!(request.poll().unwrap_err(), failed("callbackfailed"));
        assert_eq!(crate::panic_context::willow_panic_active(), 0);
        let healthy = super::tests::token(s, abi::I64);
        let request = healthy.request(Value::I64(3)).unwrap();
        drive();
        assert_eq!(request.poll().unwrap(), Value::I64(3));
    });
}
static RECURSIVE: crate::runtime::PerRuntime<Mutex<Option<Token>>> =
    crate::runtime::PerRuntime::new(|| Mutex::new(None));
static DEPTH: crate::runtime::PerRuntime<AtomicUsize> =
    crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
#[test]
fn recursive_notify_is_bounded_fifo_without_stack_recursion() {
    fixture(1, |s| {
        unsafe fn recurse(_: &Environment<'_>, value: Value) -> Result<Value, String> {
            assert_eq!(DEPTH.fetch_add(1, Ordering::SeqCst), 0);
            if let Value::I64(n) = value
                && n != 0
            {
                let token = recover_lock(RECURSIVE.lock()).as_ref().unwrap().clone();
                assert_eq!(token.notify(Value::I64(n - 1)), Status::Accepted);
                assert_eq!(token.notify(Value::I64(100)), Status::QueueFull);
            }
            DEPTH.fetch_sub(1, Ordering::SeqCst);
            Ok(Value::Unit)
        }
        // SAFETY: static adapter, no managed captures; owned notification values.
        let token = unsafe {
            s.register(
                s.descriptor(abi::I64, abi::UNIT, abi::NOTIFY),
                std::ptr::null_mut(),
                recurse,
            )
        }
        .unwrap();
        *recover_lock(RECURSIVE.lock()) = Some(token.clone());
        assert_eq!(token.notify(Value::I64(64)), Status::Accepted);
        drive();
        recover_lock(RECURSIVE.lock()).take();
        assert_eq!(s.snapshot().dispatched, 65);
    });
}
#[test]
fn dispatcher_cancellation_resolves_work_and_preserves_tokens() {
    fixture(1, |s| {
        let token = token(s, abi::I64);
        let request = token.request(Value::I64(1)).unwrap();
        crate::scheduler::willow_sched_cancel(s.core.task.load(Ordering::Acquire));
        drive();
        assert_eq!(request.poll().unwrap_err().status, Status::RuntimeStopped);
        assert_eq!(status(token.request(Value::I64(2))), Status::RuntimeStopped);
    });
}
#[test]
fn scaling_counts_and_fragmented_reuse_return_resources_to_baseline() {
    for n in [1, 8, 64] {
        fixture(n, |s| {
            for _ in 0..8 {
                let tokens: Vec<_> = (0..n).map(|_| token(s, abi::I64)).collect();
                let requests: Vec<_> = tokens
                    .iter()
                    .map(|t| t.request(Value::I64(1)).unwrap())
                    .collect();
                for request in requests.iter().step_by(2) {
                    request.cancel();
                }
                drop(tokens);
                drive();
                assert_eq!(s.snapshot().slots, 0);
                assert_eq!(s.snapshot().queued, 0);
            }
            let snapshot = s.snapshot();
            assert_eq!(snapshot.admitted, (n * 8) as u64);
            assert_eq!(snapshot.released, (n * 8) as u64);
            assert_eq!(snapshot.dispatched, (n / 2 * 8) as u64);
        });
    }
}

#[test]
fn injected_slot_allocation_failure_unroots_partial_registration() {
    fixture(1, |s| {
        let before = gc::runtime_root_count();
        recover_lock(s.core.state.lock()).entries.fail_next_insert = true;
        // SAFETY: scalar allocation, no collections before root registration.
        let object = unsafe { gc::willow_alloc_object(0, 8) };
        // SAFETY: echo ignores its rooted environment; slot insertion is faulted.
        let result = unsafe {
            s.register(
                s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                object,
                echo,
            )
        };
        assert_eq!(status(result), Status::ResourceExhausted);
        assert_eq!(gc::runtime_root_count(), before);
        assert_eq!(s.snapshot().roots, 0);
        drop(token(s, abi::I64));
    });
}
#[test]
fn cancel_dispatch_race_never_double_releases_or_completes() {
    fixture(1, |s| {
        let token = token(s, abi::I64);
        for i in 0..64 {
            let request = token.request(Value::I64(i)).unwrap();
            let barrier = Barrier::new(2);
            std::thread::scope(|scope| {
                let canceller = scope.spawn(|| {
                    barrier.wait();
                    request.cancel()
                });
                barrier.wait();
                drive();
                let cancelled = canceller.join().unwrap();
                if cancelled {
                    assert_eq!(request.poll().unwrap_err().status, Status::Cancelled);
                } else {
                    assert_eq!(request.poll().unwrap(), Value::I64(i));
                }
                assert_eq!(request.poll().unwrap_err().status, Status::Consumed);
            });
        }
        assert_eq!(s.snapshot().admitted, 64);
        assert_eq!(s.snapshot().released, 64);
        assert!(s.snapshot().dispatched <= 64);
    });
}
#[test]
fn owned_native_allocations_drop_after_every_terminal_path() {
    for exit in ["complete", "cancel", "close", "shutdown", "drop"] {
        fixture(1, |s| {
            let token = token(s, abi::BYTES);
            let entry = Arc::downgrade(
                &recover_lock(s.core.state.lock())
                    .entries
                    .get(token.identity())
                    .unwrap()
                    .entry,
            );
            let request = token.request(Value::Bytes(vec![7; 4096])).unwrap();
            let completion = Arc::downgrade(&request.completion);
            match exit {
                "cancel" => {
                    request.cancel();
                }
                "close" => {
                    token.close();
                }
                "shutdown" => s.stop(),
                _ => {}
            }
            drop(token);
            if exit == "drop" {
                drop(request);
                drive();
            } else {
                drive();
                drop(request);
            }
            assert!(
                entry.upgrade().is_none(),
                "environment allocation retained: {exit}"
            );
            assert!(
                completion.upgrade().is_none(),
                "completion/payload allocation retained: {exit}"
            );
        });
    }
}
#[test]
fn indexed_storage_operation_counts_are_linear_under_fragmentation() {
    for n in [1, 8, 64] {
        let mut queue = Queue::new(n);
        let mut slots = Slots::default();
        for _ in 0..8 {
            let ids: Vec<_> = (0..n).map(|i| slots.insert(i).unwrap()).collect();
            let queued: Vec<_> = ids.iter().map(|id| queue.push(*id).unwrap()).collect();
            for id in queued.iter().step_by(2) {
                let token = queue.remove(*id).unwrap();
                assert!(slots.remove(token).is_some());
            }
            while let Some(id) = queue.pop() {
                assert!(slots.remove(id).is_some());
            }
        }
        assert_eq!(slots.len, 0);
        assert_eq!(slots.operations(), 16 * n);
        assert!(queue.operations() <= 40 * n);
        eprintln!(
            "callback_storage n={n} rounds=8 slot_ops={} queue_ops={}",
            slots.operations(),
            queue.operations()
        );
    }
}

#[willow_runtime_macros::ffi_boundary]
unsafe extern "C" fn wire_echo(_: *mut u8, input: abi::View, output: *mut *mut c_void) -> u32 {
    // SAFETY: dispatch owns the borrowed native view and writable output.
    unsafe { wire::willow_callback_value_new(input, output) as u32 }
}
#[test]
fn wire_copies_inputs_transfers_results_and_releases_all_handles() {
    fixture(1, |s| {
        for (schema, bytes, scalar) in [
            (abi::I64, vec![], -91),
            (abi::STRING, "日\0本".as_bytes().to_vec(), 0),
            (abi::BYTES, vec![0, 255], 0),
        ] {
            let mut bytes = bytes;
            let original = bytes.clone();
            let mut token = std::ptr::null_mut();
            let mut clone = std::ptr::null_mut();
            let mut request = std::ptr::null_mut();
            let mut result = std::ptr::null_mut();
            let mut descriptor = s.descriptor(schema, schema, abi::REQUEST);
            // SAFETY: all opaque handles and outputs are live/owned through matching
            // release; input byte buffers outlive each copying ABI call.
            unsafe {
                assert_eq!(
                    wire::willow_callback_descriptor(
                        s,
                        schema,
                        schema,
                        abi::REQUEST,
                        &mut descriptor
                    ),
                    Status::Accepted
                );
                assert_eq!(
                    wire::willow_callback_register(
                        s,
                        descriptor,
                        std::ptr::null_mut(),
                        wire_echo,
                        &mut token
                    ),
                    Status::Accepted
                );
                assert_eq!(
                    wire::willow_callback_clone(token, &mut clone),
                    Status::Accepted
                );
                let view = abi::View {
                    schema,
                    scalar,
                    data: bytes.as_ptr(),
                    len: bytes.len(),
                };
                assert_eq!(
                    wire::willow_callback_request(clone, view, &mut request),
                    Status::Accepted
                );
                bytes.fill(b'X');
                assert_eq!(wire::willow_callback_close(token), Status::Closed);
                wire::willow_callback_release(token);
                wire::willow_callback_release(clone);
                assert_eq!(
                    wire::willow_callback_poll(request, &mut result),
                    Status::Pending
                );
                assert!(result.is_null());
                drive();
                assert_eq!(
                    wire::willow_callback_poll(request, &mut result),
                    Status::Accepted
                );
                let mut output = abi::View {
                    schema: 99,
                    scalar: 0,
                    data: std::ptr::null(),
                    len: 0,
                };
                assert_eq!(
                    wire::willow_callback_value_view(result, &mut output),
                    Status::Accepted
                );
                assert_eq!(output.schema, schema);
                if schema == abi::I64 {
                    assert_eq!(output.scalar, scalar);
                } else {
                    assert_eq!(
                        std::slice::from_raw_parts(output.data, output.len),
                        original
                    );
                }
                wire::willow_callback_value_release(result);
                assert_eq!(
                    wire::willow_callback_poll(request, &mut result),
                    Status::Consumed
                );
                assert!(result.is_null());
                wire::willow_callback_request_release(request);
            }
        }
    });
}
#[test]
fn wire_rejects_invalid_utf8_null_extent_and_unknown_schema() {
    let mut output = std::ptr::null_mut();
    for view in [
        abi::View {
            schema: abi::STRING,
            scalar: 0,
            data: [255u8].as_ptr(),
            len: 1,
        },
        abi::View {
            schema: abi::BYTES,
            scalar: 0,
            data: std::ptr::null(),
            len: 1,
        },
        abi::View {
            schema: 99,
            scalar: 0,
            data: std::ptr::null(),
            len: 0,
        },
        abi::View {
            schema: abi::BYTES,
            scalar: 0,
            data: [0u8].as_ptr(),
            len: usize::MAX,
        },
    ] {
        // SAFETY: initialized byte buffers; invalid extents are rejected before read.
        assert_eq!(
            // SAFETY: initialized input or an extent rejected before access.
            unsafe { wire::willow_callback_value_new(view, &mut output) },
            Status::SchemaMismatch
        );
        assert!(output.is_null());
    }
}
#[test]
fn wire_scheduler_cancel_shutdown_and_notify_lifecycle() {
    fixture(1, |_| {
        let mut scheduler = std::ptr::null_mut();
        let mut token = std::ptr::null_mut();
        let mut request = std::ptr::null_mut();
        let view = abi::View {
            schema: abi::UNIT,
            scalar: 0,
            data: std::ptr::null(),
            len: 0,
        };
        // SAFETY: every opaque handle is uniquely released after all borrows;
        // registration uses no managed capture, and native views have no bytes.
        unsafe {
            assert_eq!(
                wire::willow_callback_scheduler_new(1, &mut scheduler),
                Status::Accepted
            );
            let descriptor = (&*scheduler).descriptor(abi::UNIT, abi::UNIT, abi::REQUEST);
            assert_eq!(
                wire::willow_callback_register(
                    scheduler,
                    descriptor,
                    std::ptr::null_mut(),
                    wire_echo,
                    &mut token
                ),
                Status::Accepted
            );
            assert_eq!(
                wire::willow_callback_request(token, view, &mut request),
                Status::Accepted
            );
            assert_eq!(wire::willow_callback_cancel(request), Status::Cancelled);
            wire::willow_callback_request_release(request);
            wire::willow_callback_release(token);
            let descriptor = (&*scheduler).descriptor(abi::UNIT, abi::UNIT, abi::NOTIFY);
            assert_eq!(
                wire::willow_callback_register(
                    scheduler,
                    descriptor,
                    std::ptr::null_mut(),
                    wire_echo,
                    &mut token
                ),
                Status::Accepted
            );
            assert_eq!(wire::willow_callback_notify(token, view), Status::Accepted);
            assert_eq!(wire::willow_callback_notify(token, view), Status::QueueFull);
            drive();
            assert_eq!(
                wire::willow_callback_shutdown(scheduler),
                Status::WouldBlock
            );
            wire::willow_callback_scheduler_release(scheduler);
            drive();
            wire::willow_callback_release(token);
        }
    });
}

static WAITING: crate::runtime::PerRuntime<Mutex<Option<Request>>> =
    crate::runtime::PerRuntime::new(|| Mutex::new(None));
#[test]
fn scheduler_worker_cannot_wait_on_another_callback() {
    fixture(2, |s| {
        unsafe fn waiting(_: &Environment<'_>, _: Value) -> Result<Value, String> {
            let requests = recover_lock(WAITING.lock());
            assert_ne!(crate::scheduler::willow_sched_current_task(), 0);
            assert_eq!(
                requests.as_ref().unwrap().wait().unwrap_err().status,
                Status::WouldBlock
            );
            Ok(Value::Unit)
        }
        // SAFETY: no captures; adapter exercises the nonblocking wait gate.
        let waiter = unsafe {
            s.register(
                s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                std::ptr::null_mut(),
                waiting,
            )
        }
        .unwrap();
        let first = waiter.request(Value::Unit).unwrap();
        let peer = token(s, abi::I64);
        *recover_lock(WAITING.lock()) = Some(peer.request(Value::I64(5)).unwrap());
        drive();
        assert_eq!(first.poll().unwrap(), Value::Unit);
        let peer_request = recover_lock(WAITING.lock()).take().unwrap();
        assert_eq!(peer_request.poll().unwrap(), Value::I64(5));
    });
}
#[test]
fn foreign_final_release_races_collection_without_stale_root_slots() {
    fixture(64, |s| {
        let tokens: Vec<_> = (0..64)
            .map(|_| {
                // SAFETY: initialize a scalar managed capture on this mutator.
                let object = unsafe { gc::willow_alloc_object(0, 8) };
                // SAFETY: echo ignores the live environment, rooted by registration.
                unsafe {
                    s.register(
                        s.descriptor(abi::UNIT, abi::UNIT, abi::REQUEST),
                        object,
                        echo,
                    )
                }
                .unwrap()
            })
            .collect();
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            let barrier_ref = &barrier;
            let releaser = scope.spawn(move || {
                barrier_ref.wait();
                drop(tokens);
            });
            barrier.wait();
            gc::willow_gc_collect();
            releaser.join().unwrap();
        });
        assert_eq!(s.snapshot().roots, 0);
        gc::willow_gc_collect();
    });
}
#[test]
fn dispatcher_cancellation_during_execution_keeps_owned_cleanup() {
    fixture(1, |s| {
        let (token, entered, release) = gated_token(s);
        let request = token.request(Value::I64(5)).unwrap();
        let owner = crate::runtime::current();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                owner.select_for_thread();
                entered.recv_timeout(Duration::from_secs(20)).unwrap();
                crate::scheduler::willow_sched_cancel(s.core.task.load(Ordering::Acquire));
                release.send(()).unwrap();
            });
            drive();
        });
        assert_eq!(request.poll().unwrap(), Value::I64(5));
        assert_eq!(s.snapshot().released, 1);
        assert_eq!(status(token.request(Value::I64(6))), Status::RuntimeStopped);
    });
}
