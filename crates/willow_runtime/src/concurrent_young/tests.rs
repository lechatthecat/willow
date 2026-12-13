#![allow(
    clippy::unwrap_used,
    reason = "Test failures need exact assertion locations"
)]
use super::*;
use std::collections::HashSet;
use std::sync::{Arc, Barrier as Rendezvous, mpsc};
use std::thread;

use std::cell::RefCell;
use std::time::Duration;

// One-shot, thread-local checkpoints cannot interfere with another test/heap.
// Every call site is cfg(test): release layout, work and code paths are unchanged.
#[derive(Clone, Copy)]
pub(super) enum Point {
    LoadGate,
    StoreGate,
    CasGate,
    PinGate,
    EvacuationGate,
    Forwarded,
    Reclaimed,
    Written,
    BeginMarkAttempt,
    MarkActive,
    FinishMarkAttempt,
    MarkFinished,
}
type Hook = Box<dyn FnOnce()>;
thread_local! {
    static CHECKPOINTS: RefCell<[Option<Hook>; 12]> = const { RefCell::new([const { None }; 12]) };
}
fn arm(point: Point, callback: impl FnOnce() + 'static) {
    CHECKPOINTS.with_borrow_mut(|slots| {
        assert!(slots[point as usize].replace(Box::new(callback)).is_none())
    });
}
pub(super) fn checkpoint(point: Point) {
    let callback = CHECKPOINTS.with_borrow_mut(|slots| slots[point as usize].take());
    if let Some(callback) = callback {
        callback();
    }
}
fn tick(clock: &AtomicUsize) -> usize {
    clock.fetch_add(1, Ordering::SeqCst)
}
fn record(point: Point, clock: &Arc<AtomicUsize>) -> Arc<AtomicUsize> {
    let sequence = Arc::new(AtomicUsize::new(usize::MAX));
    let observed = sequence.clone();
    let clock = clock.clone();
    arm(point, move || {
        observed.store(tick(&clock), Ordering::SeqCst);
    });
    sequence
}
fn observed(sequence: &AtomicUsize) -> usize {
    let value = sequence.load(Ordering::SeqCst);
    assert_ne!(
        value,
        usize::MAX,
        "required implementation checkpoint was not reached"
    );
    value
}
struct PausedCall {
    arrived: mpsc::Receiver<usize>,
    resume: mpsc::Sender<()>,
}
struct PauseHook {
    arrived: mpsc::Sender<usize>,
    resume: mpsc::Receiver<()>,
}
fn pause() -> (PauseHook, PausedCall) {
    let (arrival_tx, arrival_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    (
        PauseHook {
            arrived: arrival_tx,
            resume: resume_rx,
        },
        PausedCall {
            arrived: arrival_rx,
            resume: resume_tx,
        },
    )
}
impl PauseHook {
    fn arm(self, point: Point, clock: &Arc<AtomicUsize>) {
        let clock = clock.clone();
        arm(point, move || {
            self.arrived.send(tick(&clock)).unwrap();
            self.resume
                .recv_timeout(Duration::from_secs(30))
                .expect("checkpoint release hang guard");
        });
    }
}
impl PausedCall {
    fn entered(&self) -> usize {
        self.arrived
            .recv_timeout(Duration::from_secs(30))
            .expect("checkpoint arrival hang guard")
    }
    fn resume(self) {
        self.resume.send(()).unwrap();
    }
}
#[derive(Debug)]
struct Relocation {
    forwarded: usize,
    reclaimed: usize,
}
fn reclaim_recorded(heap: &Heap, id: usize, clock: &Arc<AtomicUsize>) -> usize {
    let freed = record(Point::Reclaimed, clock);
    assert!(heap.reclaim(id), "required source copy was not reclaimed");
    observed(&freed)
}
fn relocate_recorded(
    heap: &Heap,
    id: usize,
    promote: bool,
    clock: &Arc<AtomicUsize>,
) -> Relocation {
    let forward = record(Point::Forwarded, clock);
    assert_eq!(heap.evacuate(id, promote), MoveResult::Moved);
    let reclaimed = reclaim_recorded(heap, id, clock);
    let forwarded = observed(&forward);
    assert!(forwarded < reclaimed);
    Relocation {
        forwarded,
        reclaimed,
    }
}
fn assert_overlap(spans: &[(usize, usize)], relocation: &Relocation) {
    let overlaps = spans
        .iter()
        .filter(|(begin, end)| *begin < relocation.forwarded && relocation.reclaimed < *end)
        .count();
    assert!(
        overlaps >= 1 && overlaps <= spans.len(),
        "no live mutator call enclosed {relocation:?}: {spans:?}"
    );
}

mod interlock;

fn both(test: impl Fn(Barrier)) {
    for mode in [Barrier::Brooks, Barrier::SideTable] {
        test(mode);
    }
}
fn arena(mode: Barrier) -> Heap {
    Heap::new(
        mode,
        4,
        4,
        Heap::required_bytes(mode, 4, 4) + 4 * 4 * size_of::<Value>(),
    )
}

#[test]
fn relocation_preserves_every_field_and_identity() {
    both(|mode| {
        let heap = arena(mode);
        for field in 0..4 {
            heap.store(1, field, Value::Scalar(field as u64 + 17));
        }
        let before = heap.pin(1, PinReason::Ffi).values().as_ptr() as usize;
        assert_eq!(heap.evacuate(1, false), MoveResult::Moved);
        let after = heap.pin(1, PinReason::Ffi).values().as_ptr() as usize;
        assert_ne!(before, after);
        for field in 0..4 {
            assert_eq!(heap.load(1, field), Value::Scalar(field as u64 + 17));
        }
    });
}

#[test]
fn retired_copy_blocks_recopy_until_quiescence() {
    both(|mode| {
        let heap = arena(mode);
        assert_eq!(heap.evacuate(0, false), MoveResult::Moved);
        assert_eq!(heap.evacuate(0, false), MoveResult::Retired);
        assert!(heap.reclaim(0));
        assert!(!heap.reclaim(0));
        assert_eq!(heap.evacuate(0, false), MoveResult::Moved);
    });
}

#[test]
fn budget_failure_is_nonmutating_and_retry_is_bounded() {
    both(|mode| {
        let heap = Heap::new(mode, 2, 1, Heap::required_bytes(mode, 2, 1));
        heap.store(0, 0, Value::Scalar(77));
        assert_eq!(heap.evacuate(0, true), MoveResult::Budget);
        assert!(!heap.is_old(0));
        assert_eq!(heap.load(0, 0), Value::Scalar(77));
        assert_eq!(heap.statistics().budget_failures, 1);
    });
}

#[test]
fn capacity_is_returned_only_on_retired_reclaim() {
    both(|mode| {
        let heap = Heap::new(
            mode,
            2,
            1,
            Heap::required_bytes(mode, 2, 1) + size_of::<Value>(),
        );
        assert_eq!(heap.evacuate(0, false), MoveResult::Moved);
        assert_eq!(heap.evacuate(1, false), MoveResult::Budget);
        assert!(heap.reclaim(0));
        assert_eq!(heap.evacuate(1, false), MoveResult::Moved);
        assert!(
            heap.statistics().peak_reserved_bytes
                <= Heap::required_bytes(mode, 2, 1) + size_of::<Value>()
        );
    });
}

#[test]
fn successful_and_failed_cas_follow_current_copy() {
    both(|mode| {
        let heap = arena(mode);
        assert_eq!(heap.evacuate(0, false), MoveResult::Moved);
        assert_eq!(
            heap.compare_exchange(0, 0, Value::Scalar(0), Value::Scalar(2)),
            Ok(Value::Scalar(0))
        );
        assert_eq!(
            heap.compare_exchange(0, 0, Value::Scalar(0), Value::Scalar(3)),
            Err(Value::Scalar(2))
        );
        heap.reclaim(0);
        assert_eq!(heap.load(0, 0), Value::Scalar(2));
        assert_eq!(heap.statistics().cas_failures, 1);
    });
}

#[test]
fn aba_is_value_cas_not_address_cas() {
    both(|mode| {
        let heap = arena(mode);
        heap.store(0, 0, Value::Scalar(1));
        heap.evacuate(0, false);
        heap.reclaim(0);
        heap.store(0, 0, Value::Scalar(0));
        heap.evacuate(0, false);
        assert_eq!(
            heap.compare_exchange(0, 0, Value::Scalar(0), Value::Scalar(2)),
            Ok(Value::Scalar(0))
        );
    });
}

#[test]
fn pin_blocks_move_and_free_with_explicit_release() {
    both(|mode| {
        let heap = arena(mode);
        heap.evacuate(0, false);
        let mut pin = heap.pin(0, PinReason::Interior);
        assert_eq!(pin.owner(), thread::current().id());
        assert_eq!(pin.epoch(), 1);
        let address = pin.values().as_ptr();
        thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert_eq!(heap.evacuate(0, false), MoveResult::Busy);
                    assert!(!heap.reclaim(0));
                })
                .join()
                .unwrap();
        });
        pin.store(1, Value::Scalar(19));
        assert_eq!(address, pin.values().as_ptr());
        assert_eq!(heap.statistics().pinned_bytes, 4 * size_of::<Value>());
        drop(pin);
        assert!(heap.reclaim(0));
        assert_eq!(heap.load(0, 1), Value::Scalar(19));
        assert_eq!(heap.statistics().pins, 0);
    });
}

