//! Scheduler scaling and footprint measurements.
//!
//! These are measurements, not assertions about wall-clock time: they print a
//! CSV table and only assert the invariants that must hold regardless of the
//! machine. They are `#[ignore]`d so a slow, allocation-heavy sweep never runs
//! in the normal gate, matching the GC stress suite's convention:
//!
//! ```shell
//! cargo test -p willow_runtime --release scaling_ -- --ignored --nocapture
//! ```
//!
//! Columns:
//!
//! ```text
//! case,tasks,elapsed_ms,ns_per_task,bytes_per_task
//! ```
//!
//! Read scaling down the `ns_per_task` column of one case: a flat column is the
//! expected O(1)-per-operation behavior, a column that grows with the task
//! count is the quadratic behavior this work removed. `bytes_per_task` reports
//! the inline `RuntimeTask` size plus the heap its metadata owns.
//!
//! ## Checked-in footprint record
//!
//! Requested heap bytes per task at 10,000 simultaneously active tasks, release
//! build, **measured through a counting global allocator** rather than estimated
//! (`scaling_07_measured_heap_per_active_task`). This already includes the
//! inline `RuntimeTask` values stored in the scheduler's `HashMap` buckets, so
//! `size_of::<RuntimeTask>()` must not be added a second time. The "before"
//! column was produced by running the same measurement against the pre-change
//! layout.
//! `size_of::<RuntimeTask>()` itself went from 264 to 80 bytes.
//!
//! ```text
//! workload                    before  after   change
//! active_ready                  461    159     -66%
//! active_completion_waiting     493    412     -16%
//! active_channel_waiting        480    338     -30%
//! active_debug_tagged           469    223     -52%
//! ```
//!
//! Total allocated bytes fall for every workload, which is the acceptance
//! criterion: the split is never a loss. What it does cost is one extra
//! allocation per task for the workloads that use the cold data —
//! allocations/task go 2.00 -> 3.00 for the waiting workloads and 3.00 -> 4.00
//! for the tagged one — traded against ~180 inline bytes that every task used
//! to carry whether or not it ever waited or was tagged.
//!
//! Where the 184 inline bytes went:
//!
//! ```text
//! roots: GcRootSet                24   dead — frames are rooted through the
//!                                      runtime root registry, never here
//! spawned_from: Option<Trace>     24   dead — never read or written
//! stack_trace: RuntimeStackTrace  24   dead — never read or written
//! waiters + awaiting +            72   moved behind Option<Box<TaskWaitLinks>>
//!   wait_channels
//! name + spawn_site               56   moved behind Option<Box<TaskDebugInfo>>
//! ```
//!
//! (200 bytes of fields, against a 184-byte drop in `size_of`: the rest is
//! padding the remaining bools now share.)
//!
//! The wait box is allocated on the first registration and released with the
//! last, and the debug box is independent of it — a tagged task that never
//! waits allocates no wait box, and vice versa.
//!
//! `scaling_05_active_task_footprint_by_workload` reports a cheaper structural
//! *estimate* of the same thing. Keep it for spotting which field group grew,
//! but do not quote it as a footprint number: it counts live entries rather
//! than reserved hash capacity and cannot see bucket arrays, `String` capacity,
//! boxed allocations, or the scheduler's own task table.

use super::*;
use crate::gc::isolated_runtime;

const TASK_COUNTS: [usize; 4] = [1_000, 2_500, 5_000, 10_000];

/// A counting global allocator, so the footprint measurements report bytes the
/// allocator was actually asked for rather than a hand-rolled estimate.
///
/// The estimate in [`task_metadata_bytes`] cannot see what it does not model:
/// hash control bytes and power-of-two bucket arrays, `String` capacity beyond
/// its length, the scheduler's own task table, or the `Box` around each lazy
/// section. This wrapper sees all of it, because every one of those goes
/// through `GlobalAlloc`.
///
/// It counts requested bytes, not the size class the platform allocator rounds
/// a request up to, so it is a lower bound on RSS and it is deterministic
/// across platforms — which is what makes before/after numbers comparable at
/// all. It is compiled only into this crate's test binary.
///
/// Besides the process-wide totals it keeps per-thread counters, which is what
/// a single-threaded allocation *assertion* needs: the process totals move
/// under every other test thread in the same binary, the thread-local ones see
/// only the calling thread's own work.
#[cfg(test)]
pub(crate) mod counting_allocator {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
    static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

    // Const-initialized and `Drop`-free, so reading them registers no TLS
    // destructor and allocates nothing: the allocator can touch them without
    // re-entering itself. `try_with` keeps a post-teardown access from
    // panicking inside `alloc`.
    thread_local! {
        static THREAD_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
        static THREAD_BYTES: Cell<usize> = const { Cell::new(0) };
    }

    fn record_thread(bytes: usize) {
        let _ = THREAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        let _ = THREAD_BYTES.try_with(|total| total.set(total.get() + bytes));
    }

    pub struct Counting;

