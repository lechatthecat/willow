# Benchmarks

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Runtime and Rust interop](runtime.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

<a id="runtime-performance-strengths-and-gaps"></a>

Measured on 2026-12-13 (commit `c34d136b`): Ryzen 7 7800X3D, Linux, release
builds, Go 1.27.0, OpenJDK 26.0.2, 8 workers, median of 5 runs. Some cases time
the whole process, so their Java numbers include JVM startup. Willow builds use
`--overflow-checks=false`, since Go and Java don't check overflow either.

A targeted remeasurement on 2026-12-12, after bounded checked-recursion
expansion, used the same CPU and OS, 8 workers, and whole-process medians of
7 runs after one warm-up. `kernel.perf_event_paranoid` was 1 before and after
measurement. Default checked release Fibonacci now takes about 1.7x as long
as unchecked, compared with 3.9x on the implementation baseline measured
in the same session:

| Case | Unchecked (ms) | Checked (ms) | Checked / unchecked |
|---|---:|---:|---:|
| fibonacci (40) | 181.2 | 306.7 | 1.69x |
| fibonacci (35) | 17.3 | 29.4 | 1.70x |
| closure_call | 52.7 | 109.3 | 2.07x |
| virtual_dispatch | 57.7 | 114.2 | 1.98x |

Checked arithmetic retains recoverable overflow panics and source locations.
Ordinary release builds can now inline bounded scalar recursion while keeping
its overflow guards. Debug builds and `--debug-info` retain faulting source
call frames. The closure and virtual-dispatch results above are fresh
measurements; this recursion optimization does not change those bodies.

The broader comparison below is the 2026-12-13 measurement.

| Case | Work | Willow (ms) | Go (ms) | Java (ms) | vs Go | vs Java |
|---|---|---:|---:|---:|---|---|
| idle_spawn | 100,000 parked tasks | 51.0 | 115.8 | 85.7 | Willow 2.27x | Willow 1.68x |
| wake_fanout | 100,000 tasks, one send each | 59.1 | 13.6 | 176.4 | Go 4.34x | Willow 2.99x |
| yield_switch | 100,000 tasks × 100 yields | 323.0 | 1,441.1 | 573.1 | Willow 4.46x | Willow 1.77x |
| ping_pong | 1,000,000 channel round trips | 455.1 | 173.4 | 794.4 | Go 2.62x | Willow 1.75x |
| gc_scheduler | 10,000 tasks × 100 alloc/yield rounds | 57.0 | 133.9 | 142.0 | Willow 2.35x | Willow 2.49x |
| channel_select_fan_in | 1,000,000 select receives | 628.4 | 233.3 | 546.9 | Go 2.69x | Java 1.15x |
| spawn_join_tree | 111,110 spawn + join | 32.4 | 16.2 | 99.3 | Go 2.00x | Willow 3.06x |
| server_sim_c1000 | 1,000 connections × 1,000 requests | 202.9 | 79.1 | 337.5 | Go 2.57x | Willow 1.66x |
| general_pow | 20,480,000 `pow` calls | 579.1 | 601.9 | 201.7 | Willow 1.04x | Java 2.87x |
| leibniz_reduced | 100,000,001 terms | 108.3 | 98.4 | 263.2 | Go 1.10x | Willow 2.43x |
| fibonacci | naive fib(40) | 178.7 | 386.4 | 229.1 | Willow 2.16x | Willow 1.28x |
| array_sum | append + sum 5,000,000 i64 | 53.2 | 53.4 | 88.1 | Willow 1.00x | Willow 1.65x |
| linked_list | build + traverse 1,000,000 nodes | 35.6 | 29.9 | 46.1 | Go 1.19x | Willow 1.30x |
| array_read_sum_only | index-read 5,000,000 values | 3.3 | 2.2 | 4.9 | Go 1.55x | Willow 1.47x |
| array_write_only | index-write 5,000,000 values | 5.0 | 3.2 | 7.2 | Go 1.53x | Willow 1.45x |
| object_churn | 10,000,000 short-lived objects | 97.9 | 55.1 | 72.1 | Go 1.78x | Java 1.36x |
| map_lookup_insert | 1,000,000 inserts + 2,000,000 gets | 93.8 | 86.4 | 204.4 | Go 1.09x | Willow 2.18x |
| virtual_dispatch | 20,000,000 interface calls | 55.9 | 40.0 | 58.1 | Go 1.40x | Willow 1.04x |
| closure_call | 20,480,000 closure calls | 51.0 | 25.8 | 16.7 | Go 1.98x | Java 3.05x |
| string_build | 2,000,000 built strings | 68.4 | 80.3 | 87.2 | Willow 1.17x | Willow 1.27x |

100,000 parked tasks use 708 bytes of memory each in Willow (Go 2,738, Java
1,348). See the [benchmark harness](../benches/go_vs_willow/README.md) to run the
cases yourself.
