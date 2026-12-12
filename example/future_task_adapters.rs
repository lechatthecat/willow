//! Run: cargo run -p willow_runtime --example future_task_adapters
//! An explicit task completion trampoline copies an owned value to Rust; its
//! Rust Future result is then submitted back to a Willow callback task.
#![no_main]
use std::sync::OnceLock;
use willow_abi::callback::{I64, REQUEST, Status};
use willow_runtime::{
    callbacks,
    future_task::{CompletionSource, Executor, Outcome},
    gc, scheduler,
};
static COMPLETION: OnceLock<CompletionSource> = OnceLock::new();
unsafe fn task_completion(
    _: &callbacks::Environment<'_>,
    input: callbacks::Value,
) -> Result<callbacks::Value, String> {
    // In a generated trampoline, copy the completed task's managed result into
    // native storage here. This scalar task needs no managed allocation.
    COMPLETION
        .get()
        .expect("source")
        .complete(Ok(input.clone()))
        .expect("publish once");
    Ok(input)
}
unsafe fn consume(
    _: &callbacks::Environment<'_>,
    value: callbacks::Value,
) -> Result<callbacks::Value, String> {
    Ok(value)
}
#[unsafe(no_mangle)]
pub extern "C" fn willow_user_main() {
    let registration = gc::NativeGcScope::enter();
    let queue = callbacks::Scheduler::new(8).expect("scheduler");
    // SAFETY: both explicit trampolines have no managed captures and own their wire values.
    let (producer, consumer) = unsafe {
        (
            queue
                .register(
                    queue.descriptor(I64, I64, REQUEST),
                    std::ptr::null_mut(),
                    task_completion,
                )
                .expect("producer"),
            queue
                .register(
                    queue.descriptor(I64, I64, REQUEST),
                    std::ptr::null_mut(),
                    consume,
                )
                .expect("consumer"),
        )
    };
    drop(registration);
    let source = CompletionSource::shared();
    let subscription = source.subscribe().expect("subscribe");
    assert!(COMPLETION.set(source).is_ok());
    let owner_thread = std::thread::current();
    let executor = Executor::new(move || owner_thread.unpark());
    let handle = executor
        .create_send(|| async move {
            let callbacks::Value::I64(value) = subscription.await? else {
                return Err("integer result required".into());
            };
            Ok(callbacks::Value::I64(value + 2))
        })
        .expect("Rust Future");
    assert_eq!(executor.poll(&handle), Outcome::Pending);
    let request = producer
        .request(callbacks::Value::I64(40))
        .expect("Willow task");
    producer.close();
    drop(producer);
    scheduler::willow_sched_run();
    assert_eq!(
        request.poll().expect("Willow completion"),
        callbacks::Value::I64(40)
    );
    let (_, Outcome::Ready(value)) = executor.drive_one().expect("completion wake") else {
        panic!("Rust completion");
    };
    let response = consumer.request(value).expect("Rust to Willow");
    consumer.close();
    drop(consumer);
    scheduler::willow_sched_run();
    assert_eq!(
        response.poll().expect("roundtrip"),
        callbacks::Value::I64(42)
    );
    drop(handle);
    executor.shutdown().expect("owner shutdown");
    assert_eq!(queue.shutdown(), Status::Closed);
    scheduler::willow_sched_run();
    assert_eq!(queue.snapshot().roots, 0);
    println!("Willow Task -> Rust Future -> Willow Task: 42; roots released");
}
#[unsafe(no_mangle)]
pub extern "C" fn __willow_static_init() {}