    // SAFETY: every method forwards to `System` unchanged and only adds
    // relaxed counter arithmetic, which allocates nothing and so cannot
    // re-enter the allocator.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: The wrapper forwards the allocator contract to System, preserving the
            // supplied pointer, allocation layout and requested size.
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
                ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
                record_thread(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
            // SAFETY: The wrapper forwards the allocator contract to System, preserving the
            // supplied pointer, allocation layout and requested size.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            // SAFETY: The wrapper forwards the allocator contract to System, preserving the
            // supplied pointer, allocation layout and requested size.
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
                ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
                record_thread(layout.size());
            }
            ptr
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: The wrapper forwards the allocator contract to System, preserving the
            // supplied pointer, allocation layout and requested size.
            let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                LIVE_BYTES.fetch_add(new_size, Ordering::Relaxed);
                LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
                ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
                record_thread(new_size);
            }
            new_ptr
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    /// Bytes currently requested from the allocator and not yet freed.
    pub fn live_bytes() -> usize {
        LIVE_BYTES.load(Ordering::Relaxed)
    }

    /// Allocation calls since process start.
    pub fn allocations() -> usize {
        ALLOCATIONS.load(Ordering::Relaxed)
    }

    /// Allocation calls made by the calling thread.
    pub(crate) fn thread_allocations() -> usize {
        THREAD_ALLOCATIONS.with(Cell::get)
    }

    /// Bytes the calling thread has requested from the allocator.
    pub(crate) fn thread_bytes() -> usize {
        THREAD_BYTES.with(Cell::get)
    }
}

fn header() {
    println!("case,tasks,elapsed_ms,ns_per_task,bytes_per_task");
}

fn report(case: &str, tasks: usize, elapsed: std::time::Duration, bytes_per_task: usize) {
    let nanos = elapsed.as_nanos();
    println!(
        "{case},{tasks},{:.3},{:.1},{bytes_per_task}",
        nanos as f64 / 1_000_000.0,
        nanos as f64 / tasks as f64
    );
}

/// A structural *estimate* of the bytes this task owns beyond the scheduler's
/// inline `RuntimeTask` slot: the wait relationships, the boxed preemption
/// flag, and the optional debug metadata.
///
/// It counts live entries and string lengths, not reserved hash capacity or
/// `String` capacity, and it knows nothing about bucket arrays, allocator
/// rounding, or the scheduler's task table. It is useful for attributing a
/// change to a field group; `scaling_07_measured_heap_per_active_task` is the
/// number to quote for footprint.
fn task_metadata_bytes(task: &RuntimeTask) -> usize {
    let id = std::mem::size_of::<RuntimeTaskId>();
    let entry = id + std::mem::size_of::<u64>();
    // The lazy wait/debug boxes themselves: a task that never
    // waits and is never tagged pays for neither.
    let wait_box = task.wait_metadata_bytes();
    let debug_box = if task.owns_debug_info() {
        std::mem::size_of::<crate::task::TaskDebugInfo>()
    } else {
        0
    };
    let waiters = task.queued_waiter_entries() * entry + task.waiter_count() * entry;
    let awaiting = task.awaiting_count() * id;
    let channels = std::mem::size_of_val(task.wait_channels().as_slice());
    let preempt = std::mem::size_of::<std::sync::atomic::AtomicBool>();
    let name = task.name().map(|name| name.len()).unwrap_or(0);
    let spawn_site = task
        .spawn_site()
        .map(|(file, _)| std::mem::size_of::<(String, u32)>() + file.len())
        .unwrap_or(0);
    let execution_site = task
        .execution_site()
        .map(|site| std::mem::size_of_val(&site))
        .unwrap_or(0);
    wait_box
        + debug_box
        + waiters
        + awaiting
        + channels
        + preempt
        + name
        + spawn_site
        + execution_site
}

fn average_task_bytes(scheduler: &RuntimeScheduler) -> usize {
    let inline = std::mem::size_of::<RuntimeTask>();
    if scheduler.task_count() == 0 {
        return inline;
    }
    let mut metadata = 0;
    scheduler.for_each_task(|task| metadata += task_metadata_bytes(task));
    inline + metadata / scheduler.task_count()
}

/// Ownership-safe inspection must not copy relationship/debug payloads, even
/// when reads repeat or the task table retains spare capacity after removals.
#[test]
fn task_inspection_does_not_allocate_or_duplicate_payloads() {
    const READS: usize = 16;
    println!("tasks,relationships_per_task,live_tasks,single_reads,visits,allocations");
    for tasks in [1, 32, 256] {
        for relationships in [0, 32, 256] {
            let mut scheduler = RuntimeScheduler::with_worker_count(1);
            let ids: Vec<_> = (0..tasks)
                .map(|_| scheduler.spawn_parked_placeholder())
                .collect();
            // Remove half before attaching diagnostic payloads: leave a sparse
            // table without registering relationships for tasks being removed.
            for &id in ids.iter().skip(1).step_by(2) {
                scheduler.complete(id);
            }
            for &id in ids.iter().step_by(2) {
                // SAFETY: The fixture updates task metadata under the shard lock and
                // preserves the frame, callbacks and root ownership.
                unsafe {
                    scheduler.with_task_mut(id, |task| {
                        task.set_name("inspection-worker".repeat(16));
                        for waiter in 0..relationships as u64 {
                            task.register_waiter(10_000 + waiter);
                            task.add_awaiting(20_000 + waiter);
                        }
                    })
                }
                .unwrap();
            }
            let live = scheduler.task_count();
            let mut single_reads = 0;
            let mut visits = 0;
            let before = counting_allocator::thread_allocations();
            for _ in 0..READS {
                scheduler
                    .with_task(ids[0], |task| {
                        assert_eq!(task.waiter_count(), relationships);
                        assert_eq!(task.awaiting_count(), relationships);
                        single_reads += 1;
                    })
                    .unwrap();
                scheduler.for_each_task(|task| {
                    assert_eq!(task.waiter_count(), relationships);
                    assert_eq!(task.awaiting_count(), relationships);
                    assert_eq!(task.name().unwrap().len(), "inspection-worker".len() * 16);
                    visits += 1;
                });
            }
            let allocations = counting_allocator::thread_allocations() - before;
            assert_eq!(allocations, 0);
            assert_eq!(single_reads, READS);
            assert_eq!(visits, live * READS);
            assert!(scheduler.with_task(u64::MAX, |_| unreachable!()).is_none());
            println!("{tasks},{relationships},{live},{single_reads},{visits},{allocations}");
        }
    }
}

