use super::*;
use crate::observation::{Counter, Event};

pub(super) fn cleanup(channels: &mut [*mut c_void], winner: *mut c_void, direction: i64) {
    let roots: Vec<_> = channels
        .iter_mut()
        .map(|raw| raw as *mut *mut c_void)
        .collect();
    for &root in &roots {
        // SAFETY: The mutable slice's cells remain stable through the matching pop.
        unsafe { crate::gc::willow_push_root(root.cast()) };
    }
    // SAFETY: All cells are registered, live, and disjoint; the test owns this poll.
    unsafe { willow_channel_select_cleanup_many(roots.as_ptr(), roots.len(), winner, direction) };
    // SAFETY: Pop exactly this helper's still-live root registrations.
    unsafe { crate::gc::willow_pop_roots(roots.len() as i32) };
}

fn ownership(task: u64) -> Vec<ChannelOwnershipToken> {
    crate::scheduler::with_global_for_test(|scheduler| {
        scheduler
            .with_task(task, |task| task.wait_channels().to_vec())
            .unwrap()
    })
}

#[test]
fn batch_cleanup_preserves_winning_role_and_unrelated_channels() {
    let _runtime = crate::gc::isolated_runtime();
    for direction in [-1, 0, 1] {
        crate::scheduler::reset_global_scheduler_for_test();
        let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
        let raw = willow_channel_new_bounded(0, 1);
        let unrelated = willow_channel_new(0);
        // SAFETY: Live scalar channel.
        unsafe { willow_channel_send_i64(raw, 11) };
        crate::scheduler::with_current_task_for_test(task, || {
            // SAFETY: All handles are live channels retained by this test.
            unsafe {
                assert_eq!(willow_channel_recv_ready(raw), 1);
                assert_eq!(willow_channel_send_ready(raw), 0);
                assert_eq!(willow_channel_recv_ready(unrelated), 0);
            }
            let before = ownership(task);
            let other = *before
                .iter()
                .find(|token| token.channel != super::token(raw, ChannelRole::RecvWait, 0).channel)
                .unwrap();
            cleanup(&mut [raw, raw, std::ptr::null_mut()], raw, direction);
            let after = ownership(task);
            assert!(after.contains(&other));
            assert_eq!(after.len(), if direction == -1 { 1 } else { 2 });
            if direction != -1 {
                assert!(after.iter().any(|token| token.channel != other.channel
                    && token.role
                        == if direction == 0 {
                            ChannelRole::RecvWait
                        } else {
                            ChannelRole::SendWait
                        }));
            }
            cleanup(&mut [raw, raw], std::ptr::null_mut(), -1);
            assert_eq!(ownership(task), [other]);
        });
        purge_task(task);
    }
}

#[test]
fn batch_cleanup_indexes_aliases_once_and_scales_with_unique_arms() {
    let _runtime = crate::gc::isolated_runtime();
    for unique in [1, 4, 16, 256] {
        for repeats in [1, 4, 16] {
            crate::scheduler::reset_global_scheduler_for_test();
            let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
            let channels: Vec<_> = (0..unique)
                .map(|_| willow_channel_new_bounded(0, 1))
                .collect();
            crate::scheduler::with_current_task_for_test(task, || {
                for &raw in &channels {
                    // SAFETY: Each live scalar channel is retained through cleanup.
                    unsafe { willow_channel_send_i64(raw, 11) };
                    // SAFETY: The same live channel holds one available value.
                    assert_eq!(unsafe { willow_channel_recv_ready(raw) }, 1);
                }
                let mut aliases: Vec<_> = channels
                    .iter()
                    .copied()
                    .cycle()
                    .take(unique * repeats)
                    .collect();
                let locks = Counter(Event::ChannelOwnershipLocks).get();
                let channel_locks = Counter(Event::SelectCleanupChannelLocks).get();
                let hashes = Counter(Event::ChannelOwnershipHashes).get();
                let scans = Counter(Event::ChannelOwnershipScans).get();
                cleanup(&mut aliases, channels[0], 0);
                assert_eq!(Counter(Event::ChannelOwnershipLocks).get() - locks, 1);
                assert_eq!(
                    Counter(Event::SelectCleanupChannelLocks).get() - channel_locks,
                    unique - 1
                );
                let hashes = Counter(Event::ChannelOwnershipHashes).get() - hashes;
                let scans = Counter(Event::ChannelOwnershipScans).get() - scans;
                assert!(hashes <= 8 * unique * repeats);
                assert!(scans <= 8 * unique * repeats);
                println!(
                    "unique={unique} aliases={repeats} ownership_locks=1 channel_locks={} hashes={hashes} scans={scans}",
                    unique - 1
                );
                assert_eq!(ownership(task).len(), 1);
                // Winner still consumes from the same FIFO; losers remain available.
                for &raw in &channels {
                    // SAFETY: The live scalar channel still holds its original value.
                    assert_eq!(unsafe { willow_channel_recv_i64(raw) }, 11);
                }
                assert!(ownership(task).is_empty());
            });
        }
    }
}

