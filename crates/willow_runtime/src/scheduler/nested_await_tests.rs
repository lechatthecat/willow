//! Runtime tests for same-task direct await. The poll functions below follow
//! the protocol compiler-generated async functions use: arm the constructor,
//! start the frame, enter it, and resume it after a suspension.

use super::*;
use crate::async_frame::{
    async_frame_slot_offset, frame_terminal_status, willow_async_frame_alloc,
};
use crate::runtime::isolated_runtime;
use crate::scheduler::{
    reset_global_scheduler_for_test, willow_sched_cancel, willow_sched_current_task,
    willow_sched_run_until,
};
use crate::task::{RUNTIME_POLL_PENDING, RUNTIME_POLL_YIELD};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Frame slots of the test function `rec(depth, leaf)`.
const STATE: usize = 0;
const STACK: usize = 1;
const DEPTH: usize = 2;
const CHILD: usize = 3;
const LEAF: usize = 4;
const SLOTS: i64 = 5;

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
static LAST_SPAWNED: AtomicU64 = AtomicU64::new(0);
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

fn rec_ctor_addr() -> *const c_void {
    rec_ctor as *const c_void
}

/// Constructor of `rec`: allocate, store arguments, start.
extern "C" fn rec_ctor(depth: i64, leaf: i64) -> *mut c_void {
    let frame = willow_async_frame_alloc(SLOTS, 1 << CHILD);
    set(frame, DEPTH, depth);
    set(frame, LEAF, leaf);
    // SAFETY: the poll and cleanup entries accept this frame layout.
    let id = unsafe {
        willow_frame_start(
            rec_ctor_addr(),
            rec_poll,
            frame,
            rec_cancel as *const c_void,
            0,
        )
    };
    if id != 0 {
        LAST_SPAWNED.store(id as u64, Ordering::SeqCst);
    }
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
            willow_frame_arm(rec_ctor_addr());
            let child = rec_ctor(depth - 1, get(frame, LEAF));
            set(frame, CHILD, child as i64);
            // SAFETY: both frames are live; the stack word is this site's slot.
            let entered = unsafe { willow_frame_enter(frame, stack, child) };
            assert_ne!(entered, -1, "an armed constructor must start nested");
            finish(frame, entered)
        }
        // SAFETY: the stack word belongs to this direct-await site.
        STATE_AWAITING => finish(frame, unsafe {
            willow_frame_resume(stack, get(frame, CHILD) as *mut c_void)
        }),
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
    LAST_SPAWNED.store(0, Ordering::SeqCst);
    POLLS.store(0, Ordering::SeqCst);
    take_observed_max_depth();
    lock
}

/// Spawn `rec(depth, leaf)` as a scheduler task (no arm outside a task).
fn spawn_rec(depth: i64, leaf: i64) -> (u64, *mut c_void) {
    assert_eq!(
        willow_sched_current_task(),
        0,
        "test driver runs outside a task"
    );
    let frame = rec_ctor(depth, leaf);
    let id = LAST_SPAWNED.swap(0, Ordering::SeqCst);
    assert_ne!(id, 0, "an unarmed constructor spawns a task");
    (id, frame)
}

#[test]
fn direct_await_chain_runs_in_one_task() {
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
fn direct_await_completing_synchronously_needs_no_stack() {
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
fn deep_recursive_direct_await_keeps_native_stack_constant() {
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
            assert_eq!(extra % 32, 0, "depth {depth}: {extra}");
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

#[test]
fn unarmed_or_mismatched_constructor_spawns_and_enter_falls_back() {
    let _lock = reset();
    let _guard = isolated_runtime();
    reset_global_scheduler_for_test();
    // Outside a task an armed constructor still spawns.
    willow_frame_arm(rec_ctor_addr());
    let frame = rec_ctor(0, LEAF_READY);
    let spawned = LAST_SPAWNED.load(Ordering::SeqCst);
    assert_ne!(spawned, 0);
    let mut stack: *mut c_void = std::ptr::null_mut();
    // SAFETY: both frames are live; the stack word is a local.
    let entered = unsafe { willow_frame_enter(frame, &mut stack, frame) };
    assert_eq!(entered, -1);
    assert!(stack.is_null());
    // A different armed address is consumed by the next constructor and never matches.
    willow_frame_arm(rec_poll as *const c_void);
    let other = rec_ctor(0, LEAF_READY);
    assert_ne!(LAST_SPAWNED.load(Ordering::SeqCst), spawned);
    // SAFETY: as above.
    assert_eq!(unsafe { willow_frame_enter(other, &mut stack, other) }, -1);
    willow_sched_run_until(LAST_SPAWNED.load(Ordering::SeqCst));
}

#[test]
fn resume_of_an_empty_site_reports_completion() {
    let mut stack: *mut c_void = std::ptr::null_mut();
    // SAFETY: the stack word is a local null word.
    let result = unsafe { willow_frame_resume(&mut stack, std::ptr::null_mut()) };
    assert_eq!(result, RUNTIME_POLL_READY);
}
