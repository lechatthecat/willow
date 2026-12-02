use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

/// How many Willow progress Tasks have finished their collections.
static PROGRESS: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

pub fn progressed() {
    let (count, changed) = &PROGRESS;
    *count.lock().unwrap() += 1;
    changed.notify_all();
}

pub fn unknown(text: &str) -> String {
    wait_for_progress(text, 1)
}

pub fn blocking(text: &str) -> String {
    wait_for_progress(text, 2)
}

fn native_callback(stack: &mut [u8; 65536], expected: *const u8, caller: ThreadId) {
    assert_eq!(thread::current().id(), caller);
    assert_eq!(stack.as_ptr(), expected);
    assert_eq!(stack[1234], 42);
}

fn wait_for_progress(text: &str, target: u64) -> String {
    let caller = thread::current().id();
    let mut stack = [42u8; 65536];
    let address = stack.as_ptr();
    native_callback(&mut stack, address, caller);
    let borrowed = text.as_ptr();
    // Block this native call until a Willow Task has collected garbage and
    // reported back. The Task can only run if this call does not hold the
    // scheduler worker or stall the collector.
    let (count, changed) = &PROGRESS;
    let mut seen = count.lock().unwrap();
    while *seen < target {
        let (next, wait) = changed
            .wait_timeout(seen, Duration::from_secs(30))
            .unwrap();
        seen = next;
        assert!(!wait.timed_out(), "foreign call stalled Tasks or GC");
    }
    drop(seen);
    native_callback(&mut stack, address, caller);
    assert_eq!(text.as_ptr(), borrowed);
    text.to_owned()
}