#[test]
fn all_native_layout_reasons_use_exclusive_leases() {
    both(|mode| {
        let heap = arena(mode);
        for reason in [
            PinReason::Ffi,
            PinReason::Interior,
            PinReason::NativeArray,
            PinReason::String,
            PinReason::Dispatch,
            PinReason::Specialized,
        ] {
            let pin = heap.pin(0, reason);
            assert_eq!(pin.reason(), reason);
            assert_eq!(pin.values().len(), 4);
            drop(pin);
        }
        assert_eq!(heap.statistics().pins, 0);
    });
}

#[test]
fn pin_drop_on_unwind_releases_gate_and_accounting() {
    both(|mode| {
        let heap = arena(mode);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _pin = heap.pin(0, PinReason::Ffi);
            panic!("native loan unwind");
        }));
        assert!(result.is_err());
        assert_eq!(heap.statistics().pinned_bytes, 0);
        assert_eq!(heap.evacuate(0, false), MoveResult::Moved);
    });
}

#[test]
fn promotion_transfers_mark_ownership_and_children() {
    both(|mode| {
        let heap = arena(mode);
        heap.store(0, 0, Value::Reference(1));
        heap.begin_mark();
        assert_eq!(heap.evacuate(0, true), MoveResult::Moved);
        assert!(heap.is_old(0));
        assert!(heap.is_marked(0));
        assert!(heap.is_marked(1));
        assert!(heap.is_remembered(0));
        heap.finish_mark();
        assert!(!heap.is_remembered(0));
    });
}

