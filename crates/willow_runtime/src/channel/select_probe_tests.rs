use super::*;
use crate::observation::{Counter, Event};

fn probe(channels: &mut [*mut c_void], send: &[u8]) -> Vec<u8> {
    let roots: Vec<_> = channels
        .iter_mut()
        .map(|raw| raw as *mut *mut c_void)
        .collect();
    let mut ready = vec![0; roots.len()];
    for &root in &roots {
        // SAFETY: These mutable cells remain stable through the matching pop.
        unsafe { crate::gc::willow_push_root(root.cast()) };
    }
    // SAFETY: All arrays are initialized, disjoint, live, and have the same length.
    unsafe {
        willow_channel_select_probe(
            roots.as_ptr(),
            send.as_ptr(),
            ready.as_mut_ptr(),
            roots.len(),
        )
    };
    // SAFETY: Pop exactly this helper's still-live root cells.
    unsafe { crate::gc::willow_pop_roots(roots.len() as i32) };
    ready
}

#[test]
fn leased_probe_has_two_ownership_sections_for_unique_and_aliased_arms() {
    let _runtime = crate::gc::isolated_runtime();
    for count in [3, 4, 16, 256] {
        for aliases in [false, true] {
            crate::scheduler::reset_global_scheduler_for_test();
            let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
            let roots: Vec<_> = (0..if aliases { 1 } else { count })
                .map(|_| crate::gc::GcRootHandle::new(willow_channel_new_bounded(0, 1).cast()))
                .collect();
            for root in &roots {
                // SAFETY: The live scalar channel has space for this value.
                unsafe { willow_channel_send_i64(root.load().cast(), 11) };
            }
            crate::scheduler::with_current_task_for_test(task, || {
                let control = crate::scheduler::current_channel_control(task).unwrap();
                let mut channels: Vec<_> = roots
                    .iter()
                    .cycle()
                    .take(count)
                    .map(|root| root.load().cast())
                    .collect();
                let before = Counter(Event::ChannelOwnershipLocks).get();
                assert_eq!(probe(&mut channels, &vec![0; count]), vec![1; count]);
                assert_eq!(Counter(Event::ChannelOwnershipLocks).get() - before, 2);
                assert_eq!(
                    control.channel_ownership().wait_channels().len(),
                    roots.len()
                );
                let before = Counter(Event::ChannelOwnershipLocks).get();
                assert_eq!(probe(&mut channels, &vec![0; count]), vec![1; count]);
                assert_eq!(Counter(Event::ChannelOwnershipLocks).get() - before, 2);
                for root in &roots {
                    // SAFETY: The same rooted channel retains its original reservation.
                    assert_eq!(unsafe { willow_channel_recv_i64(root.load().cast()) }, 11);
                }
                assert!(control.channel_ownership().wait_channels().is_empty());
                println!("probe_arms={count} aliases={aliases} ownership_sections=2");
            });
        }
    }
}

#[test]
fn leased_probe_reconciles_foreign_close_before_closed_winner_can_release_roots() {
    let _runtime = crate::gc::isolated_runtime();
    for registered_before_lease in [false, true] {
        for count in [1, 16, 256] {
            crate::scheduler::reset_global_scheduler_for_test();
            let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
            let roots: Vec<_> = (0..count)
                .map(|_| crate::gc::GcRootHandle::new(willow_channel_new(0).cast()))
                .collect();
            crate::scheduler::with_current_task_for_test(task, || {
                let control = crate::scheduler::current_channel_control(task).unwrap();
                if registered_before_lease {
                    for root in &roots {
                        // SAFETY: The root retains the empty channel.
                        assert_eq!(unsafe { willow_channel_recv_ready(root.load().cast()) }, 0);
                    }
                }
                let mut registration = SelectRegistration::new(control.clone());
                if !registered_before_lease {
                    for root in &roots {
                        // SAFETY: The active lease and root retain this channel.
                        assert_eq!(
                            // SAFETY: The active lease and root retain this channel.
                            unsafe { channel_recv_ready(root.load().cast(), &mut registration) },
                            0
                        );
                    }
                }
                let addresses: Vec<_> = roots.iter().map(|root| root.load() as usize).collect();
                std::thread::spawn(crate::runtime::serving(move || {
                    for raw in addresses {
                        // SAFETY: The parent's roots remain live until this thread joins.
                        unsafe { willow_channel_close(raw as *mut c_void) };
                    }
                }))
                .join()
                .unwrap();
                assert_eq!(control.channel_ownership().wait_channels().len(), count);
                drop(registration);
                assert!(control.channel_ownership().wait_channels().is_empty());
                for root in &roots {
                    let mut value = -1;
                    // SAFETY: The rooted channel is closed and empty; output is writable.
                    assert_eq!(
                        // SAFETY: This rooted closed channel and output cell remain live.
                        unsafe { willow_channel_recv_opt_into(root.load().cast(), &mut value) },
                        1
                    );
                    assert_eq!(value, 0, "None initializes its ABI payload word");
                }
            });
            drop(roots);
            crate::gc::willow_gc_collect();
            // Empty reverse ownership must not dereference the collected wrappers.
            purge_task(task);
        }
    }
}