/// Fan-in registration: every task awaits the same task.
#[test]
#[ignore = "scheduler scaling measurement"]
fn scaling_01_fan_in_registration() {
    // Serialize against the other measurement runs so the timings are not
    // taken while another test is competing for the same allocator.
    let _guard = isolated_runtime();
    header();
    for tasks in TASK_COUNTS {
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let awaitee = scheduler.spawn_parked_placeholder();
        let waiters: Vec<RuntimeTaskId> = (0..tasks)
            .map(|_| scheduler.spawn_parked_placeholder())
            .collect();

        let start = std::time::Instant::now();
        for &waiter in &waiters {
            scheduler.register_waiter(awaitee, waiter);
        }
        let elapsed = start.elapsed();

        assert_eq!(
            scheduler
                .with_task(awaitee, |task| task.waiter_count())
                .unwrap(),
            tasks
        );
        report("fan_in_registration", tasks, elapsed, 0);
    }
}

/// Completing the awaited task detaches and wakes every waiter.
#[test]
#[ignore = "scheduler scaling measurement"]
fn scaling_02_fan_in_completion() {
    // Serialize against the other measurement runs so the timings are not
    // taken while another test is competing for the same allocator.
    let _guard = isolated_runtime();
    header();
    for tasks in TASK_COUNTS {
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let awaitee = scheduler.spawn_parked_placeholder();
        for _ in 0..tasks {
            let waiter = scheduler.spawn_parked_placeholder();
            scheduler.register_waiter(awaitee, waiter);
        }

        let start = std::time::Instant::now();
        scheduler.complete(awaitee);
        let elapsed = start.elapsed();

        assert!(scheduler.with_task(awaitee, |_| ()).is_none());
        report("fan_in_completion", tasks, elapsed, 0);
    }
}

/// Losing `select` task-await arms register and unregister forever. This is the path
/// where waiter tombstones could otherwise accumulate.
#[test]
#[ignore = "scheduler scaling measurement"]
fn scaling_03_losing_select_arm_churn() {
    // Serialize against the other measurement runs so the timings are not
    // taken while another test is competing for the same allocator.
    let _guard = isolated_runtime();
    header();
    for tasks in TASK_COUNTS {
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let awaitee = scheduler.spawn_parked_placeholder();
        let resident = scheduler.spawn_parked_placeholder();
        scheduler.register_waiter(awaitee, resident);
        let churner = scheduler.spawn_parked_placeholder();

        let start = std::time::Instant::now();
        for _ in 0..tasks {
            scheduler.register_waiter(awaitee, churner);
            scheduler.unregister_waiter(awaitee, churner);
        }
        let elapsed = start.elapsed();

        scheduler
            .with_task(awaitee, |awaitee_task| {
                assert_eq!(awaitee_task.waiter_count(), 1);
                assert!(awaitee_task.queued_waiter_entries() <= 16);
            })
            .unwrap();
        report("select_arm_churn", tasks, elapsed, 0);
    }
}

/// Terminating waiters one at a time, each deregistering itself from the task
/// it parked on.
#[test]
#[ignore = "scheduler scaling measurement"]
fn scaling_04_waiter_teardown() {
    // Serialize against the other measurement runs so the timings are not
    // taken while another test is competing for the same allocator.
    let _guard = isolated_runtime();
    header();
    for tasks in TASK_COUNTS {
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let awaitee = scheduler.spawn_parked_placeholder();
        let waiters: Vec<RuntimeTaskId> = (0..tasks)
            .map(|_| {
                let waiter = scheduler.spawn_parked_placeholder();
                scheduler.register_waiter(awaitee, waiter);
                waiter
            })
            .collect();

        let start = std::time::Instant::now();
        for &waiter in &waiters {
            scheduler.finalize_cancelled(waiter);
        }
        let elapsed = start.elapsed();

        assert_eq!(
            scheduler
                .with_task(awaitee, |task| task.waiter_count())
                .unwrap(),
            0
        );
        report("waiter_teardown", tasks, elapsed, 0);
    }
}

/// Metadata footprint of simultaneously active tasks, by workload. The `bytes_per_task` column
/// is the number to beat.
#[test]
#[ignore = "scheduler scaling measurement"]
fn scaling_05_active_task_footprint_by_workload() {
    // Serialize against the other measurement runs so the timings are not
    // taken while another test is competing for the same allocator.
    let _guard = isolated_runtime();
    header();
    for tasks in TASK_COUNTS {
        // Ready: the cheapest active task, no wait relationships at all.
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let start = std::time::Instant::now();
        for _ in 0..tasks {
            scheduler.spawn_placeholder();
        }
        report(
            "active_ready_tasks",
            tasks,
            start.elapsed(),
            average_task_bytes(&scheduler),
        );

        // Completion-waiting: every task carries a waiter relationship.
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let awaitee = scheduler.spawn_parked_placeholder();
        let start = std::time::Instant::now();
        for _ in 0..tasks {
            let waiter = scheduler.spawn_parked_placeholder();
            scheduler.register_waiter(awaitee, waiter);
        }
        report(
            "active_completion_waiting_tasks",
            tasks,
            start.elapsed(),
            average_task_bytes(&scheduler),
        );

        // Channel-waiting: every task carries a channel reverse reference.
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let start = std::time::Instant::now();
        for index in 0..tasks {
            let id = scheduler.spawn_parked_placeholder();
            // SAFETY: The fixture updates task metadata under the shard lock and preserves
            // the frame, callbacks and root ownership.
            unsafe {
                scheduler.with_task_mut(id, |task| {
                    task.install_channel_ownership(crate::task::ChannelOwnershipToken {
                        channel: 0x1000 + index,
                        role: crate::task::ChannelRole::RecvWait,
                        generation: 1,
                    });
                })
            };
        }
        report(
            "active_channel_waiting_tasks",
            tasks,
            start.elapsed(),
            average_task_bytes(&scheduler),
        );

        // Debug-generated: name and spawn site are populated, as they are for
        // suspending functions compiled in debug mode.
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let start = std::time::Instant::now();
        for index in 0..tasks {
            let id = scheduler.spawn_parked_placeholder();
            // SAFETY: The fixture updates task metadata under the shard lock and preserves
            // the frame, callbacks and root ownership.
            unsafe {
                scheduler.with_task_mut(id, |task| {
                    task.set_name(format!("task_{index}"));
                    task.set_spawn_site(String::from("src/main.wi"), index as u32);
                })
            };
        }
        report(
            "active_debug_tagged_tasks",
            tasks,
            start.elapsed(),
            average_task_bytes(&scheduler),
        );
    }
}