#[test]
fn satb_store_retains_overwritten_child() {
    both(|mode| {
        let heap = arena(mode);
        heap.store(0, 0, Value::Reference(1));
        heap.begin_mark();
        heap.store(0, 0, Value::Reference(2));
        assert!(heap.is_marked(1));
        heap.finish_mark();
    });
}

#[test]
fn satb_cas_only_records_successful_replacement() {
    both(|mode| {
        let heap = arena(mode);
        heap.store(0, 0, Value::Reference(1));
        heap.begin_mark();
        assert!(
            heap.compare_exchange(0, 0, Value::Scalar(0), Value::Reference(2))
                .is_err()
        );
        assert!(!heap.is_marked(1));
        assert!(
            heap.compare_exchange(0, 0, Value::Reference(1), Value::Reference(2))
                .is_ok()
        );
        assert!(heap.is_marked(1));
        heap.finish_mark();
    });
}

#[test]
fn native_store_runs_satb_and_card_barriers() {
    both(|mode| {
        let heap = arena(mode);
        heap.evacuate(0, true);
        heap.store(0, 0, Value::Reference(1));
        heap.begin_mark();
        {
            let mut pin = heap.pin(0, PinReason::NativeArray);
            assert_eq!(pin.mark_epoch(), 1);
            pin.store(0, Value::Reference(2));
        }
        assert!(heap.is_marked(1));
        assert!(heap.is_remembered(0));
        heap.finish_mark();
    });
}

#[test]
fn forwarded_old_to_young_handles_need_no_address_repair() {
    both(|mode| {
        let heap = arena(mode);
        heap.evacuate(0, true);
        heap.store(0, 0, Value::Reference(1));
        heap.store(1, 0, Value::Scalar(42));
        heap.begin_mark();
        heap.evacuate(1, false);
        heap.reclaim(1);
        let Value::Reference(child) = heap.load(0, 0) else {
            panic!("reference")
        };
        assert_eq!(heap.load(child, 0), Value::Scalar(42));
        heap.finish_mark();
    });
}

