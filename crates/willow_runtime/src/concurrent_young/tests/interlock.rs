use super::*;

#[derive(Clone, Copy, Debug)]
enum Replacement {
    Store,
    Cas,
    Native,
}
impl Replacement {
    fn point(self) -> Point {
        match self {
            Self::Store => Point::StoreGate,
            Self::Cas => Point::CasGate,
            Self::Native => Point::PinGate,
        }
    }
    fn write(self, heap: &Heap) {
        match self {
            Self::Store => heap.store(0, 0, Value::Reference(2)),
            Self::Cas => assert_eq!(
                heap.compare_exchange(0, 0, Value::Reference(1), Value::Reference(2)),
                Ok(Value::Reference(1))
            ),
            Self::Native => heap
                .pin(0, PinReason::NativeArray)
                .store(0, Value::Reference(2)),
        }
    }
}
fn marks_and_card(heap: &Heap, marks: [bool; 4], card: bool) {
    for (id, marked) in marks.into_iter().enumerate() {
        assert_eq!(heap.is_marked(id), marked, "mark for identity {id}");
    }
    assert_eq!(heap.is_remembered(0), card);
}

fn read_old_edge_during_target_move(heap: &Arc<Heap>, clock: &Arc<AtomicUsize>) {
    let (hook, call) = pause();
    thread::scope(|scope| {
        let reader = scope.spawn({
            let heap = heap.clone();
            let clock = clock.clone();
            move || {
                hook.arm(Point::LoadGate, &clock);
                let begin = tick(&clock);
                let Value::Reference(child) = heap.load(0, 0) else {
                    panic!("old edge")
                };
                assert_eq!(child, 2);
                assert_eq!(heap.load(child, 0), Value::Scalar(202));
                (begin, tick(&clock))
            }
        });
        let entered = call.entered();
        let relocation = relocate_recorded(heap, 2, false, clock);
        assert!(entered < relocation.forwarded);
        call.resume();
        assert_overlap(&[reader.join().unwrap()], &relocation);
    });
}

fn replacement_vs_promotion(mode: Barrier, replacement: Replacement, promotion_first: bool) {
    let heap = Arc::new(arena(mode));
    let clock = Arc::new(AtomicUsize::new(0));
    heap.store(0, 0, Value::Reference(1));
    heap.store(2, 0, Value::Scalar(202));
    heap.begin_mark();
    let (collector_hook, collector_call) = pause();
    let (writer_hook, writer_call) = pause();
    thread::scope(|scope| {
        let collector = scope.spawn({
            let heap = heap.clone();
            let clock = clock.clone();
            move || {
                collector_hook.arm(
                    if promotion_first {
                        Point::Forwarded
                    } else {
                        Point::EvacuationGate
                    },
                    &clock,
                );
                let forward = (!promotion_first).then(|| record(Point::Forwarded, &clock));
                assert_eq!(heap.evacuate(0, true), MoveResult::Moved);
                forward.map(|sequence| observed(&sequence))
            }
        });
        let collector_entered = collector_call.entered();
        if promotion_first {
            marks_and_card(&heap, [true, true, false, false], true);
        }
        let writer = scope.spawn({
            let heap = heap.clone();
            let clock = clock.clone();
            move || {
                if promotion_first {
                    writer_hook.arm(replacement.point(), &clock);
                }
                let written = record(Point::Written, &clock);
                replacement.write(&heap);
                observed(&written)
            }
        });
        if promotion_first {
            let writer_entered = writer_call.entered();
            collector_call.resume();
            assert!(collector.join().unwrap().is_none());
            // The mutation is inside the API but has not acquired the object gate:
            // freeing its old physical copy must not invalidate the pending access.
            let reclaimed = reclaim_recorded(&heap, 0, &clock);
            writer_call.resume();
            let written = writer.join().unwrap();
            assert!(
                collector_entered < writer_entered
                    && writer_entered < reclaimed
                    && reclaimed < written
            );
        } else {
            let written = writer.join().unwrap();
            // The removed child is retained by SATB, independently of promotion.
            // No blanket final mark has run; the inserted child is still unmarked.
            marks_and_card(&heap, [false, true, false, false], false);
            assert!(!heap.is_old(0));
            collector_call.resume();
            let forwarded = collector.join().unwrap().unwrap();
            assert!(collector_entered < written && written < forwarded);
            assert!(forwarded < reclaim_recorded(&heap, 0, &clock));
        }
    });
    assert!(heap.is_old(0));
    assert_eq!(heap.load(0, 0), Value::Reference(2));
    let expected = [true, true, !promotion_first, false];
    marks_and_card(&heap, expected, true);
    read_old_edge_during_target_move(&heap, &clock);
    marks_and_card(&heap, expected, true);
    heap.finish_mark();
}

#[test]
fn reference_replacement_races_promotion_and_target_forwarding() {
    both(|mode| {
        for replacement in [Replacement::Store, Replacement::Cas, Replacement::Native] {
            for promotion_first in [false, true] {
                replacement_vs_promotion(mode, replacement, promotion_first);
            }
        }
    });
}