#[test]
fn leased_probe_replays_exact_revocations_without_removing_new_generations() {
    let _runtime = crate::gc::isolated_runtime();
    for removals in [1, 16, 256, 4096] {
        crate::scheduler::reset_global_scheduler_for_test();
        let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
        crate::scheduler::with_current_task_for_test(task, || {
            let control = crate::scheduler::current_channel_control(task).unwrap();
            let mut registration = SelectRegistration::new(control.clone());
            let old = ChannelOwnershipToken {
                channel: 1,
                role: ChannelRole::RecvWait,
                generation: 1,
            };
            let new = ChannelOwnershipToken {
                generation: 2,
                ..old
            };
            assert!(registration.channels.install_channel_ownership(new));
            for _ in 0..removals {
                control.clear_channel_token(old);
            }
            assert_eq!(control.channel_ownership().wait_channels().len(), removals);
            drop(registration);
            assert_eq!(control.channel_ownership().wait_channels(), [new]);
            // These synthetic tokens never identify a real channel; remove them
            // through the control before any channel-side terminal reconciliation.
            assert!(control.clear_channel_token(new));
            println!("revocations={removals} retained_generation=2");
        });
    }
}

#[test]
fn leased_probe_keeps_send_receive_roles_and_cancelled_registration_recovery() {
    let _runtime = crate::gc::isolated_runtime();
    crate::scheduler::reset_global_scheduler_for_test();
    let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
    let empty = willow_channel_new_bounded(0, 1);
    let full = willow_channel_new_bounded(0, 1);
    // SAFETY: The scalar channel has room for this value.
    unsafe { willow_channel_send_i64(full, 22) };
    crate::scheduler::with_current_task_for_test(task, || {
        let control = crate::scheduler::current_channel_control(task).unwrap();
        assert_eq!(
            probe(&mut [empty, full, full, empty], &[0, 1, 0, 1]),
            [0, 0, 1, 1]
        );
        assert_eq!(control.channel_ownership().wait_channels().len(), 3);
        std::thread::spawn(crate::runtime::serving(move || {
            crate::scheduler::willow_sched_cancel(task)
        }))
        .join()
        .unwrap();
        assert_eq!(probe(&mut [empty, empty, empty], &[0, 0, 0]), [0, 0, 0]);
        purge_task(task);
        assert!(control.channel_ownership().wait_channels().is_empty());
    });
    // SAFETY: Cancellation returned the original scalar value to the shared FIFO.
    assert_eq!(unsafe { willow_channel_recv_i64(full) }, 22);
}

#[test]
fn leased_select_complete_rounds_have_linear_protocol_counts() {
    let _runtime = crate::gc::isolated_runtime();
    for rounds in [1, 16, 256, 4096] {
        crate::scheduler::reset_global_scheduler_for_test();
        let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
        let mut channels = std::array::from_fn::<_, 4, _>(|_| willow_channel_new_bounded(0, 1));
        for raw in channels {
            // SAFETY: The scalar channel remains live for every measured round.
            unsafe { willow_channel_send_i64(raw, 11) };
        }
        crate::scheduler::with_current_task_for_test(task, || {
            let ownership = Counter(Event::ChannelOwnershipLocks).get();
            let channel = Counter(Event::ChannelStateLocks).get();
            for round in 0..rounds {
                assert_eq!(probe(&mut channels, &[0; 4]), [1; 4]);
                let winner = channels[round % 4];
                crate::channel::select_cleanup_tests::cleanup(&mut channels, winner, 0);
                // SAFETY: The selected live channel owns one available scalar value.
                assert_eq!(unsafe { willow_channel_recv_i64(winner) }, 11);
                // SAFETY: Consumption freed the capacity of this live scalar channel.
                unsafe { willow_channel_send_i64(winner, 11) };
            }
            let ownership = Counter(Event::ChannelOwnershipLocks).get() - ownership;
            let channel = Counter(Event::ChannelStateLocks).get() - channel;
            assert_eq!(ownership, 4 * rounds);
            assert_eq!(channel, 9 * rounds);
            println!(
                "complete_select_rounds={rounds} arms=4 ownership_sections={ownership} channel_sections={channel}"
            );
        });
    }
}
