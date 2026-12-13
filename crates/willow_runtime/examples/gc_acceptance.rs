#![allow(
    clippy::unwrap_used,
    reason = "Standalone runtime measurement and acceptance fixtures fail fast like tests"
)]

//! Isolated graph probe for benches/gc_acceptance. Never a universal GC gate.
#![no_main]
use std::cell::Cell;
use std::time::Instant;
use willow_abi::environment::Setting;
#[path = "gc_acceptance/input.rs"]
mod input;
#[path = "probe_support/output.rs"]
mod probe_output;
macro_rules! output {
    ($($arg:tt)*) => { probe_output::line(format_args!($($arg)*), true) };
}
macro_rules! progress {
    ($($arg:tt)*) => { probe_output::line(format_args!($($arg)*), false) };
}
#[path = "gc_acceptance/transport.rs"]
mod transport;
#[path = "gc_acceptance/workloads.rs"]
mod workloads;
use willow_runtime::{gc, gc_telemetry as t};

fn snapshot() -> t::WillowGcStatsV4 {
    let mut value = t::WillowGcStatsV4::default();
    let size = std::mem::size_of_val(&value) as i64;
    assert_eq!(
        // SAFETY: The backing buffer covers the selected record on success; rejected requests
        // write nothing.
        unsafe {
            t::willow_gc_stats_snapshot(4, (&mut value as *mut t::WillowGcStatsV4).cast(), size)
        },
        size
    );
    value
}
fn endpoint(label: &str) {
    let entered = t::timestamp_ns();
    t::flush_observations();
    let s = snapshot();
    t::flush_observations();
    let o = t::observations::snapshot();
    let b = s.baseline.baseline.baseline;
    let stop = t::stops::snapshot_stops();
    let timestamp = if label == "before" {
        entered
    } else {
        t::timestamp_ns()
    };
    output!(
        "{{\"schema\":1,\"event\":\"endpoint\",\"label\":\"{label}\",\"timestamp_ns\":{},\"observation\":{{\"sequence\":{},\"flags\":{},\"dropped\":{},\"active\":{},\"registered\":{},\"unregistered\":{},\"progress\":{},\"trace_errors\":{},\"reset_generation\":{}}},\"stop\":{{\"version\":2,\"flags\":{},\"reset_generation\":{},\"last_sequence\":{},\"active_sequence\":{},\"events_dropped\":{},\"events_pending\":{},\"requests\":{:?},\"completed\":{:?},\"aborted\":{:?},\"trace_errors\":{},\"completed_cycles\":{}}}}}",
        timestamp,
        o.sequence,
        o.flags,
        o.dropped,
        o.active_intervals,
        o.registered,
        o.unregistered,
        o.progress,
        t::trace_errors(),
        b.reset_generation,
        stop.flags,
        stop.reset_generation,
        stop.last_sequence,
        stop.active_sequence,
        stop.events_dropped,
        stop.events_pending,
        stop.by_reason.map(|x| x.requests),
        stop.by_reason.map(|x| x.completed),
        stop.by_reason.map(|x| x.aborted),
        t::trace_errors(),
        b.minor_cycles + b.major_cycles
    );
}
fn sample(index: usize, elapsed: u128, operations: usize, checksum: u64, workload_checksum: u64) {
    let s = snapshot();
    let overload_peak = workloads::overload_peak();
    let (burst_allocation_overlap, burst_mutation_overlap) = workloads::burst_counts();
    let (channel_overlap, sweep_overlap) = workloads::overlap_counts();
    let b = s.baseline.baseline.baseline;
    let p = t::pacing::snapshot();
    let sweep = t::sweep::snapshot();
    let (sweep_objects, sweep_bytes, sweep_ns) = (sweep.objects, sweep.bytes, sweep.wall_ns);
    let (peak_committed, wasted_bytes) = t::footprint::snapshot();
    let peak_rss =
        t::peak_resident_bytes().unwrap_or_else(|| input_error("OS peak RSS unavailable"));
    output!(
        "{{\"schema\":1,\"event\":\"sample\",\"index\":{index},\"elapsed_ns\":{elapsed},\"operations\":{operations},\"checksum\":{checksum},\"workload_checksum\":{workload_checksum},\"channel_overlap\":{channel_overlap},\"sweep_overlap\":{sweep_overlap},\"burst_allocation_overlap\":{burst_allocation_overlap},\"burst_mutation_overlap\":{burst_mutation_overlap},\"overload_peak\":{overload_peak},\"peak_committed_bytes\":{peak_committed},\"peak_rss_bytes\":{peak_rss},\"wasted_bytes\":{wasted_bytes},\"sweep_objects\":{sweep_objects},\"sweep_bytes\":{sweep_bytes},\"sweep_ns\":{sweep_ns},\"timestamp_ns\":{},\"allocation_bytes\":{},\"committed_bytes\":{},\"reserved_bytes\":{},\"rss_bytes\":{},\"rss_valid\":{},\"live_bytes\":{},\"quarantine_bytes\":{},\"reclaimed_bytes\":{},\"copied_bytes\":{},\"promoted_bytes\":{},\"fragmentation_bytes\":{},\"barrier_ops\":{},\"gc_cpu_ns\":{},\"cpu_missing_cycles\":{},\"goal_bytes\":{},\"cycles\":{}}}",
        s.timestamp_ns,
        b.counters.allocation_bytes,
        b.heap.committed_bytes,
        b.heap.reserved_bytes,
        b.process_resident_bytes,
        b.resident_valid,
        s.baseline.memory.last_major_retained_bytes,
        s.baseline.memory.quarantined_bytes,
        s.baseline.measurements.reclaimed_bytes,
        s.baseline
            .survivors
            .survivor_bytes
            .saturating_add(s.baseline.survivors.tenured_bytes),
        b.counters.promoted_bytes,
        s.baseline.memory.fragmentation_bytes,
        b.counters.barrier_calls,
        p.gc_cpu_ns,
        p.cpu_missing_cycles,
        p.decision.goal_bytes,
        b.major_cycles + b.minor_cycles
    );
    t::flush_observations();
}

