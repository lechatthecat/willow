//! Run with: cargo run -p willow_runtime --example retained_callbacks
//! Compiler-side callback registration plus an unattached Rust producer.
#![no_main]
use willow_abi::callback::{I64, REQUEST, Status};
use willow_runtime::{callbacks, gc, scheduler};

unsafe fn add_capture(
    environment: &callbacks::Environment<'_>,
    input: callbacks::Value,
) -> Result<callbacks::Value, String> {
    let callbacks::Value::I64(input) = input else {
        return Err("expected integer".into());
    };
    // SAFETY: registration below provides a rooted, aligned scalar capture.
    let captured = unsafe { environment.load().cast::<i64>().read() };
    Ok(callbacks::Value::I64(input + captured))
}

#[unsafe(no_mangle)]
pub extern "C" fn willow_user_main() {
    let registration = gc::NativeGcScope::enter();
    let queue = callbacks::Scheduler::new(8).expect("callback queue");
    // SAFETY: allocate one scalar word on this registered mutator.
    let capture = unsafe { gc::willow_alloc_object(0, 8) };
    // SAFETY: the new managed allocation contains one aligned word.
    unsafe {
        capture.cast::<i64>().write(40);
    }
    // SAFETY: add_capture matches the scalar environment, and no collection
    // occurs between allocation and registering this persistent root.
    let token =
        unsafe { queue.register(queue.descriptor(I64, I64, REQUEST), capture, add_capture) }
            .expect("retained callback");
    drop(registration);
    gc::willow_gc_collect();
    let request = std::thread::spawn(move || {
        let request = token.request(callbacks::Value::I64(2)).expect("admission");
        token.close();
        request
    })
    .join()
    .expect("producer");
    scheduler::willow_sched_run();
    assert_eq!(
        request.poll().expect("completion"),
        callbacks::Value::I64(42)
    );
    assert_eq!(queue.shutdown(), Status::Closed);
    scheduler::willow_sched_run();
    assert_eq!(queue.snapshot().roots, 0);
    println!("retained callback: 42; roots released");
}

#[unsafe(no_mangle)]
pub extern "C" fn __willow_static_init() {}
