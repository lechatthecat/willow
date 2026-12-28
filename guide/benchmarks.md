# Benchmarks

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Runtime and Rust interop](runtime.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

<a id="runtime-performance-strengths-and-gaps"></a>

Measured on 2026-12-28 (commit `16cb8b4e`): Ryzen 7 7800X3D, Linux, release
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

The broader comparison below is the 2026-12-28 measurement.

| Case | Work | Willow (ms) | Go (ms) | Java (ms) | vs Go | vs Java |
|---|---|---:|---:|---:|---|---|
| idle_spawn | 100,000 parked tasks | 112.4 | 124.9 | 97.4 | Willow 1.11x | Java 1.15x |
| wake_fanout | 100,000 tasks, one send each | 37.4 | 14.4 | 183.6 | Go 2.60x | Willow 4.91x |
| yield_switch | 100,000 tasks × 100 yields | 412.4 | 1,523.2 | 555.2 | Willow 3.69x | Willow 1.35x |
| ping_pong | 1,000,000 channel round trips | 411.7 | 169.0 | 808.9 | Go 2.44x | Willow 1.96x |
| gc_scheduler | 10,000 tasks × 100 alloc/yield rounds | 57.0 | 136.4 | 140.9 | Willow 2.39x | Willow 2.47x |
| channel_select_fan_in | 1,000,000 select receives | 616.2 | 234.4 | 519.4 | Go 2.63x | Java 1.19x |
| spawn_join_tree | 111,110 spawn + join | 30.1 | 16.4 | 98.6 | Go 1.84x | Willow 3.27x |
| server_sim_c1000 | 1,000 connections × 1,000 requests | 138.5 | 80.4 | 327.3 | Go 1.72x | Willow 2.36x |
| general_pow | 20,480,000 `pow` calls | 600.1 | 612.8 | 205.1 | Willow 1.02x | Java 2.93x |
| leibniz_reduced | 100,000,001 terms | 99.2 | 102.4 | 269.2 | Willow 1.03x | Willow 2.71x |
| fibonacci | naive fib(40) | 181.5 | 390.0 | 232.3 | Willow 2.15x | Willow 1.28x |
| array_sum | append + sum 5,000,000 i64 | 47.8 | 56.4 | 97.0 | Willow 1.18x | Willow 2.03x |
| linked_list | build + traverse 1,000,000 nodes | 47.0 | 26.1 | 53.2 | Go 1.80x | Willow 1.13x |
| array_read_sum_only | index-read 5,000,000 values | 1.4 | 2.2 | 5.0 | Willow 1.56x | Willow 3.58x |
| array_write_only | index-write 5,000,000 values | 2.6 | 3.2 | 7.3 | Willow 1.24x | Willow 2.85x |
| object_churn | 10,000,000 short-lived objects | 45.2 | 55.5 | 60.3 | Willow 1.23x | Willow 1.34x |
| map_lookup_insert | 1,000,000 inserts + 2,000,000 gets | 88.0 | 87.6 | 223.8 | Go 1.00x | Willow 2.54x |
| virtual_dispatch | 20,000,000 interface calls | 33.9 | 41.6 | 59.6 | Willow 1.23x | Willow 1.76x |
| closure_call | 20,480,000 closure calls | 19.6 | 26.1 | 16.9 | Willow 1.33x | Java 1.16x |
| string_build | 2,000,000 built strings | 64.7 | 81.1 | 80.7 | Willow 1.25x | Willow 1.25x |

100,000 parked tasks use 1,391 bytes of memory each in Willow (Go 2,743, Java
1,322). See the [benchmark harness](../benches/go_vs_willow/README.md) to run the
cases yourself.