fn input_error(message: &str) -> ! {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "gc_acceptance: {message}");
    std::process::exit(2);
}

struct Observer {
    draining: std::sync::Arc<std::sync::atomic::AtomicBool>,
    drainer: std::thread::JoinHandle<std::io::Result<(u64, Option<u64>)>>,
}

impl Observer {
    fn start() -> Self {
        // Only the V4 drainer consumes observations; without it the runtime sink
        // keeps flushing even when a spool path is configured.
        let v4 = Setting::GcTraceVersion.unicode().as_deref() == Ok("4");
        t::acceptance_external_observation_consumer(
            v4 && std::env::var_os("GC_ACCEPTANCE_EVENT_SPOOL").is_some(),
        );
        let draining = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(v4));
        let drain_flag = draining.clone();
        let drainer = std::thread::Builder::new()
            .name("gc-observation-consumer".into())
            .spawn(move || transport::drain(drain_flag))
            .unwrap_or_else(|error| {
                input_error(&format!("cannot start observation consumer: {error}"))
            });
        Self { draining, drainer }
    }

    fn finish(self) {
        self.draining
            .store(false, std::sync::atomic::Ordering::Release);
        let (flushes, observer_cpu_ns) = self
            .drainer
            .join()
            .unwrap_or_else(|_| input_error("observation consumer failed"))
            .unwrap_or_else(|error| input_error(&format!("observation spool: {error}")));
        t::acceptance_external_observation_consumer(false);
        progress!(
            "observer flushes={flushes} cpu_ns={observer_cpu_ns:?} event_capacity={} event_size={} stop_capacity={} stop_size={}",
            t::observations::transport_capacity(),
            std::mem::size_of::<t::observations::Event>(),
            t::stops::transport_capacity(),
            std::mem::size_of::<t::stops::StopEventV2>()
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn willow_user_main() {
    let args: Vec<_> = std::env::args_os()
        .map(|value| {
            value
                .into_string()
                .unwrap_or_else(|_| input_error("arguments must be UTF-8"))
        })
        .collect();
    let workers = Setting::Workers.unicode().unwrap_or_else(|_| "1".into());
    let work = std::env::var("GC_ACCEPTANCE_OPERATIONS").unwrap_or_else(|_| "1024".into());
    let parsed = input::parse(&args, &workers, &work).unwrap_or_else(|error| input_error(error));
    let input::Plan {
        payload,
        count,
        allocations,
        operations,
    } = parsed.plan().unwrap_or_else(|error| input_error(error));
    let input::Input {
        shape,
        roots: roots_count,
        warmup,
        cycles,
        workers,
        work,
        ..
    } = parsed;
    let overload_payload = if shape == "overload" {
        input::overload_payload(std::env::var_os("GC_ACCEPTANCE_OVERLOAD_PAYLOAD").as_deref())
            .unwrap_or_else(|error| input_error(error))
    } else {
        128
    };
    let id_offset = if shape == "overload" { 1016 } else { 128 };
    let roots = vec![Cell::new(std::ptr::null_mut()); roots_count];
    // SAFETY: The standalone driver exclusively controls this heap between workloads; no
    // mutator or borrowed payload crosses reset.
    unsafe { gc::willow_gc_init() };
    endpoint("before");
    let observer = Observer::start();
    {
        let _registration = gc::MutatorRegistration::new();
        for root in &roots {
            // SAFETY: The initialized cell provides a stable writable slot through the
            // matching pop.
            unsafe { gc::willow_push_root(root.as_ptr()) };
        }
        // Each fixed root owns an independent chain. Root count and heap bytes
        // vary independently. No unrooted raw pointer survives an allocation.
        let fanout = if shape == "overload" {
            63
        } else if shape == "fanout" {
            8
        } else if shape == "cyclic" {
            2
        } else {
            1
        };
        for i in 0..count {
            let slot = i % roots_count;
            let node = gc::willow_alloc_typed(payload as i64, (1 << fanout) - 1);
            for edge in 0..fanout {
                let child = if shape == "cyclic" && edge == 1 {
                    node
                } else {
                    roots[(slot + edge) % roots_count].get()
                };
                // SAFETY: The destination describes this reference update. Any asserted
                // header belongs to its live GC payload.
                unsafe { gc::willow_gc_write_barrier(node, std::ptr::null_mut(), child, 1) };
                // SAFETY: pointer-aligned, initialized allocation and mask above.
                unsafe {
                    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves
                    // the accessed words.
                    *node.cast::<*mut u8>().add(edge) = child;
                }
            }
            // SAFETY: The fixture allocates these fields in word-aligned GC storage at whole-word
            // offsets.
            unsafe {
                *node.add(id_offset).cast::<u64>() = i as u64;
            }
            roots[slot].set(node);
            gc::willow_gc_safepoint();
            if i % 64 == 0 {
                t::flush_observations();
            }
        }
        // Establish the retained-heap pacing baseline before allocation traffic;
        // otherwise the initial default goal can hide Assist demand entirely.
        gc::willow_gc_collect();
        // Repeated collection verifies retained payloads using deterministic data,
        // not unstable heap addresses. Allocation traffic is short-lived.
        for cycle in 0..warmup + cycles {
            let start = Instant::now();
            let workload_checksum = match shape {
                "tasks" | "cancellation" | "pingpong" | "fanin" | "producer_consumer" => {
                    workloads::tasks(shape, work, workers)
                }
                "young" | "ffi_pins" | "catalog" => workloads::managed(shape, work),
                "fragmented" => workloads::fragmented(work),
                "workers" => workloads::parallel(work, workers),
                "overload" => workloads::overload(work, workers, overload_payload),
                "young_overlap" => workloads::overlap(work, workers, true),
                "sweep_overlap" => workloads::overlap(work, workers, false),
                _ => 0,
            };
            progress!("workload cycle={cycle} checksum={workload_checksum}");
            if shape == "burst" {
                workloads::burst(&roots, allocations);
            } else {
                for i in 0..allocations {
                    let size = if shape == "fragmented" {
                        4096 + (i % 7) * 1024
                    } else {
                        128
                    };
                    std::hint::black_box(gc::willow_alloc(size as i64));
                    gc::willow_gc_safepoint();
                    if i % 64 == 0 {
                        t::flush_observations();
                    }
                }
            }
            if let Ok(fault) = std::env::var("GC_ACCEPTANCE_FAULT") {
                gc::willow_gc_collect();
                if let Err(error) = gc::acceptance_inject(&fault) {
                    input_error(&format!("{error}: {fault}"));
                }
            }
            gc::willow_gc_collect();
            let mut checksum = 0u64;
            let mut visited = 0;
            let cursor = Cell::new(std::ptr::null_mut());
            // SAFETY: The initialized cell provides a stable writable slot through the
            // matching pop.
            unsafe { gc::willow_push_root(cursor.as_ptr()) };
            for root in &roots {
                cursor.set(root.get());
                while !cursor.get().is_null() {
                    let node = cursor.get();
                    // The cursor is rooted across bounded verification polls.
                    // SAFETY: The GC allocator word-aligns this payload and the fixture reserves
                    // the accessed words.
                    unsafe {
                        // SAFETY: The fixture allocates these fields in word-aligned GC storage at
                        // whole-word offsets.
                        checksum = checksum.wrapping_add(*node.add(id_offset).cast::<u64>());
                        let child = *node.cast::<*mut u8>();
                        for edge in 1..fanout {
                            let target = *node.cast::<*mut u8>().add(edge);
                            if shape == "cyclic" {
                                assert_eq!(target, node);
                            } else {
                                // SAFETY: The fixture allocates these fields in word-aligned GC
                                // storage at whole-word offsets.
                                let id = *node.add(id_offset).cast::<u64>() as usize;
                                let residue = (id % roots_count + edge) % roots_count;
                                if id <= residue {
                                    assert!(target.is_null());
                                } else {
                                    assert_eq!(
                                        // SAFETY: The fixture allocates these fields in word-aligned
                                        // GC storage at whole-word offsets.
                                        *target.add(id_offset).cast::<u64>() as usize,
                                        id - 1 - (id - 1 - residue) % roots_count
                                    );
                                }
                            }
                        }
                        cursor.set(child);
                    }
                    visited += 1;
                    assert!(visited <= count, "corrupt/cyclic chain");
                    if visited % 64 == 0 {
                        gc::willow_gc_safepoint();
                    }
                }
            }
            // SAFETY: The removed shadow-stack entries belong to this operation and their
            // slot storage is still live.
            unsafe { gc::willow_pop_roots(1) };
            assert_eq!(visited, count);
            assert_eq!(checksum, (count as u64).wrapping_mul(count as u64 - 1) / 2);
            let elapsed = start.elapsed().as_nanos();
            sample(cycle, elapsed, operations, checksum, workload_checksum);
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { gc::willow_pop_roots(roots_count as i32) };
        gc::willow_gc_collect();
        gc::willow_gc_safepoint();
    }
    observer.finish();
    endpoint("after");
}
#[unsafe(no_mangle)]
pub extern "C" fn __willow_static_init() {}