#[test]
fn batch_cleanup_recovers_fifo_before_and_after_peer_consumption() {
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
        let raw = willow_channel_new_bounded(0, 2);
        for task in [first, second, third] {
            crate::scheduler::with_current_task_for_test(task, || {
                // SAFETY: The scalar channel remains live through all reservations.
                assert_eq!(unsafe { willow_channel_recv_ready(raw) }, 0);
            });
        }
        // SAFETY: The live bounded channel has space for both scalar values.
        unsafe {
            willow_channel_send_i64(raw, 11);
            willow_channel_send_i64(raw, 22);
        }
        let mut consumed = Vec::new();
        if peer_first {
            crate::scheduler::with_current_task_for_test(second, || {
                // SAFETY: The second waiter owns availability, not a fixed value slot.
                consumed.push(unsafe { willow_channel_recv_i64(raw) });
            });
        }
        crate::scheduler::with_current_task_for_test(first, || {
            cleanup(&mut [raw, raw], std::ptr::null_mut(), -1);
        });
        if !peer_first {
            crate::scheduler::with_current_task_for_test(second, || {
                // SAFETY: The second waiter's reservation remains live after loser recovery.
                consumed.push(unsafe { willow_channel_recv_i64(raw) });
            });
        }
        crate::scheduler::with_current_task_for_test(third, || {
            // SAFETY: Reconciliation offers the remaining FIFO value to the third waiter.
            consumed.push(unsafe { willow_channel_recv_i64(raw) });
        });
        assert_eq!(consumed, [11, 22]);
        assert!(ownership(first).is_empty());
        assert!(ownership(second).is_empty());
        assert!(ownership(third).is_empty());
    }
}

#[test]
fn detached_cleanup_never_removes_a_newer_generation() {
    let _runtime = crate::gc::isolated_runtime();
    crate::scheduler::reset_global_scheduler_for_test();
    let task = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
    let raw = willow_channel_new(0);
    crate::scheduler::with_current_task_for_test(task, || {
        // SAFETY: The test retains the live channel.
        assert_eq!(unsafe { willow_channel_recv_ready(raw) }, 0);
        let old = ownership(task)[0];
        let mut channels = [SelectCleanup {
            channel: old.channel,
            ..SelectCleanup::default()
        }];
        crate::scheduler::take_select_channels(task, &mut channels);
        assert_eq!(channels[0].tokens[0], Some(old));
        // SAFETY: This channel's native core stays live for the entire test.
        let channel = unsafe { channel_from_raw(raw) }.unwrap();
        {
            let mut state = channel.state.lock().unwrap();
            assert!(state.waiters.remove_ticket(task, old.generation));
            assert!(register_wait(
                raw,
                &mut state.waiters,
                task,
                ChannelRole::RecvWait
            ));
            remove_exact_channel(&mut state, task, old);
            assert_ne!(state.waiters.ticket(task), Some(old.generation));
            assert!(state.waiters.ticket(task).is_some());
        }
        assert_ne!(ownership(task)[0], old);
        cleanup(&mut [raw], std::ptr::null_mut(), -1);
        assert!(ownership(task).is_empty());
    });
}

#[test]
fn batch_cleanup_roots_every_channel_through_collecting_deferred_compensation() {
    let _runtime = crate::gc::isolated_runtime();
    for cases in [4, 16] {
        crate::scheduler::reset_global_scheduler_for_test();
        let owner = crate::scheduler::with_global_for_test(|s| s.spawn_parked_placeholder());
        let setup_roots: Vec<_> = (0..cases)
            .map(|_| crate::gc::GcRootHandle::new(willow_channel_new_bounded(1, 1).cast()))
            .collect();
        for root in &setup_roots {
            let raw = root.load().cast();
            let bytes = b"batch cleanup child";
            // SAFETY: The static bytes remain readable for their declared length.
            let text =
                unsafe { crate::string::willow_string_alloc(bytes.as_ptr(), bytes.len() as i64) };
            // SAFETY: The rooted reference channel and live string use the pointer ABI.
            unsafe { willow_channel_send_ptr(raw, text.cast()) };
            crate::scheduler::with_current_task_for_test(owner, || {
                // SAFETY: This registered root retains the channel.
                assert_eq!(unsafe { willow_channel_recv_ready(root.load().cast()) }, 1);
            });
            // SAFETY: The root retains the channel's stable native core.
            let core = unsafe { channel_from_raw(root.load().cast()) }.unwrap();
            for id in 0..33 {
                core.state.lock().unwrap().waiters.register(u64::MAX - id);
            }
        }
        let mut channels: Vec<_> = setup_roots.iter().map(|root| root.load().cast()).collect();
        drop(setup_roots);
        // No collection occurs between dropping setup roots and the helper
        // registering each caller cell. All subsequent wakes/allocations collect.
        crate::scheduler::with_current_task_for_test(owner, || {
            crate::gc::set_gc_stress_for_test(Some("alloc,scheduler,minor"));
            struct RestoreStress;
            impl Drop for RestoreStress {
                fn drop(&mut self) {
                    crate::gc::set_gc_stress_for_test(None);
                }
            }
            let _stress = RestoreStress;
            cleanup(&mut channels, std::ptr::null_mut(), -1);
        });
        assert!(ownership(owner).is_empty());
        assert_eq!(deferred::jobs_for_test().len(), cases);
        let roots: Vec<_> = channels
            .iter()
            .map(|raw| crate::gc::GcRootHandle::new(raw.cast()))
            .collect();
        let mut polls = 0;
        while deferred::drive_for_test() != 0 {
            polls += 1;
            assert!(polls <= 2 * cases, "each bounded stale queue must drain");
        }
        for root in roots {
            // SAFETY: The rooted reference channel retains the original string.
            let value = unsafe { willow_channel_recv_ptr(root.load().cast()) };
            // SAFETY: The just-consumed string is live; no collection intervenes.
            assert_eq!(
                // SAFETY: No collection intervenes after consuming this live string.
                unsafe { crate::string::willow_string_as_str(value.cast()) },
                "batch cleanup child"
            );
        }
    }
}