#[test]
fn phase_transition_excludes_promotion_without_spinning() {
    both(|mode| {
        let heap = arena(mode);
        let phase = recover_lock(heap.phase.write());
        assert_eq!(heap.evacuate(0, true), MoveResult::Busy);
        drop(phase);
        assert_eq!(heap.evacuate(0, true), MoveResult::Moved);
    });
}

#[test]
fn concurrent_collectors_cannot_own_same_destination() {
    both(|mode| {
        let heap = arena(mode);
        let start = Rendezvous::new(3);
        let results = thread::scope(|scope| {
            let a = scope.spawn(|| {
                start.wait();
                heap.evacuate(0, false)
            });
            let b = scope.spawn(|| {
                start.wait();
                heap.evacuate(0, true)
            });
            start.wait();
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(
            results.iter().filter(|r| **r == MoveResult::Moved).count(),
            1
        );
        assert_eq!(heap.statistics().copied_values, 4);
    });
}

#[test]
fn reference_cycles_and_fanout_survive_many_epochs() {
    both(|mode| {
        let heap = arena(mode);
        for id in 0..4 {
            for field in 0..4 {
                heap.store(id, field, Value::Reference((id + field) % 4));
            }
        }
        for _ in 0..32 {
            heap.begin_mark();
            for id in 0..4 {
                heap.evacuate(id, true);
                heap.reclaim(id);
            }
            heap.finish_mark();
        }
        for id in 0..4 {
            for field in 0..4 {
                assert_eq!(heap.load(id, field), Value::Reference((id + field) % 4));
            }
        }
    });
}

#[test]
fn frame_and_async_slots_keep_stable_handles() {
    both(|mode| {
        let heap = arena(mode);
        let frame = [0, 1, 2, 3];
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                for id in frame {
                    heap.store(id, 0, Value::Scalar(id as u64));
                    heap.evacuate(id, false);
                    heap.reclaim(id);
                }
                send.send(()).unwrap();
            });
            receive
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            for id in frame {
                assert_eq!(heap.load(id, 0), Value::Scalar(id as u64));
            }
        });
    });
}

#[test]
fn copies_and_scans_scale_with_values_not_history() {
    both(|mode| {
        for objects in [1, 16, 256] {
            for fields in [1, 8] {
                let heap = Heap::new(
                    mode,
                    objects,
                    fields,
                    Heap::required_bytes(mode, objects, fields)
                        + objects * fields * size_of::<Value>(),
                );
                for _ in 0..3 {
                    heap.begin_mark();
                    for id in 0..objects {
                        assert_eq!(heap.evacuate(id, true), MoveResult::Moved);
                        assert!(heap.reclaim(id));
                    }
                    heap.finish_mark();
                }
                let stats = heap.statistics();
                assert_eq!(stats.copied_values, (3 * objects * fields) as u64);
                assert_eq!(stats.traced_values, (3 * objects * fields) as u64);
                assert_eq!(stats.root_visits, (3 * objects) as u64);
                assert_eq!(stats.payload_bytes, objects * fields * size_of::<Value>());
            }
        }
    });
}

#[test]
fn fragmented_retirement_keeps_hard_payload_bound() {
    both(|mode| {
        let heap = arena(mode);
        for id in [3, 1, 0, 2] {
            assert_eq!(heap.evacuate(id, false), MoveResult::Moved);
        }
        for id in [1, 3] {
            assert!(heap.reclaim(id));
        }
        for id in [3, 1] {
            assert_eq!(heap.evacuate(id, false), MoveResult::Moved);
        }
        assert_eq!(
            heap.statistics().peak_payload_bytes,
            8 * 4 * size_of::<Value>()
        );
    });
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Read,
    Write(u64),
    Cas(u64, u64),
}
#[derive(Clone, Copy, Debug)]
struct Event {
    begin: usize,
    end: usize,
    op: Op,
    result: Result<u64, u64>,
}
fn scalar(value: Value) -> u64 {
    let Value::Scalar(value) = value else {
        panic!("scalar")
    };
    value
}

