use super::*;
use crate::observation::{Counter, Event};

fn probe(channels: &mut [*mut c_void]) -> i64 {
    let mut roots = [std::ptr::null_mut(); 4];
    for (root, channel) in roots.iter_mut().zip(channels.iter_mut()) {
        *root = channel;
        // SAFETY: The slice cells remain live and stable until the matching pop.
        unsafe { crate::gc::willow_push_root((*root).cast()) };
    }
    // SAFETY: Two to four registered cells retain the channels through the call.
    let selected = unsafe { willow_channel_select_recv_probe(roots.as_ptr(), channels.len()) };
    // SAFETY: Pop exactly the cells registered by this helper.
    unsafe { crate::gc::willow_pop_roots(channels.len() as i32) };
    selected
}

fn cleanup(channels: &mut [*mut c_void], winner: *mut c_void) {
    super::super::select_cleanup_tests::cleanup(channels, winner, 0);
}

#[test]
fn bounded_receive_complete_path_reserves_only_one_arm_and_locks_each_core_once() {
    let _runtime = crate::gc::isolated_runtime();
    for arms in 2..=4 {
        for aliases in [false, true] {
            crate::scheduler::reset_global_scheduler_for_test();
            let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
            let unique = if aliases { 1 } else { arms };
            let roots: Vec<_> = (0..unique)
                .map(|_| crate::gc::GcRootHandle::new(willow_channel_new_bounded(0, 1).cast()))
                .collect();
            for root in &roots {
                // SAFETY: The rooted scalar channel has capacity for one value.
                unsafe { willow_channel_send_i64(root.load().cast(), 11) };
            }
            crate::scheduler::with_current_task_for_test(task, || {
                let control = crate::scheduler::current_channel_control(task).unwrap();
                for rounds in [1, 16, 256] {
                    let mut channel_sections = 0;
                    let mut ownership_sections = 0;
                    for _ in 0..rounds {
                        let mut channels: Vec<_> = roots
                            .iter()
                            .cycle()
                            .take(arms)
                            .map(|root| root.load().cast())
                            .collect();
                        let before = Counter(Event::ChannelStateLocks).get();
                        let ownership = Counter(Event::ChannelOwnershipLocks).get();
                        let selected = probe(&mut channels);
                        assert!((0..arms as i64).contains(&selected));
                        let winner = channels[selected as usize];
                        cleanup(&mut channels, winner);
                        // SAFETY: Only this winner's live reservation is consumed.
                        assert_eq!(unsafe { willow_channel_recv_i64(winner) }, 11);
                        channel_sections += Counter(Event::ChannelStateLocks).get() - before;
                        ownership_sections +=
                            Counter(Event::ChannelOwnershipLocks).get() - ownership;
                        assert!(control.channel_ownership().wait_channels().is_empty());
                        // SAFETY: Replenish exactly the consumed scalar value.
                        unsafe { willow_channel_send_i64(winner, 11) };
                    }
                    assert_eq!(channel_sections, rounds * (unique + 1));
                    assert_eq!(ownership_sections, rounds * 3);
                    println!(
                        "bounded_select arms={arms} aliases={aliases} rounds={rounds} channel_sections={channel_sections} ownership_sections={ownership_sections}"
                    );
                }
            });
        }
    }
}

#[test]
fn bounded_receive_pending_wake_and_losing_generation_recover_fifo() {
    let _runtime = crate::gc::isolated_runtime();
    for peer_first in [false, true] {
        crate::scheduler::reset_global_scheduler_for_test();
        let (first, second, third) = crate::scheduler::with_global_for_test(|s| {
            (
                s.spawn_parked_placeholder(),
                s.spawn_parked_placeholder(),
                s.spawn_parked_placeholder(),
            )
        });
        let root = crate::gc::GcRootHandle::new(willow_channel_new_bounded(0, 2).cast());
        let other = crate::gc::GcRootHandle::new(willow_channel_new(0).cast());
        crate::scheduler::with_current_task_for_test(first, || {
            assert_eq!(probe(&mut [root.load().cast(), other.load().cast()]), -1);
        });
        for task in [second, third] {
            crate::scheduler::with_current_task_for_test(task, || {
                // SAFETY: The root retains the empty scalar channel.
                assert_eq!(unsafe { willow_channel_recv_ready(root.load().cast()) }, 0);
            });
        }
        // SAFETY: Both queued scalar values fit the live channel.
        unsafe {
            willow_channel_send_i64(root.load().cast(), 11);
            willow_channel_send_i64(root.load().cast(), 22);
        }
        let mut values = Vec::new();
        if peer_first {
            crate::scheduler::with_current_task_for_test(second, || {
                // SAFETY: This peer owns availability in the shared FIFO.
                values.push(unsafe { willow_channel_recv_i64(root.load().cast()) });
            });
        }
        crate::scheduler::with_current_task_for_test(first, || {
            assert_eq!(probe(&mut [root.load().cast(), other.load().cast()]), 0);
            // Simulate cancellation/losing selection before consumption.
            cleanup(
                &mut [root.load().cast(), other.load().cast()],
                std::ptr::null_mut(),
            );
        });
        if !peer_first {
            crate::scheduler::with_current_task_for_test(second, || {
                // SAFETY: The older reservation survives recovery of its peer.
                values.push(unsafe { willow_channel_recv_i64(root.load().cast()) });
            });
        }
        crate::scheduler::with_current_task_for_test(third, || {
            // SAFETY: Recovery offers the remaining shared FIFO value to this waiter.
            values.push(unsafe { willow_channel_recv_i64(root.load().cast()) });
        });
        assert_eq!(values, [11, 22]);
    }
}