/// Heap the allocator was actually asked for by N simultaneously active tasks.
///
///
/// [`scaling_05_active_task_footprint_by_workload`] estimates a task's metadata
/// from what the task structurally owns; this one measures. The two disagree by
/// design — the estimate cannot see hash bucket arrays, `String` capacity,
/// boxed allocations, or the scheduler's own task table — and the measured number
/// is the one the acceptance criterion is written against, because "the split
/// lowers total allocated bytes" is a claim about the allocator, not about
/// `size_of`.
///
/// Run alone (`--test-threads=1`): the counter is process-global, so a test
/// allocating on another thread would land inside the measurement window.
#[test]
#[ignore = "scheduler footprint measurement"]
fn scaling_07_measured_heap_per_active_task() {
    let _guard = isolated_runtime();
    println!("case,tasks,heap_bytes,heap_bytes_per_task,allocs_per_task,inline_bytes_per_task");

    /// Build a scheduler and report (heap bytes, allocation count) that were
    /// live while it was, measured across the whole build.
    fn measure(build: impl FnOnce() -> RuntimeScheduler) -> (usize, usize) {
        let bytes_before = counting_allocator::live_bytes();
        let allocs_before = counting_allocator::allocations();
        let scheduler = build();
        let bytes = counting_allocator::live_bytes().saturating_sub(bytes_before);
        let allocs = counting_allocator::allocations() - allocs_before;
        drop(scheduler);
        (bytes, allocs)
    }

    fn report(case: &str, tasks: usize, measured: (usize, usize)) -> usize {
        let (bytes, allocs) = measured;
        let inline = std::mem::size_of::<RuntimeTask>();
        let per_task = bytes / tasks;
        println!(
            "{case},{tasks},{bytes},{per_task},{:.2},{inline}",
            allocs as f64 / tasks as f64
        );
        per_task
    }

    for tasks in TASK_COUNTS {
        let ready = report(
            "measured_active_ready",
            tasks,
            measure(|| {
                let mut scheduler = RuntimeScheduler::with_worker_count(1);
                for _ in 0..tasks {
                    scheduler.spawn_placeholder();
                }
                scheduler
            }),
        );

        let waiting = report(
            "measured_active_completion_waiting",
            tasks,
            measure(|| {
                let mut scheduler = RuntimeScheduler::with_worker_count(1);
                let awaitee = scheduler.spawn_parked_placeholder();
                for _ in 0..tasks {
                    let waiter = scheduler.spawn_parked_placeholder();
                    scheduler.register_waiter(awaitee, waiter);
                }
                scheduler
            }),
        );

        let channels = report(
            "measured_active_channel_waiting",
            tasks,
            measure(|| {
                let mut scheduler = RuntimeScheduler::with_worker_count(1);
                for index in 0..tasks {
                    let id = scheduler.spawn_parked_placeholder();
                    // SAFETY: The fixture updates task metadata under the shard lock and
                    // preserves the frame, callbacks and root ownership.
                    unsafe {
                        scheduler.with_task_mut(id, |task| {
                            task.install_channel_ownership(crate::task::ChannelOwnershipToken {
                                channel: 0x1000 + index,
                                role: crate::task::ChannelRole::RecvWait,
                                generation: 1,
                            });
                        })
                    };
                }
                scheduler
            }),
        );

        let tagged = report(
            "measured_active_debug_tagged",
            tasks,
            measure(|| {
                let mut scheduler = RuntimeScheduler::with_worker_count(1);
                for index in 0..tasks {
                    let id = scheduler.spawn_parked_placeholder();
                    // SAFETY: The fixture updates task metadata under the shard lock and
                    // preserves the frame, callbacks and root ownership.
                    unsafe {
                        scheduler.with_task_mut(id, |task| {
                            task.set_name(format!("task_{index}"));
                            task.set_spawn_site(String::from("src/main.wi"), index as u32);
                        })
                    };
                }
                scheduler
            }),
        );

        // Machine-independent: a task with no relationships and no tags must
        // allocate strictly less than one that has them, which is exactly the
        // property the lazy split buys and the old inline layout did not have.
        assert!(
            ready < waiting,
            "a ready task must not pay for wait links it does not own ({ready} vs {waiting})"
        );
        assert!(
            ready < channels,
            "a ready task must not pay for a channel wait it does not own ({ready} vs {channels})"
        );
        assert!(
            ready < tagged,
            "a ready task must not pay for debug metadata it does not own ({ready} vs {tagged})"
        );
    }
}