// Exhaustive sequential specification with real-time precedence. Memoization bounds
// expected search work by O(2^operations * distinct_values * operations). Precedence
// masks cost O(operations^2) once, avoiding a repeated scan at every search node.
fn linearizable(events: &[Event]) -> bool {
    fn visit(
        events: &[Event],
        predecessors: &[usize],
        mask: usize,
        value: u64,
        seen: &mut HashSet<(usize, u64)>,
    ) -> bool {
        if mask == (1 << events.len()) - 1 {
            return true;
        }
        if !seen.insert((mask, value)) {
            return false;
        }
        for (i, event) in events.iter().enumerate() {
            if mask & (1 << i) != 0 || predecessors[i] & !mask != 0 {
                continue;
            }
            let (next, output) = match event.op {
                Op::Read => (value, Ok(value)),
                Op::Write(next) => (next, Ok(next)),
                Op::Cas(expected, next) => {
                    if value == expected {
                        (next, Ok(value))
                    } else {
                        (value, Err(value))
                    }
                }
            };
            if output == event.result && visit(events, predecessors, mask | (1 << i), next, seen) {
                return true;
            }
        }
        false
    }
    let predecessors: Vec<usize> = events
        .iter()
        .map(|event| {
            events.iter().enumerate().fold(0, |mask, (j, other)| {
                if other.end < event.begin {
                    mask | (1 << j)
                } else {
                    mask
                }
            })
        })
        .collect();
    visit(events, &predecessors, 0, 0, &mut HashSet::new())
}
fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

#[test]
fn history_checker_rejects_lost_write_and_impossible_cas() {
    assert!(!linearizable(&[
        Event {
            begin: 0,
            end: 1,
            op: Op::Write(1),
            result: Ok(1)
        },
        Event {
            begin: 2,
            end: 3,
            op: Op::Read,
            result: Ok(0)
        }
    ]));
    assert!(!linearizable(&[Event {
        begin: 0,
        end: 1,
        op: Op::Cas(0, 1),
        result: Err(0)
    }]));
}

