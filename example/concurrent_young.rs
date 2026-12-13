//! Standalone research workload. No generated Willow program enables this arena.
#![no_main]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier as Rendezvous, Mutex};
use std::time::Instant;
use willow_abi::sync::recover_lock;
use willow_runtime::concurrent_young::{Barrier, Heap, Value};
use willow_runtime::gc_telemetry::{peak_resident_bytes, workers::thread_cpu_ns};

#[unsafe(no_mangle)]
pub extern "C" fn __willow_static_init() {}

enum Engine {
    Direct(Vec<Mutex<Vec<Value>>>),
    Research(Box<Heap>),
}
impl Engine {
    fn load(&self, id: usize, field: usize) -> Value {
        match self {
            Self::Direct(objects) => recover_lock(objects[id].lock())[field],
            Self::Research(heap) => heap.load(id, field),
        }
    }
    fn store(&self, id: usize, field: usize, value: Value) {
        match self {
            Self::Direct(objects) => recover_lock(objects[id].lock())[field] = value,
            Self::Research(heap) => heap.store(id, field, value),
        }
    }
    fn cas(&self, id: usize, expected: Value, next: Value) -> bool {
        match self {
            Self::Direct(objects) => {
                let mut object = recover_lock(objects[id].lock());
                if object[0] != expected {
                    return false;
                }
                object[0] = next;
                true
            }
            Self::Research(heap) => heap.compare_exchange(id, 0, expected, next).is_ok(),
        }
    }
    fn increment(&self, id: usize) {
        loop {
            let Value::Scalar(value) = self.load(id, 0) else {
                panic!("counter")
            };
            if self.cas(id, Value::Scalar(value), Value::Scalar(value + 1)) {
                break;
            }
        }
    }
}
fn percentile(values: &[u64], p: usize) -> u64 {
    values[(values.len() - 1) * p / 100]
}
#[unsafe(no_mangle)]
pub extern "C" fn willow_user_main() {
    let args: Vec<_> = std::env::args().collect();
    assert_eq!(args.len(), 6, "mode objects requests workers fields");
    let mode = &args[1];
    let objects: usize = args[2].parse().expect("objects");
    let requests: usize = args[3].parse().expect("requests");
    let workers: usize = args[4].parse().expect("workers");
    let fields: usize = args[5].parse().expect("fields");
    assert!(objects > 0 && requests > 0 && workers > 0 && fields >= 2);
    let all_started = Instant::now();
    let engine = match mode.as_str() {
        "direct" => Engine::Direct(
            (0..objects)
                .map(|_| Mutex::new(vec![Value::Scalar(0); fields]))
                .collect(),
        ),
        "brooks" | "side" | "brooks-stable" | "side-stable" => {
            Engine::Research(Box::new(Heap::new(
                if mode.starts_with("brooks") {
                    Barrier::Brooks
                } else {
                    Barrier::SideTable
                },
                objects,
                fields,
                objects * fields * size_of::<Value>() * 2 + 1024 * objects + 4096,
            )))
        }
        _ => panic!("unknown research mode"),
    };
    for id in 0..objects {
        engine.store(id, 1, Value::Reference((id + 1) % objects));
    }
    let done = AtomicBool::new(false);
    let start = Rendezvous::new(workers + 1);
    let started = Instant::now();
    let (mut latencies, checksum, rounds, gc_cpu_ns, mutator_cpu_ns) =
        std::thread::scope(|scope| {
            let collector = scope.spawn(|| {
                start.wait();
                let mut rounds = 0;
                let cpu_start = thread_cpu_ns();
                if let Engine::Research(heap) = &engine
                    && !mode.ends_with("-stable")
                {
                    // At least one full pass, then continue until all requests complete.
                    loop {
                        heap.begin_mark();
                        for id in 0..objects {
                            heap.evacuate(id, true);
                            heap.reclaim(id);
                        }
                        heap.finish_mark();
                        rounds += 1;
                        if done.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
                (rounds, cpu_start.zip(thread_cpu_ns()).map(|(a, b)| b - a))
            });
            let handles: Vec<_> = (0..workers)
                .map(|worker| {
                    let engine = &engine;
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        let cpu_start = thread_cpu_ns();
                        let mut latencies = Vec::with_capacity(requests);
                        let mut checksum = 0u64;
                        for request in 0..requests {
                            let begin = Instant::now();
                            let mut id = (request + worker) % objects;
                            for _ in 0..64 {
                                let Value::Reference(next) = engine.load(id, 1) else {
                                    panic!("edge")
                                };
                                id = next;
                                checksum = checksum.wrapping_add(id as u64);
                            }
                            engine.increment(id);
                            latencies.push(begin.elapsed().as_nanos() as u64);
                        }
                        (
                            latencies,
                            checksum,
                            cpu_start.zip(thread_cpu_ns()).map(|(a, b)| b - a),
                        )
                    })
                })
                .collect();
            let mut latencies = Vec::with_capacity(workers * requests);
            let mut checksum = 0;
            let mut mutator_cpu_ns = Some(0u64);
            for handle in handles {
                let (values, sum, cpu_ns) = handle.join().expect("request worker");
                mutator_cpu_ns = mutator_cpu_ns.zip(cpu_ns).map(|(a, b)| a + b);
                latencies.extend(values);
                checksum += sum;
            }
            done.store(true, Ordering::Release);
            let (rounds, gc_cpu_ns) = collector.join().expect("collector");
            (latencies, checksum, rounds, gc_cpu_ns, mutator_cpu_ns)
        });
    let elapsed_ns = started.elapsed().as_nanos() as u64;
    let total: u64 = (0..objects)
        .map(|id| {
            let Value::Scalar(value) = engine.load(id, 0) else {
                panic!("counter")
            };
            value
        })
        .sum();
    assert_eq!(total, (workers * requests) as u64);
    latencies.sort_unstable();
    let stats = if let Engine::Research(heap) = &engine {
        let s = heap.statistics();
        if !mode.ends_with("-stable") {
            assert!(s.moved > 0, "collector did not relocate");
        }
        serde_json::json!({ "loads": s.loads, "cas": s.cas, "cas_failures": s.cas_failures,
            "moved": s.moved, "busy": s.busy, "budget_failures": s.budget_failures, "retired_failures": s.retired_failures,
            "copied_values": s.copied_values, "traced_values": s.traced_values, "root_visits": s.root_visits,
            "payload_bytes": s.payload_bytes, "peak_payload_bytes": s.peak_payload_bytes,
            "metadata_bytes": s.metadata_bytes, "move_ns": s.move_ns,
            "max_retired_ns": s.max_retired_ns, "peak_pinned_bytes": s.peak_pinned_bytes,
            "longest_pin_ns": s.longest_pin_ns })
    } else {
        serde_json::json!({"payload_bytes": objects * fields * size_of::<Value>(),
        "peak_payload_bytes": objects * fields * size_of::<Value>(),
        "metadata_bytes": objects * size_of::<Mutex<Vec<Value>>>() })
    };
    println!(
        "{}",
        serde_json::json!({ "schema": 1, "gc_cpu_ns": gc_cpu_ns, "mutator_cpu_ns": mutator_cpu_ns,
        "peak_rss_bytes": peak_resident_bytes(), "mode": mode, "objects": objects,
        "fields": fields, "workers": workers, "requests": requests * workers,
        "elapsed_ns": elapsed_ns, "end_to_end_ns": all_started.elapsed().as_nanos() as u64,
        "throughput": (requests * workers) as f64 * 1e9 / elapsed_ns as f64,
        "p50_ns": percentile(&latencies, 50), "p99_ns": percentile(&latencies, 99),
        "max_ns": latencies.last(), "checksum": checksum, "rounds": rounds, "stats": stats })
    );
}
