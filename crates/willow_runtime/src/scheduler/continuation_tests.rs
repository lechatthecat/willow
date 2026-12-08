//! Explicit initialization, same-task calls, spawn and continuation cancellation.
use super::*;
use crate::async_frame::{async_frame_slot_offset, frame_terminal_status};
use crate::runtime::isolated_runtime;
use crate::scheduler::{
    reset_global_scheduler_for_test, willow_sched_cancel, willow_sched_current_task,
    willow_sched_run_until,
};
use crate::task::{RUNTIME_POLL_PENDING, RUNTIME_POLL_YIELD};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use willow_abi::{async_frame, compiler_frame_descriptor as descriptor_abi};

/// Frame slots of the test function `rec(depth, leaf)`.
const STATE: usize = willow_abi::continuation_frame::PARAMETER_SLOT;
const STACK: usize = STATE + 1;
const DEPTH: usize = STATE + 2;
const CHILD: usize = STATE + 3;
const LEAF: usize = STATE + 4;
const SLOTS: i64 = (STATE + 5) as i64;
const FRAME_BYTES: u64 = (SLOTS as u64 + async_frame::HEADER_WORDS as u64) * 8;
// One recursive SCC: every activation owns an independently allocated frame.
static LAYOUT: [u64; descriptor_abi::HEADER_WORDS + 1 + descriptor_abi::TRAILER_WORDS] = {
    let mut words = [0; descriptor_abi::HEADER_WORDS + 1 + descriptor_abi::TRAILER_WORDS];
    words[descriptor_abi::OWN_BYTES_WORD] = FRAME_BYTES;
    words[descriptor_abi::BITMAP_WORDS_WORD] = 1;
    words[descriptor_abi::HEADER_WORDS] = 1 << (CHILD + async_frame::HEADER_WORDS as usize);
    words[descriptor_abi::HEADER_WORDS + 1 + descriptor_abi::CAPACITY_WORD] = FRAME_BYTES;
    words[descriptor_abi::HEADER_WORDS + 1 + descriptor_abi::SCC_WORD] = 1;
    words
};

/// Leaf behaviour: finish at once, yield once, or park until cancelled.
const LEAF_READY: i64 = 0;
const LEAF_YIELD: i64 = 1;
const LEAF_PARK: i64 = 2;
/// `LEAF_YIELDS + n` (n >= 1): yield n times before finishing.
const LEAF_YIELDS: i64 = 10;

const STATE_START: i64 = 0;
const STATE_AWAITING: i64 = 1;
const STATE_LEAF_SUSPENDED: i64 = 2;

static TEST_LOCK: Mutex<()> = Mutex::new(());
static OBSERVED_TASKS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static CLEANUPS: Mutex<Vec<i64>> = Mutex::new(Vec::new());
static POLLS: AtomicU64 = AtomicU64::new(0);

fn slot(frame: *mut c_void, n: usize) -> *mut i64 {
    // SAFETY: test frames are allocated with `SLOTS` data slots.
    unsafe { (frame as *mut u8).add(async_frame_slot_offset(n)).cast() }
}

fn get(frame: *mut c_void, n: usize) -> i64 {
    // SAFETY: the slot lies inside the live test frame.
    unsafe { *slot(frame, n) }
}

fn set(frame: *mut c_void, n: usize, value: i64) {
    // SAFETY: the slot lies inside the live test frame.
    unsafe { *slot(frame, n) = value };
}

/// Initialization stores arguments and continuation entries without spawning.
extern "C" fn rec_ctor(depth: i64, leaf: i64) -> *mut c_void {
    // SAFETY: immutable descriptor covers all test slots and has one recursive component.
    let frame = unsafe {
        crate::compiler_frame::willow_compiler_frame_prepare(std::ptr::null_mut(), LAYOUT.as_ptr())
    }
    .cast();
    set(frame, DEPTH, depth);
    set(frame, LEAF, leaf);
    set(
        frame,
        willow_abi::continuation_frame::POLL_SLOT,
        rec_poll as *const () as i64,
    );
    set(
        frame,
        willow_abi::continuation_frame::CANCEL_SLOT,
        rec_cancel as *const () as i64,
    );
    frame
}