/// Sustained throughput of short tasks: spawn, claim, complete, reap.
#[test]
#[ignore = "scheduler scaling measurement"]
fn scaling_06_short_task_throughput() {
    // Serialize against the other measurement runs so the timings are not
    // taken while another test is competing for the same allocator.
    let _guard = isolated_runtime();
    header();
    for tasks in TASK_COUNTS {
        let mut scheduler = RuntimeScheduler::with_worker_count(1);
        let start = std::time::Instant::now();
        for _ in 0..tasks {
            scheduler.spawn_placeholder();
        }
        while let Some(id) = scheduler.pop_ready() {
            scheduler.complete(id);
            scheduler.clear_running();
        }
        let elapsed = start.elapsed();

        assert!(
            scheduler.take_pending_terminal_cleanups().is_empty(),
            "bookkeeping placeholders have no external registrations to purge"
        );
        assert_eq!(scheduler.metadata_snapshot().heavy_tasks, 0);
        report("short_task_throughput", tasks, elapsed, 0);
    }
}

// ─── Global-lock contention profiles ─────────────────────────
//
// These profiles were introduced while every scheduler operation ran inside
// one process-global `Mutex<RuntimeScheduler>`. They now exercise the extracted
// run queues and task-table shards directly, so the before/after record shows
// what the lock decomposition changed without wrapping the new paths in a
// synthetic outer mutex.
//
// Each case reports operations per second for 1, 2, 4, and 8 threads sharing
// one scheduler. Perfect scaling would multiply the single-thread rate by the
// thread count; a flat or falling column is contention. The `ns_per_task`
// column is per-operation latency including lock acquisition.
//
// Run:
//
// ```shell
// cargo test -p willow_runtime --release contention_ -- --ignored --nocapture --test-threads=1
// ```
//
// Checked-in 8-thread scaling record (aggregate throughput / 1-thread
// throughput, 20,000 operations per thread):
//
// ```text
// case                    before global mutex   queue/table shards   + timer queue
// spawn_only                         0.57x                 0.88x           0.90x
// spawn_claim_complete               0.35x                 1.05x           0.98x
// wake_only                          0.29x                 0.67x           0.64x
// private_scheduler_control          5.68x                 2.50x           2.40x
// timer_register_and_drain             n/a                   n/a           0.28x
// idle_timer_probe                     n/a                   n/a           3.85x
// ```
//
// The middle column was recorded on 2026-07-26 and the right-hand column on
// 2026-08-06, both with the command above. They profile the extracted
// queue/task-table (and now timer-queue) operations directly: no synthetic
// outer `Mutex<RuntimeScheduler>` remains around those cases. Run-to-run
// variance on the first four cases is a few hundredths, so the right-hand
// column confirms that moving timers out did not disturb them.
//
// How to read the two new rows:
//
//   * `idle_timer_probe` is the operation the run loop actually performs on
//     every worker on every iteration: "is any timer due?" with nothing
//     sleeping. It was one process-global mutex acquisition; it is now one
//     atomic load against the published hint, and it scales 3.85x across 8
//     threads (1.4ns/op) instead of serializing.
//   * `timer_register_and_drain` is the loaded path, where all eight threads
//     contend for the single timer-heap lock; 0.28x is that one lock, and it is
//     the expected shape for a shared min-heap. The win it buys is isolation:
//     that contention no longer blocks spawn, claim, wake, or completion, which
//     is why the first four rows stay flat while it runs.

const CONTENTION_THREADS: [usize; 4] = [1, 2, 4, 8];
const OPS_PER_THREAD: usize = 20_000;

fn contention_header() {
    println!("case,threads,total_ops,elapsed_ms,ns_per_op,ops_per_sec,scaling_vs_1_thread");
}

fn contention_report(
    case: &str,
    threads: usize,
    ops: usize,
    elapsed: std::time::Duration,
    base: f64,
) -> f64 {
    let seconds = elapsed.as_secs_f64();
    let per_sec = ops as f64 / seconds;
    let scaling = if base > 0.0 { per_sec / base } else { 1.0 };
    println!(
        "{case},{threads},{ops},{:.3},{:.1},{:.0},{scaling:.2}",
        seconds * 1_000.0,
        elapsed.as_nanos() as f64 / ops as f64,
        per_sec
    );
    per_sec
}

/// Threads that only spawn into the sharded table and shared overflow queue.
#[test]
#[ignore = "scheduler lock contention profile"]
fn contention_01_spawn_only() {
    let _guard = isolated_runtime();
    contention_header();
    let mut base = 0.0;
    for threads in CONTENTION_THREADS {
        let tasks = ShardedTaskTable::new();
        let queues = RunQueues::new(8);
        let next_id = std::sync::atomic::AtomicU64::new(1);
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(crate::runtime::serving(|| {
                    for _ in 0..OPS_PER_THREAD {
                        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let task = RuntimeTask::new(id);
                        assert!(task.state.claim_queue_slot());
                        tasks.insert(id, task);
                        queues.push_global(id);
                    }
                }));
            }
        });
        let ops = threads * OPS_PER_THREAD;
        let rate = contention_report("spawn_only", threads, ops, start.elapsed(), base);
        if threads == 1 {
            base = rate;
        }
    }
}