fn replacement_vs_mark_transition(mode: Barrier, replacement: Replacement, finishing: bool) {
    let heap = Arc::new(arena(mode));
    let clock = Arc::new(AtomicUsize::new(0));
    heap.store(0, 0, Value::Reference(1));
    relocate_recorded(&heap, 0, true, &clock);
    // Finish one setup epoch so the old owner's card starts clean. Otherwise
    // promotion's dirty card could hide a missing store/CAS/native card barrier.
    assert_eq!(heap.begin_mark(), 1);
    heap.finish_mark();
    assert!(!heap.is_remembered(0));
    if finishing {
        assert_eq!(heap.begin_mark(), 2);
    }
    let (entry_hook, entry_call) = pause();
    let (write_hook, write_call) = pause();
    let (attempt_tx, attempt_rx) = mpsc::channel();
    thread::scope(|scope| {
        let writer = scope.spawn({
            let heap = heap.clone();
            let clock = clock.clone();
            move || {
                entry_hook.arm(replacement.point(), &clock);
                write_hook.arm(Point::Written, &clock);
                replacement.write(&heap);
            }
        });
        let entered = entry_call.entered();
        let marker = scope.spawn({
            let heap = heap.clone();
            let clock = clock.clone();
            move || {
                let blocked_heap = heap.clone();
                let attempted_clock = clock.clone();
                arm(
                    if finishing {
                        Point::FinishMarkAttempt
                    } else {
                        Point::BeginMarkAttempt
                    },
                    move || {
                        assert!(
                            matches!(
                                blocked_heap.phase.try_write(),
                                Err(TryLockError::WouldBlock)
                            ),
                            "mutation must own its mark-epoch lease"
                        );
                        attempt_tx.send(tick(&attempted_clock)).unwrap();
                    },
                );
                let changed = record(
                    if finishing {
                        Point::MarkFinished
                    } else {
                        Point::MarkActive
                    },
                    &clock,
                );
                if finishing {
                    heap.finish_mark();
                } else {
                    assert_eq!(heap.begin_mark(), 2);
                }
                observed(&changed)
            }
        });
        let attempted = attempt_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        entry_call.resume();
        let written = write_call.entered();
        // This checkpoint is after the reference write but before releasing the
        // actual phase/object guards. The waiting marker cannot hide these bits.
        marks_and_card(
            &heap,
            if finishing {
                [false, true, false, false]
            } else {
                [true; 4]
            },
            true,
        );
        assert!(entered < attempted && attempted < written);
        write_call.resume();
        writer.join().unwrap();
        let changed = marker.join().unwrap();
        assert!(written < changed);
    });
    assert_eq!(heap.load(0, 0), Value::Reference(2));
    if finishing {
        marks_and_card(&heap, [true; 4], false);
        assert_eq!(heap.begin_mark(), 3);
    } else {
        marks_and_card(&heap, [false; 4], true);
    }
    relocate_recorded(&heap, 0, true, &clock);
    // A fresh promotion scan must retain the new child, not the prior epoch's
    // removed child. The untouched fourth identity detects premature finish_mark.
    marks_and_card(&heap, [true, false, true, false], true);
    heap.finish_mark();
}

#[test]
fn reference_store_cas_and_native_write_hold_epoch_across_mark_transitions() {
    both(|mode| {
        for replacement in [Replacement::Store, Replacement::Cas, Replacement::Native] {
            for finishing in [false, true] {
                replacement_vs_mark_transition(mode, replacement, finishing);
            }
        }
    });
}

#[test]
fn native_pin_release_orders_mark_finish_and_retired_reclamation() {
    both(|mode| {
        let heap = Arc::new(arena(mode));
        let clock = Arc::new(AtomicUsize::new(0));
        heap.store(0, 0, Value::Reference(1));
        heap.begin_mark();
        assert_eq!(heap.evacuate(0, true), MoveResult::Moved);
        let (written_hook, written_call) = pause();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        thread::scope(|scope| {
            let native = scope.spawn({
                let heap = heap.clone();
                let clock = clock.clone();
                move || {
                    let mut pin = heap.pin(0, PinReason::Ffi);
                    let address = pin.values().as_ptr();
                    written_hook.arm(Point::Written, &clock);
                    pin.store(0, Value::Reference(2));
                    assert_eq!(address, pin.values().as_ptr());
                    // Record before Drop: the marker can acquire the released lease
                    // before the native thread executes another instruction after Drop.
                    let release_begin = tick(&clock);
                    drop(pin);
                    release_begin
                }
            });
            let written = written_call.entered();
            let marker = scope.spawn({
                let heap = heap.clone();
                let clock = clock.clone();
                move || {
                    let held_heap = heap.clone();
                    let attempted_clock = clock.clone();
                    arm(Point::FinishMarkAttempt, move || {
                        assert!(matches!(
                            held_heap.phase.try_write(),
                            Err(TryLockError::WouldBlock)
                        ));
                        attempt_tx.send(tick(&attempted_clock)).unwrap();
                    });
                    let finished = record(Point::MarkFinished, &clock);
                    heap.finish_mark();
                    observed(&finished)
                }
            });
            let attempted = attempt_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            marks_and_card(&heap, [true, true, false, false], true);
            assert!(
                !heap.reclaim(0),
                "native loan must keep retired copy unreclaimable"
            );
            assert_eq!(heap.evacuate(0, true), MoveResult::Busy);
            assert!(heap.statistics().pinned_bytes > 0);
            written_call.resume();
            let release_begin = native.join().unwrap();
            let reclaimed = reclaim_recorded(&heap, 0, &clock);
            let finished = marker.join().unwrap();
            assert!(written < attempted && attempted < release_begin);
            assert!(release_begin < reclaimed && release_begin < finished);
        });
        assert_eq!(heap.statistics().pins, 0);
        assert_eq!(heap.statistics().pinned_bytes, 0);
        assert_eq!(heap.load(0, 0), Value::Reference(2));
        marks_and_card(&heap, [true; 4], false);
    });
}