fn finish(frame: *mut c_void, result: i32) -> i32 {
    if result == RUNTIME_POLL_READY {
        OBSERVED_TASKS
            .lock()
            .unwrap()
            .push(willow_sched_current_task());
        return RUNTIME_POLL_READY;
    }
    set(frame, STATE, STATE_AWAITING);
    result
}

/// Retire the completed callee after its result is consumed, as compiled
/// code does after a direct await. The runtime retires a panicked callee
/// itself, and a pending callee stays rooted by its stack entry.
fn retire_ready_child(frame: *mut c_void, result: i32) -> i32 {
    if result == RUNTIME_POLL_READY {
        // SAFETY: the callee completed in this task, its own callee was
        // retired when it completed, and nothing reads its slots again.
        unsafe {
            crate::compiler_frame::willow_compiler_frame_retire(get(frame, CHILD) as *mut u8)
        };
    }
    result
}

unsafe extern "C" fn rec_poll(frame: *mut c_void) -> i32 {
    POLLS.fetch_add(1, Ordering::SeqCst);
    let stack = slot(frame, STACK).cast::<*mut c_void>();
    match get(frame, STATE) {
        STATE_START => {
            let depth = get(frame, DEPTH);
            if depth == 0 {
                return match get(frame, LEAF) {
                    LEAF_READY => finish(frame, RUNTIME_POLL_READY),
                    leaf if leaf > LEAF_YIELDS => {
                        set(frame, LEAF, leaf - 1);
                        set(frame, STATE, STATE_LEAF_SUSPENDED);
                        RUNTIME_POLL_YIELD
                    }
                    LEAF_YIELD => {
                        set(frame, STATE, STATE_LEAF_SUSPENDED);
                        RUNTIME_POLL_YIELD
                    }
                    _ => {
                        set(frame, STATE, STATE_LEAF_SUSPENDED);
                        RUNTIME_POLL_PENDING
                    }
                };
            }
            let child = rec_ctor(depth - 1, get(frame, LEAF));
            set(frame, CHILD, child as i64);
            // SAFETY: both frames are live; the stack word is this site's slot.
            let entered = unsafe { willow_frame_enter(frame, stack, child) };
            finish(frame, retire_ready_child(frame, entered))
        }
        STATE_AWAITING => {
            // SAFETY: the stack word belongs to this direct-await site.
            let resumed = unsafe { willow_frame_resume(stack, get(frame, CHILD) as *mut c_void) };
            finish(frame, retire_ready_child(frame, resumed))
        }
        _ if get(frame, LEAF) > LEAF_YIELDS => {
            set(frame, LEAF, get(frame, LEAF) - 1);
            RUNTIME_POLL_YIELD
        }
        _ => finish(frame, RUNTIME_POLL_READY),
    }
}

unsafe extern "C" fn rec_cancel(frame: *mut c_void) {
    // SAFETY: the stack word belongs to this frame's direct-await site.
    unsafe { willow_frame_unwind(slot(frame, STACK).cast()) };
    CLEANUPS.lock().unwrap().push(get(frame, DEPTH));
}

fn reset() -> std::sync::MutexGuard<'static, ()> {
    let lock = TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    OBSERVED_TASKS.lock().unwrap().clear();
    CLEANUPS.lock().unwrap().clear();
    POLLS.store(0, Ordering::SeqCst);
    take_observed_max_depth();
    lock
}

/// Explicit spawn is the only publication point.
fn spawn_rec(depth: i64, leaf: i64) -> (u64, *mut c_void) {
    assert_eq!(
        willow_sched_current_task(),
        0,
        "test driver runs outside a task"
    );
    let frame = rec_ctor(depth, leaf);
    assert_eq!(get(frame, 1), 0, "init creates no task identity");
    // SAFETY: The constructor initialized the explicit continuation entries.
    let id = unsafe { willow_frame_spawn(frame) } as u64;
    assert_ne!(id, 0);
    assert_eq!(
        get(frame, 1) as u64,
        id,
        "identity installed before publication"
    );
    (id, frame)
}