/// Threads that insert, publish locally, atomically claim, and reap through
/// independent task/queue shards.
#[test]
#[ignore = "scheduler lock contention profile"]
fn contention_02_spawn_claim_complete() {
    let _guard = isolated_runtime();
    contention_header();
    let mut base = 0.0;
    for threads in CONTENTION_THREADS {
        let tasks = ShardedTaskTable::new();
        let queues = RunQueues::new(8);
        let next_id = std::sync::atomic::AtomicU64::new(1);
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for worker in 0..threads {
                let tasks = &tasks;
                let queues = &queues;
                let next_id = &next_id;
                scope.spawn(crate::runtime::serving(move || {
                    for _ in 0..OPS_PER_THREAD {
                        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let task = RuntimeTask::new(id);
                        assert!(task.state.claim_queue_slot());
                        tasks.insert(id, task);
                        queues.push_local(worker, id);
                        let popped = queues.pop_for_worker(worker).unwrap();
                        tasks.with_mut(popped, |task| {
                            assert_eq!(task.state.claim_for_poll(), ClaimOutcome::Poll);
                            assert!(task.state.finish_terminal());
                        });
                        tasks.remove(popped);
                    }
                }));
            }
        });
        let ops = threads * OPS_PER_THREAD;
        let rate = contention_report("spawn_claim_complete", threads, ops, start.elapsed(), base);
        if threads == 1 {
            base = rate;
        }
    }
}

/// Threads that wake/claim/park through the real sharded state + independent
/// queue locks, with no outer scheduler mutex.
#[test]
#[ignore = "scheduler lock contention profile"]
fn contention_03_wake_only() {
    let _guard = isolated_runtime();
    contention_header();
    let mut base = 0.0;
    for threads in CONTENTION_THREADS {
        let tasks = ShardedTaskTable::new();
        let queues = RunQueues::new(8);
        let ids: Vec<RuntimeTaskId> = (1..=threads as u64).collect();
        for &id in &ids {
            let task = RuntimeTask::new(id);
            assert!(task.state.claim_queue_slot());
            assert_eq!(task.state.claim_for_poll(), ClaimOutcome::Poll);
            assert_eq!(task.state.park_after_poll(), BoundaryOutcome::Suspended);
            tasks.insert(id, task);
        }
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for (worker, &id) in ids.iter().enumerate() {
                let tasks = &tasks;
                let queues = &queues;
                scope.spawn(crate::runtime::serving(move || {
                    for _ in 0..OPS_PER_THREAD {
                        let outcome = tasks.with_mut(id, |task| task.state.wake()).unwrap();
                        if outcome == WakeOutcome::Enqueue {
                            queues.push_local(worker, id);
                        }
                        let Some(popped) = queues.pop_for_worker(worker) else {
                            continue;
                        };
                        tasks.with_mut(popped, |task| {
                            assert_eq!(task.state.claim_for_poll(), ClaimOutcome::Poll);
                            assert_eq!(task.state.park_after_poll(), BoundaryOutcome::Suspended);
                        });
                    }
                }));
            }
        });
        let ops = threads * OPS_PER_THREAD;
        let rate = contention_report("wake_only", threads, ops, start.elapsed(), base);
        if threads == 1 {
            base = rate;
        }
    }
}

/// A control measurement: the same operation count against a per-thread
/// scheduler, i.e. what the workload could reach if the global lock were not in
/// the way. The gap between this and `contention_01` is the headroom the lock
/// decomposition is competing for.
#[test]
#[ignore = "scheduler lock contention profile"]
fn contention_04_uncontended_control() {
    let _guard = isolated_runtime();
    contention_header();
    let mut base = 0.0;
    for threads in CONTENTION_THREADS {
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(crate::runtime::serving(|| {
                    let mut sched = RuntimeScheduler::with_worker_count(8);
                    for _ in 0..OPS_PER_THREAD {
                        sched.spawn_parked_placeholder();
                    }
                }));
            }
        });
        let ops = threads * OPS_PER_THREAD;
        let rate = contention_report(
            "private_scheduler_control",
            threads,
            ops,
            start.elapsed(),
            base,
        );
        if threads == 1 {
            base = rate;
        }
    }
}

/// Threads that register a sleep and drain it back out through the dedicated
/// timer queue.
///
/// This is the loaded timer path: registration takes the heap lock and then a
/// task shard, and the drain takes the heap lock and wakes from inside it. It
/// used to run inside the process-global scheduler mutex, alongside every
/// unrelated scheduler operation.
#[test]
#[ignore = "scheduler lock contention profile"]
fn contention_05_timer_register_and_drain() {
    let _guard = isolated_runtime();
    contention_header();
    let mut base = 0.0;
    for threads in CONTENTION_THREADS {
        let tasks = ShardedTaskTable::new();
        let queues = RunQueues::new(8);
        let timers = TimerQueue::new();
        // One parked sleeper per thread; each thread re-arms and drains only
        // its own, so what is measured is the shared queue, not task conflict.
        let ids: Vec<RuntimeTaskId> = (1..=threads as u64).collect();
        for &id in &ids {
            let task = RuntimeTask::new(id);
            assert!(task.state.claim_queue_slot());
            assert_eq!(task.state.claim_for_poll(), ClaimOutcome::Poll);
            assert_eq!(task.state.park_after_poll(), BoundaryOutcome::Suspended);
            tasks.insert(id, task);
        }
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for (worker, &id) in ids.iter().enumerate() {
                let tasks = &tasks;
                let queues = &queues;
                let timers = &timers;
                scope.spawn(crate::runtime::serving(move || {
                    for _ in 0..OPS_PER_THREAD {
                        let deadline = std::time::Instant::now();
                        tasks.with_mut(id, |task| task.wake_deadline = Some(deadline));
                        timers.push(id, deadline);
                        timers.wake_due(
                            deadline,
                            |wake: TimerWake| {
                                tasks
                                    .with(wake.task_id, |task| {
                                        task.wake_deadline == Some(wake.deadline)
                                    })
                                    .unwrap_or(false)
                            },
                            |woken| {
                                let outcome = tasks.with_mut(woken.task_id, |task| {
                                    task.wake_deadline = None;
                                    task.state.wake()
                                });
                                if outcome == Some(WakeOutcome::Enqueue) {
                                    queues.push_local(worker, woken.task_id);
                                }
                            },
                        );
                        // Park it again so the next iteration starts from the
                        // same state.
                        let Some(popped) = queues.pop_for_worker(worker) else {
                            continue;
                        };
                        tasks.with_mut(popped, |task| {
                            assert_eq!(task.state.claim_for_poll(), ClaimOutcome::Poll);
                            assert_eq!(task.state.park_after_poll(), BoundaryOutcome::Suspended);
                        });
                    }
                }));
            }
        });
        let ops = threads * OPS_PER_THREAD;
        let rate = contention_report(
            "timer_register_and_drain",
            threads,
            ops,
            start.elapsed(),
            base,
        );
        if threads == 1 {
            base = rate;
        }
    }
}

