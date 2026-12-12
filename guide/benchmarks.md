# Benchmarks

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

<a id="runtime-performance-strengths-and-gaps"></a>

Measured on 2026-11-28 (commit `e0e602a7`): Ryzen 7 7800X3D, Linux, release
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

The broader comparison below remains the 2026-11-28 measurement.

| Case | Work | Willow (ms) | Go (ms) | Java (ms) | vs Go | vs Java |
|---|---|---:|---:|---:|---|---|
| idle_spawn | 100,000 parked tasks | 59.0 | 121.4 | 84.3 | Willow 2.06x | Willow 1.43x |
| wake_fanout | 100,000 tasks, one send each | 71.6 | 13.0 | 179.5 | Go 5.49x | Willow 2.51x |
| yield_switch | 100,000 tasks × 100 yields | 343.6 | 1,417.7 | 548.9 | Willow 4.13x | Willow 1.60x |
| ping_pong | 1,000,000 channel round trips | 721.1 | 166.4 | 778.0 | Go 4.33x | Willow 1.08x |
| gc_scheduler | 10,000 tasks × 100 alloc/yield rounds | 63.0 | 133.7 | 140.0 | Willow 2.12x | Willow 2.22x |
| channel_select_fan_in | 1,000,000 select receives | 881.4 | 231.7 | 535.9 | Go 3.80x | Java 1.64x |
| spawn_join_tree | 111,110 spawn + join | 33.6 | 16.0 | 99.2 | Go 2.10x | Willow 2.95x |
| server_sim_c1000 | 1,000 connections × 1,000 requests | 205.4 | 79.9 | 323.8 | Go 2.57x | Willow 1.58x |
| general_pow | 20,480,000 `pow` calls | 582.3 | 603.6 | 199.5 | Willow 1.04x | Java 2.92x |
| leibniz_reduced | 100,000,001 terms | 108.6 | 99.4 | 263.8 | Go 1.09x | Willow 2.43x |
| fibonacci | naive fib(40) | 173.1 | 386.9 | 230.6 | Willow 2.23x | Willow 1.33x |
| array_sum | append + sum 5,000,000 i64 | 60.6 | 52.9 | 88.7 | Go 1.15x | Willow 1.46x |
| linked_list | build + traverse 1,000,000 nodes | 32.3 | 25.9 | 47.1 | Go 1.24x | Willow 1.46x |
| array_read_sum_only | index-read 5,000,000 values | 4.1 | 2.2 | 5.0 | Go 1.91x | Willow 1.21x |
| array_write_only | index-write 5,000,000 values | 4.9 | 3.2 | 7.3 | Go 1.55x | Willow 1.48x |
| object_churn | 10,000,000 short-lived objects | 69.8 | 56.4 | 71.2 | Go 1.24x | Willow 1.02x |
| map_lookup_insert | 1,000,000 inserts + 2,000,000 gets | 89.4 | 84.3 | 201.3 | Go 1.06x | Willow 2.25x |
| virtual_dispatch | 20,000,000 interface calls | 65.6 | 40.4 | 58.4 | Go 1.62x | Java 1.12x |
| closure_call | 20,480,000 closure calls | 52.6 | 25.9 | 16.7 | Go 2.03x | Java 3.15x |
| string_build | 2,000,000 built strings | 61.2 | 80.3 | 85.2 | Willow 1.31x | Willow 1.39x |

100,000 parked tasks use 757 bytes of memory each in Willow (Go 2,743, Java
1,348). See the [benchmark harness](../benches/go_vs_willow/README.md) to run the
cases yourself.