#[test]
fn ordinary_call_chain_runs_in_one_task() {
    let _lock = reset();
    let _guard = isolated_runtime();
    reset_global_scheduler_for_test();
    let (id, frame) = spawn_rec(8, LEAF_YIELD);
    willow_sched_run_until(id);
    let observed = OBSERVED_TASKS.lock().unwrap().clone();
    assert_eq!(observed.len(), 9, "every activation completes once");
    assert!(
        observed.iter().all(|task| *task == id),
        "{observed:?} != {id}"
    );
    assert_eq!(take_observed_max_depth(), 8);
    // SAFETY: the root frame is still referenced by this test.
    let status = unsafe { frame_terminal_status(frame) };
    assert_eq!(status, crate::async_frame::WILLOW_FRAME_STATUS_COMPLETED);
    assert_eq!(get(frame, STACK), 0, "the nested stack is released");
}

#[test]
fn ordinary_call_completing_synchronously_needs_no_stack() {
    let _lock = reset();
    let _guard = isolated_runtime();
    reset_global_scheduler_for_test();
    let (id, frame) = spawn_rec(1, LEAF_READY);
    willow_sched_run_until(id);
    assert_eq!(OBSERVED_TASKS.lock().unwrap().as_slice(), &[id, id]);
    // The fast path polls the callee once and never builds a stack.
    assert_eq!(take_observed_max_depth(), 0);
    assert_eq!(get(frame, STACK), 0);
}

#[test]
fn deep_recursive_ordinary_call_keeps_native_stack_constant() {
    let _lock = reset();
    let _guard = isolated_runtime();
    reset_global_scheduler_for_test();
    // Far deeper than a native call chain of poll frames could survive on a
    // task stack; the driver polls one frame at a time.
    const DEPTH: i64 = 200_000;
    let (id, _frame) = spawn_rec(DEPTH, LEAF_YIELD);
    willow_sched_run_until(id);
    assert_eq!(OBSERVED_TASKS.lock().unwrap().len(), DEPTH as usize + 1);
    assert_eq!(take_observed_max_depth(), DEPTH as usize);
}

/// Polls of `rec(depth, LEAF_YIELDS + yields)` from spawn to completion.
fn polls_to_complete(depth: i64, yields: i64) -> u64 {
    reset_global_scheduler_for_test();
    POLLS.store(0, Ordering::SeqCst);
    let (id, _frame) = spawn_rec(depth, LEAF_YIELDS + yields);
    willow_sched_run_until(id);
    POLLS.load(Ordering::SeqCst)
}

#[test]
fn each_wake_polls_a_constant_number_of_frames_at_any_depth() {
    let _lock = reset();
    let _guard = isolated_runtime();
    // Extra yields of the innermost frame cost the same number of polls at
    // every depth: a wake polls the outermost frame and the top of the stack,
    // never the activations in between.
    let per_wake: Vec<u64> = [1, 64, 4096]
        .into_iter()
        .map(|depth| {
            let extra = polls_to_complete(depth, 33) - polls_to_complete(depth, 1);
            assert!((32..=64).contains(&extra), "depth {depth}: {extra}");
            extra / 32
        })
        .collect();
    assert!(
        per_wake.iter().all(|&polls| polls == per_wake[0]),
        "{per_wake:?}"
    );
    assert!((1..=2).contains(&per_wake[0]), "{per_wake:?}");
}

#[test]
fn cancelling_a_task_unwinds_nested_frames_innermost_first_once() {
    let _lock = reset();
    let _guard = isolated_runtime();
    reset_global_scheduler_for_test();
    let (id, frame) = spawn_rec(4, LEAF_PARK);
    // Runs until the leaf parks with the whole chain suspended.
    willow_sched_run_until(id);
    assert!(CLEANUPS.lock().unwrap().is_empty());
    willow_sched_cancel(id);
    willow_sched_run_until(id);
    assert_eq!(CLEANUPS.lock().unwrap().as_slice(), &[0, 1, 2, 3, 4]);
    assert!(OBSERVED_TASKS.lock().unwrap().is_empty());
    assert_eq!(get(frame, STACK), 0);
    // Unwinding an already empty site is a no-op: no cleanup runs twice.
    // SAFETY: the stack word belongs to the root frame's direct-await site.
    unsafe { willow_frame_unwind(slot(frame, STACK).cast()) };
    assert_eq!(CLEANUPS.lock().unwrap().len(), 5);
}