/// The run loop's per-iteration timer probe with NO timer registered — by far
/// the most frequent timer operation in a real program, since every worker runs
/// it on every scheduling iteration whether or not anything is sleeping.
///
/// Before timer-lock decomposition this cost one acquisition of the process-global scheduler
/// mutex per worker per iteration. It is now a single atomic load against the
/// timer queue's published hint, so this case is expected to scale ~linearly.
#[test]
#[ignore = "scheduler lock contention profile"]
fn contention_06_idle_timer_probe() {
    let _guard = isolated_runtime();
    contention_header();
    let mut base = 0.0;
    for threads in CONTENTION_THREADS {
        let timers = TimerQueue::new();
        let now = std::time::Instant::now();
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let timers = &timers;
                scope.spawn(crate::runtime::serving(move || {
                    for _ in 0..OPS_PER_THREAD {
                        assert!(!std::hint::black_box(timers.maybe_due(now)));
                    }
                }));
            }
        });
        let ops = threads * OPS_PER_THREAD;
        let rate = contention_report("idle_timer_probe", threads, ops, start.elapsed(), base);
        if threads == 1 {
            base = rate;
        }
    }
}

// queue-only spawn/steal profiles. No task-table allocation,
// shared ID allocator, or per-pop shared verification counter in the timed loop.
#[derive(Clone, Copy, Debug)]
enum QueueProfile {
    PrivateLocal,
    Local,
    Injection,
    SpawnSteal,
    InboxSteal,
}

fn queue_profile(
    mode: QueueProfile,
    workers: usize,
    per_worker: usize,
) -> (Duration, crate::observability::RunQueueMetricsSnapshot) {
    let total = workers * per_worker;
    let queues = RunQueues::new(
        workers
            + usize::from(matches!(
                mode,
                QueueProfile::SpawnSteal | QueueProfile::InboxSteal
            )),
    );
    let producer = usize::from(matches!(
        mode,
        QueueProfile::SpawnSteal | QueueProfile::InboxSteal
    ));
    let start_gate = std::sync::Barrier::new(workers + producer + 1);
    let publishers_left = AtomicUsize::new(workers);
    // Allocate verification buffers before timing; each consumer writes only
    // its own buffer. Injection may grow buffers when work is unevenly shared.
    // Verify exact identity/multiplicity after timing.
    let buffers = (0..workers)
        .map(|_| Vec::with_capacity(per_worker))
        .collect::<Vec<Vec<RuntimeTaskId>>>();
    let (elapsed, outputs) = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for (index, mut output) in buffers.into_iter().enumerate() {
            let private = matches!(mode, QueueProfile::PrivateLocal).then(|| RunQueues::new(1));
            let queues = &queues;
            let start_gate = &start_gate;
            let publishers_left = &publishers_left;
            handles.push(scope.spawn(crate::runtime::serving(move || {
                let worker = if private.is_some() {
                    0
                } else {
                    index + producer
                };
                let queues = private.as_ref().unwrap_or(queues);
                CURRENT_WORKER.with(|current| current.set(worker));
                SCHED_RUN_DEPTH.with(|depth| depth.set(1));
                start_gate.wait();
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                queues.with_owner(worker, || {
                    if matches!(mode, QueueProfile::Injection) {
                        for offset in 0..per_worker {
                            queues.push_spawned((index * per_worker + offset) as RuntimeTaskId);
                        }
                        publishers_left.fetch_sub(1, Ordering::Release);
                        loop {
                            // Read publication completion BEFORE probing. A final
                            // push after a failed probe must not be mistaken for EOF.
                            let published = publishers_left.load(Ordering::Acquire) == 0;
                            if let Some(id) = queues.pop_for_worker(worker) {
                                output.push(id);
                            } else if published {
                                break;
                            } else {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "queue profile stalled"
                                );
                                std::thread::yield_now();
                            }
                        }
                    } else {
                        for offset in 0..per_worker {
                            let id = (index * per_worker + offset) as RuntimeTaskId;
                            if matches!(mode, QueueProfile::Local | QueueProfile::PrivateLocal) {
                                queues.push_local(worker, id);
                            }
                            loop {
                                if let Some(id) = queues.pop_for_worker(worker) {
                                    output.push(id);
                                    break;
                                }
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "queue profile stalled"
                                );
                                std::thread::yield_now();
                            }
                        }
                    }
                });
                SCHED_RUN_DEPTH.with(|depth| depth.set(0));
                (
                    output,
                    private.map(|queue| {
                        assert_eq!(queue.len(), 0);
                        queue.metrics_snapshot()
                    }),
                )
            })));
        }
        let publisher = (producer != 0).then(|| {
            let queues = &queues;
            let start_gate = &start_gate;
            scope.spawn(crate::runtime::serving(move || {
                CURRENT_WORKER.with(|current| current.set(0));
                SCHED_RUN_DEPTH.with(|depth| depth.set(1));
                let publish = || {
                    start_gate.wait();
                    for id in 0..total {
                        queues.push_local(0, id as RuntimeTaskId);
                    }
                };
                if matches!(mode, QueueProfile::SpawnSteal) {
                    queues.with_owner(0, || {
                        LOCAL_QUEUE_OWNER.with(|slot| assert!(slot.borrow().is_some()));
                        publish();
                        assert!(queues.locals[0].inbox.is_empty());
                    });
                } else {
                    publish();
                    assert!(queues.locals[0].stealer.is_empty());
                }
                SCHED_RUN_DEPTH.with(|depth| depth.set(0));
            }))
        });
        let start = std::time::Instant::now();
        start_gate.wait();
        let outputs = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>();
        if let Some(publisher) = publisher {
            publisher.join().unwrap();
        }
        (start.elapsed(), outputs)
    });
    let mut metrics = queues.metrics_snapshot();
    let mut seen = vec![false; total];
    for (output, private_metrics) in outputs {
        if let Some(private_metrics) = private_metrics {
            metrics.add(private_metrics);
        }
        for id in output {
            assert!((id as usize) < total);
            assert!(
                !std::mem::replace(&mut seen[id as usize], true),
                "duplicate {id}"
            );
        }
    }
    assert!(seen.into_iter().all(|present| present));
    assert_eq!(queues.len(), 0);
    assert_eq!(
        metrics.local_pop_hits + metrics.global_pop_hits + metrics.steal_successes,
        total as u64
    );
    match mode {
        QueueProfile::Local | QueueProfile::PrivateLocal => {
            assert_eq!(metrics.local_pushes, total as u64);
            assert_eq!(metrics.local_pop_hits, total as u64);
            assert_eq!(metrics.steal_attempts, 0);
            assert_eq!(
                metrics.global_pop_attempts,
                (workers * (per_worker / 2)) as u64
            );
        }
        QueueProfile::Injection => {
            // Every owner spawn enters the bounded local lane. Overflow
            // exports old entries; admission can refill another local lane.
            assert!(metrics.local_pushes >= total as u64);
            assert!(metrics.global_pushes <= metrics.local_pushes);
            assert!(metrics.global_pop_hits <= metrics.global_pushes);
            if workers == 1 {
                // No stealing/refills race this publisher, so its overflow
                // batches and original local publications are deterministic.
                let capacity = SPAWN_LANE_CAPACITY;
                let batch = capacity / 2;
                let exported = per_worker.saturating_sub(capacity).div_ceil(batch) * batch;
                assert_eq!(metrics.local_pushes, total as u64);
                assert_eq!(metrics.global_pushes, exported as u64);
                assert_eq!(metrics.global_pop_hits, exported as u64);
            }
        }
        QueueProfile::SpawnSteal | QueueProfile::InboxSteal => {
            assert_eq!(metrics.local_pushes, total as u64);
            // A thief takes a batch, then consumes its remaining entries
            // locally. Identity checks above cover every token exactly once.
            assert!((1..=total as u64).contains(&metrics.steal_successes));
            assert_eq!(
                metrics.local_pop_hits + metrics.steal_successes,
                total as u64
            );
            assert_eq!(metrics.victim_locks, 0);
            assert_eq!(metrics.global_pushes, 0);
        }
    }
    assert_eq!(
        metrics.steal_attempts,
        metrics.steal_successes + metrics.steal_failures
    );
    (elapsed, metrics)
}

