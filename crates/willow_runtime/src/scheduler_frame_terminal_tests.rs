use super::*;

unsafe extern "C" fn channel_poll(frame: *mut c_void) -> i32 {
    // SAFETY: Every fixture frame has initialized channel and direction slots.
    let (channel, send) = unsafe {
        let bytes = frame.cast::<u8>();
        (
            *bytes.add(async_frame_slot_offset(0)).cast::<*mut c_void>(),
            *bytes.add(async_frame_slot_offset(1)).cast::<i64>() != 0,
        )
    };
    // SAFETY: The test roots the channel for the entire drive.
    let ready = unsafe {
        if send {
            crate::channel::willow_channel_send_ready(channel)
        } else {
            crate::channel::willow_channel_recv_ready(channel)
        }
    };
    if ready == 0 {
        RUNTIME_POLL_PENDING
    } else {
        // Close wakes the real waiter. Collect before returning the last poll,
        // while its own frame is still protected by scheduler ownership.
        willow_gc_collect();
        assert_eq!(
            // SAFETY: The active poll retains its frame through collection.
            unsafe { crate::async_frame::frame_terminal_status(frame) },
            0
        );
        RUNTIME_POLL_READY
    }
}

unsafe extern "C" fn cancel_channel_poll(frame: *mut c_void) {
    willow_gc_collect();
    // SAFETY: The active cancellation callback owns the initialized frame.
    let count = unsafe {
        &mut *frame
            .cast::<u8>()
            .add(async_frame_slot_offset(2))
            .cast::<i64>()
    };
    *count += 1;
    assert_eq!(*count, 1, "cancellation cleanup ran twice");
    assert_eq!(
        // SAFETY: The cancellation callback must retain its frame until it returns.
        unsafe { crate::async_frame::frame_terminal_status(frame) },
        0
    );
}

#[test]
fn m2_channel_wait_terminal_reclamation_matrix() {
    let _watchdog = crate::test_sync::Watchdog::new("channel terminal frame matrix");
    let _guard = isolated_runtime();
    for workers in [1, 4, 8] {
        let _workers = M2Workers::set(workers);
        for send in [false, true] {
            for cancel in [false, true] {
                for count in [1, 7, 65] {
                    reset_stress_fixture();
                    crate::frame_lifetime::capture_events(true);
                    let mut channel = crate::channel::willow_channel_new_bounded(0, 1).cast::<u8>();
                    // SAFETY: This root slot stays fixed until the final pop.
                    unsafe { crate::gc::willow_push_root(&raw mut channel) };
                    if send {
                        assert_eq!(
                            // SAFETY: The live channel stores i64 values; filling it forces send parking.
                            unsafe {
                                crate::channel::willow_channel_try_send_i64(channel.cast(), 1)
                            },
                            1
                        );
                    }
                    let ids: Vec<_> = (0..count)
                        .map(|_| {
                            let frame = willow_async_frame_alloc(3, 1);
                            // SAFETY: Allocation reserves three initialized word slots; callbacks
                            // use this exact layout and the channel remains independently rooted.
                            unsafe {
                                *frame
                                    .cast::<u8>()
                                    .add(async_frame_slot_offset(0))
                                    .cast::<*mut u8>() = channel;
                                *frame
                                    .cast::<u8>()
                                    .add(async_frame_slot_offset(1))
                                    .cast::<i64>() = i64::from(send);
                                let id = willow_sched_spawn(channel_poll, frame);
                                willow_sched_set_cancel_fn(id, cancel_channel_poll);
                                id
                            }
                        })
                        .collect();
                    willow_sched_run();
                    // A joined drive proves every callback has returned Pending. Check
                    // actual ownership tokens, not a signal issued before registration.
                    with_global_for_test(|scheduler| {
                        for id in &ids {
                            assert!(
                                scheduler
                                    .with_task(*id, |task| !task.wait_channels().is_empty())
                                    .unwrap()
                            );
                        }
                    });
                    willow_gc_collect();
                    let parked = crate::frame_lifetime::snapshot();
                    assert_eq!(parked.task_frames_running, 0, "{parked:?}");
                    assert_eq!(parked.task_frames_rooted, count, "{parked:?}");
                    assert_eq!(parked.task_frames_reclaimed, 0, "{parked:?}");
                    if cancel {
                        for id in ids.iter().rev() {
                            willow_sched_cancel(*id);
                            willow_sched_cancel(*id);
                        }
                    } else {
                        // SAFETY: The channel is retained by its stable root.
                        unsafe { crate::channel::willow_channel_close(channel.cast()) };
                    }
                    willow_sched_run();
                    assert_global_metadata_reaped("channel terminal cleanup");
                    // Keep the channel live through another collection: stale waiter
                    // ownership must not retain any terminal task frame.
                    for cycle in 1..=8 {
                        willow_gc_collect();
                        let s = crate::frame_lifetime::snapshot();
                        if s.task_frames_reclaimed == count {
                            assert_eq!(s.allocated_frame_bytes, s.reclaimed_frame_bytes, "{s:?}");
                            assert_eq!(s.task_frames_terminal, 0, "{s:?}");
                            assert_eq!(s.task_frames_rooted, 0, "{s:?}");
                            println!(
                                "channel terminal workers={workers} send={send} cancel={cancel} frames={count} cycles={cycle} {s:?}"
                            );
                            break;
                        }
                        assert!(
                            cycle < 8,
                            "channel terminal bound: workers={workers} send={send} cancel={cancel} expected={count} {s:?} events={:?}",
                            crate::frame_lifetime::events()
                        );
                    }
                    // SAFETY: Pop only this fixture's still-live root slot.
                    unsafe { crate::gc::willow_pop_root() };
                    m2_wait_reclaimed(count);
                }
            }
        }
    }
    reset_stress_fixture();
}