#[test]
fn randomized_relocation_histories_are_linearizable() {
    both(|mode| {
        for seed in 1..=96 {
            let heap = arena(mode);
            let start = Rendezvous::new(4);
            let clock = Arc::new(AtomicUsize::new(0));
            heap.begin_mark();
            let (events, relocation) = thread::scope(|scope| {
                let mut paused = Vec::new();
                let workers: Vec<_> = (0..3)
                    .map(|worker| {
                        let heap = &heap;
                        let start = &start;
                        let clock = clock.clone();
                        let (hook, call) = pause();
                        paused.push(call);
                        scope.spawn(move || {
                            let mut rng = seed * 17 + worker;
                            let mut hook = Some(hook);
                            start.wait();
                            (0..3)
                                .map(|_| {
                                    let op = match random(&mut rng) % 3 {
                                        0 => Op::Read,
                                        1 => Op::Write(random(&mut rng) % 5),
                                        _ => Op::Cas(random(&mut rng) % 5, random(&mut rng) % 5),
                                    };
                                    if let Some(hook) = hook.take() {
                                        hook.arm(
                                            match op {
                                                Op::Read => Point::LoadGate,
                                                Op::Write(_) => Point::StoreGate,
                                                Op::Cas(..) => Point::CasGate,
                                            },
                                            &clock,
                                        );
                                    }
                                    let begin = tick(&clock);
                                    let result = match op {
                                        Op::Read => Ok(scalar(heap.load(0, 0))),
                                        Op::Write(next) => {
                                            heap.store(0, 0, Value::Scalar(next));
                                            Ok(next)
                                        }
                                        Op::Cas(old, next) => heap
                                            .compare_exchange(
                                                0,
                                                0,
                                                Value::Scalar(old),
                                                Value::Scalar(next),
                                            )
                                            .map(scalar)
                                            .map_err(scalar),
                                    };
                                    Event {
                                        begin,
                                        end: tick(&clock),
                                        op,
                                        result,
                                    }
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                start.wait();
                let entered: Vec<_> = paused.iter().map(PausedCall::entered).collect();
                // All first operations are inside their real Heap method, before its
                // object gate. Forward and free the same object before any can return.
                let relocation = relocate_recorded(&heap, 0, true, &clock);
                assert!(entered.iter().all(|seq| *seq < relocation.forwarded));
                for call in paused {
                    call.resume();
                }
                for _ in 0..24 {
                    assert!(matches!(
                        heap.evacuate(0, true),
                        MoveResult::Moved | MoveResult::Busy | MoveResult::Retired
                    ));
                    // Nonblocking reclaim may lose the gate to a mutator. Its success
                    // is accounted independently; the required success above cannot skip.
                    let _contended_reclaim = heap.reclaim(0);
                }
                heap.finish_mark();
                let events = workers
                    .into_iter()
                    .flat_map(|worker| worker.join().unwrap())
                    .collect::<Vec<_>>();
                (events, relocation)
            });
            assert_overlap(
                &events
                    .iter()
                    .map(|event| (event.begin, event.end))
                    .collect::<Vec<_>>(),
                &relocation,
            );
            let mut events = events;
            let begin = tick(&clock);
            let result = Ok(scalar(heap.load(0, 0)));
            events.push(Event {
                begin,
                end: tick(&clock),
                op: Op::Read,
                result,
            });
            assert!(
                linearizable(&events),
                "mode={mode:?} seed={seed} history={events:?}"
            );
            let stats = heap.statistics();
            assert!((1..=25).contains(&stats.moved));
            assert!(stats.reclaimed >= 1 && stats.reclaimed <= stats.moved);
        }
    });
}

#[test]
fn randomized_contended_cas_preserves_all_committed_increments() {
    both(|mode| {
        let heap = Arc::new(arena(mode));
        let start = Arc::new(Rendezvous::new(5));
        let clock = Arc::new(AtomicUsize::new(0));
        heap.begin_mark();
        let mut paused = Vec::new();
        let workers: Vec<_> = (0..4)
            .map(|worker| {
                let heap = heap.clone();
                let start = start.clone();
                let clock = clock.clone();
                let (hook, call) = pause();
                paused.push(call);
                thread::spawn(move || {
                    let mut hook = Some(hook);
                    let mut first_span = None;
                    start.wait();
                    let mut rng = worker + 7;
                    let mut counts = [0; 4];
                    for iteration in 0..2000 {
                        let id = if iteration == 0 {
                            0
                        } else {
                            (random(&mut rng) % 4) as usize
                        };
                        loop {
                            let old = scalar(heap.load(id, 0));
                            let first = hook.is_some();
                            if let Some(hook) = hook.take() {
                                hook.arm(Point::CasGate, &clock);
                            }
                            let begin = tick(&clock);
                            let result = heap.compare_exchange(
                                id,
                                0,
                                Value::Scalar(old),
                                Value::Scalar(old + 1),
                            );
                            let end = tick(&clock);
                            if first {
                                first_span = Some((begin, end));
                            }
                            if result.is_ok() {
                                counts[id] += 1;
                                break;
                            }
                        }
                    }
                    (counts, first_span.unwrap())
                })
            })
            .collect();
        start.wait();
        let entered: Vec<_> = paused.iter().map(PausedCall::entered).collect();
        let relocation = relocate_recorded(&heap, 0, true, &clock);
        assert!(entered.iter().all(|seq| *seq < relocation.forwarded));
        for call in paused {
            call.resume();
        }
        heap.finish_mark();
        for _ in 0..64 {
            heap.begin_mark();
            for id in 0..4 {
                assert!(matches!(
                    heap.evacuate(id, true),
                    MoveResult::Moved | MoveResult::Busy | MoveResult::Retired
                ));
                let _contended_reclaim = heap.reclaim(id);
            }
            heap.finish_mark();
        }
        let mut expected = [0; 4];
        let mut spans = Vec::new();
        for worker in workers {
            let (counts, span) = worker.join().unwrap();
            spans.push(span);
            for (id, count) in counts.into_iter().enumerate() {
                expected[id] += count;
            }
        }
        assert_overlap(&spans, &relocation);
        for (id, count) in expected.into_iter().enumerate() {
            assert_eq!(scalar(heap.load(id, 0)), count);
        }
        let stats = heap.statistics();
        assert!((1..=257).contains(&stats.moved));
        assert!(stats.reclaimed >= 1 && stats.reclaimed <= stats.moved);
    });
}