#[test]
fn queue_profile_exact_once_and_path_counts() {
    let _guard = isolated_runtime();
    for mode in [
        QueueProfile::PrivateLocal,
        QueueProfile::Local,
        QueueProfile::Injection,
        QueueProfile::SpawnSteal,
        QueueProfile::InboxSteal,
    ] {
        for workers in [1, 2, 4, 8] {
            for per_worker in [1, 16, 256] {
                queue_profile(mode, workers, per_worker);
            }
        }
    }
}

/// Includes queue publication, probes, notification decisions and telemetry.
/// SpawnSteal uses one additional publisher thread and forces every token
/// through the steal path. Injection uses worker-context deferred spawn notices;
/// it does not simulate a complete scheduler poll or execute task bodies.
#[test]
#[ignore = "queue-only spawn/steal contention profile"]
fn contention_08_queue_spawn_steal() {
    let _guard = isolated_runtime();
    println!(
        "queue_case,trial,workers,publishers,per_worker,tokens,elapsed_ns,local_pushes,global_pushes,local_hits,global_hits,global_probes,steals,steal_hits,steal_failures,victim_locks"
    );
    for mode in [
        QueueProfile::PrivateLocal,
        QueueProfile::Local,
        QueueProfile::Injection,
        QueueProfile::SpawnSteal,
        QueueProfile::InboxSteal,
    ] {
        for per_worker in [1024, 16384] {
            for workers in CONTENTION_THREADS {
                queue_profile(mode, workers, 256); // Untimed warmup, not reported.
                for trial in 1..=3 {
                    let (elapsed, m) = queue_profile(mode, workers, per_worker);
                    let publishers = usize::from(matches!(
                        mode,
                        QueueProfile::SpawnSteal | QueueProfile::InboxSteal
                    ));
                    println!(
                        "{mode:?},{trial},{workers},{publishers},{per_worker},{},{},{},{},{},{},{},{},{},{},{}",
                        workers * per_worker,
                        elapsed.as_nanos(),
                        m.local_pushes,
                        m.global_pushes,
                        m.local_pop_hits,
                        m.global_pop_hits,
                        m.global_pop_attempts,
                        m.steal_attempts,
                        m.steal_successes,
                        m.steal_failures,
                        m.victim_locks
                    );
                }
            }
        }
    }
}