#[test]
fn bounded_receive_handles_closed_null_aliases_and_unrelated_ownership() {
    let _runtime = crate::gc::isolated_runtime();
    crate::scheduler::reset_global_scheduler_for_test();
    let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
    let empty = crate::gc::GcRootHandle::new(willow_channel_new(0).cast());
    let closed = crate::gc::GcRootHandle::new(willow_channel_new(0).cast());
    let unrelated = crate::gc::GcRootHandle::new(willow_channel_new(0).cast());
    // SAFETY: The rooted channel is live and initially empty.
    unsafe { willow_channel_close(closed.load().cast()) };
    crate::scheduler::with_current_task_for_test(task, || {
        assert_eq!(
            // SAFETY: The rooted channel remains live through registration.
            unsafe { willow_channel_recv_ready(unrelated.load().cast()) },
            0
        );
        for winner in [closed.load().cast(), std::ptr::null_mut()] {
            let mut channels = [empty.load().cast(), winner, empty.load().cast()];
            assert_eq!(probe(&mut channels), 1);
            cleanup(&mut channels, winner);
            let control = crate::scheduler::current_channel_control(task).unwrap();
            assert_eq!(control.channel_ownership().wait_channels().len(), 1);
        }
        cleanup(&mut [unrelated.load().cast()], std::ptr::null_mut());
    });
}

#[test]
fn bounded_receive_cancellation_never_claims_unreserved_values() {
    let _runtime = crate::gc::isolated_runtime();
    crate::scheduler::reset_global_scheduler_for_test();
    let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
    let roots: Vec<_> = (0..4)
        .map(|_| {
            let root = crate::gc::GcRootHandle::new(willow_channel_new_bounded(0, 1).cast());
            // SAFETY: Populate the rooted scalar channel.
            unsafe { willow_channel_send_i64(root.load().cast(), 11) };
            root
        })
        .collect();
    crate::scheduler::with_current_task_for_test(task, || {
        crate::scheduler::willow_sched_cancel(task);
        let mut channels: Vec<_> = roots.iter().map(|root| root.load().cast()).collect();
        assert_eq!(probe(&mut channels), -1);
        for &raw in &channels {
            // SAFETY: Each root retains its channel through this state inspection.
            let core = unsafe { channel_from_raw(raw) }.unwrap();
            let state = core.state.lock().unwrap();
            assert!(state.recv_claims.is_empty());
            assert!(state.waiters.is_empty());
            assert_eq!(state.values.len(), 1);
        }
    });
    for root in &roots {
        // SAFETY: Cancellation left every value available to another receiver.
        assert_eq!(unsafe { willow_channel_recv_i64(root.load().cast()) }, 11);
    }
}

#[test]
fn bounded_receive_lock_order_is_independent_of_source_order() {
    let _runtime = crate::gc::isolated_runtime();
    for arms in 2..=4 {
        crate::scheduler::reset_global_scheduler_for_test();
        let ids = crate::scheduler::with_global_for_test(|s| {
            [s.spawn_parked_placeholder(), s.spawn_parked_placeholder()]
        });
        let roots: Vec<_> = (0..arms)
            .map(|_| {
                let root = crate::gc::GcRootHandle::new(willow_channel_new(0).cast());
                for _ in 0..256 {
                    // SAFETY: Populate this rooted unbounded scalar channel.
                    unsafe { willow_channel_send_i64(root.load().cast(), 11) };
                }
                root
            })
            .collect();
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (done, completed) = std::sync::mpsc::channel();
        let handles: Vec<_> = ids
            .into_iter()
            .enumerate()
            .map(|(order, id)| {
                let start = start.clone();
                let done = done.clone();
                let mut addresses: Vec<_> = roots.iter().map(|root| root.load() as usize).collect();
                if order == 1 {
                    addresses.reverse();
                }
                std::thread::spawn(crate::runtime::serving(move || {
                    let _mutator = crate::gc::MutatorRegistration::new();
                    crate::scheduler::with_current_task_for_test(id, || {
                        let mut channels: Vec<_> =
                            addresses.into_iter().map(|p| p as *mut c_void).collect();
                        start.wait();
                        for _ in 0..128 {
                            let selected = probe(&mut channels);
                            assert!(selected >= 0);
                            let winner = channels[selected as usize];
                            cleanup(&mut channels, winner);
                            // SAFETY: The winning reservation and fixture roots retain this value.
                            assert_eq!(unsafe { willow_channel_recv_i64(winner) }, 11);
                        }
                    });
                    done.send(()).unwrap();
                }))
            })
            .collect();
        for _ in 0..2 {
            completed
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("opposite select arm order must not deadlock");
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }
}
