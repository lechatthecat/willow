# Willow environment configuration

`willow_abi::environment::Setting` is the exhaustive catalogue and sole process
environment reader for compiler, runtime and build configuration. `settings`
supplies numeric parsers; diagnostic owners retain their lazy caches. Build
scripts compile the same catalogue. Application `std::env` access and private
test process protocols are not configuration.

Values are sampled when the owning operation initializes, not necessarily at
startup. Use fresh child processes for experiments. Paths preserve OS strings,
including non-Unicode values. Relative paths use the consumer's working directory.
Unset and empty are distinct unless stated. No catalogue scan, hash table, or
eager snapshot runs on a hot path.

## Tuning

Defaults, numeric ranges, invalid-value policies and sampling points for these
settings are specified in [TUNING.md](TUNING.md).

| Setting | Purpose |
| --- | --- |
| `WILLOW_WORKERS` | Scheduler workers and compiler worker configuration. Independent compiler queries use at most 8 workers, bounded further by ready work; `1` selects serial query evaluation. Query worker configuration is sampled on first use |
| `WILLOW_BLOCKING_THREADS` | Maximum threads per blocking pool |
| `WILLOW_BLOCKING_QUEUE` | Blocking pool queue limit |
| `WILLOW_TASK_STACK_BYTES` | Native task stack reservation, including main and spawn |
| `WILLOW_TASK_BUDGET` | Cooperative poll budget |
| `WILLOW_TIME_QUANTUM_MS` | Preemption time quantum |
| `WILLOW_GC_REMARK_MAX_SLOTS` | Remark slot budget |
| `WILLOW_GC_REMARK_MAX_BYTES` | Remark byte budget |
| `WILLOW_GC_REMARK_MAX_WORK_NS` | Remark work budget |
| `WILLOW_GC_SATB_BUFFER_ENTRIES` | SATB buffer capacity |
| `WILLOW_GC_MARK_THREADS` | Background marker threads; zero disables |
| `WILLOW_GC_HANDSHAKE_TIMEOUT_SECS` | Wedged-mutator timeout; zero disables |
| `WILLOW_GC_MEMORY_LIMIT` | Hard managed reservation cap |
| `WILLOW_GC_MEMORY_LIMIT_BYTES` | Soft managed/native/RSS pressure target |
| `WILLOW_GC_NURSERY_BYTES` | Explicit nursery size |
| `WILLOW_GC_CONCURRENT_MARK` | Concurrent marking switch |
| `WILLOW_GC_ASSIST` | Mutator assistance switch |
| `WILLOW_GC_PACER` | GC pacing switch |
| `WILLOW_PANIC_SNAPSHOT_REUSE` | Panic snapshot reuse |
| `WILLOW_PANIC_EFFECTS` | Panic effect optimization |
| `WILLOW_QUERY_CACHE` | Persistent compiler cache with automatic admission by default; `0` disables, `1` explicitly selects incremental reuse |
| `WILLOW_CODEGEN_CACHE` | Per-function machine-code reuse for builds; `0` disables |
| `WILLOW_CODEGEN_CACHE_DIR` | Machine-code cache storage root |
| `WILLOW_COMPILER_OWNER` | Resident compiler daemon; `0` disables |
| `WILLOW_DAEMON_IDLE_SECONDS` | Daemon idle timeout (default 30 minutes) |
| `WILLOW_DAEMON_MEMORY_MB` | Shared daemon resident memory target in MiB (default 1024) |
| `WILLOW_VERIFICATION_TIMEOUT_MS` | Solver time budget |
| `WILLOW_VERIFICATION_RLIMIT` | Solver resource budget |

The hard cap and soft target are independent: setting both applies both. GC log
output, profiling, structured tracing and measurement observe different work;
disabling one must not silently disable the others.

## Compiler diagnostics

Cached independently on first use, once per process. Unset disables these
options. Presence includes empty and `0`. Unicode presence excludes malformed
Unicode; OS presence accepts it.

| Setting | Value and behavior |
| --- | --- |
| `WILLOW_DEBUG_ERRORS` | Exactly `1`: print the debug error chain when a CLI command fails; sampled at that terminal error |
| `WILLOW_LIR_LOG` | Unicode presence: lowered IR diagnostics |
| `WILLOW_VERIFY_DEBUG` | Unicode presence: Cranelift verifier failure details |
| `WILLOW_PANIC_DEPTH_LOAD_LOG` | OS presence: generated panic-depth loads |
| `WILLOW_PANIC_EFFECTS_LOG` | OS presence: panic-effect analysis decisions |
| `WILLOW_QUERY_STATS` | Exactly `1`: compiler session operation counts |
| `WILLOW_QUERY_LOG` | `1` or `text`: textual query events; `json`: structured incremental events; `both`: both formats. Other values, empty, unset and non-Unicode disable it |
| `WILLOW_QUERY_CACHE_STATS` | Exactly `1`: persistent-cache reports and verification-phase timing |
| `WILLOW_INCREMENTAL_VERIFY` | Exactly `1`: verify incremental reuse |
| `WILLOW_KEEP_OBJECT` | Present and not exactly `0`: retain generated object |
| `WILLOW_UNIT_MEMORY_LOG` | Present and not exactly `0`: unit memory report |
| `WILLOW_RETAIN_PROFILE` | Exactly `1`: retained-payload report, unit-test builds only |

`WILLOW_QUERY_TRACE` has merged into `WILLOW_QUERY_LOG=json`. For the old
combination of text and JSON, use `WILLOW_QUERY_LOG=both`. The old variable is
ignored. Existing `WILLOW_QUERY_LOG=1` behavior is unchanged.

## Runtime diagnostics

Cached on first use per runtime unless noted. Unset disables presence and `1`
switches. Barrier counting and publication verification share the cached
barrier/stress sources with their other consumers. Stress modes are parsed once
into a fixed-size membership mask: duplicate and unknown tokens retain no state,
and allocation/scheduler checks take constant time regardless of token count.

| Setting | Value and behavior |
| --- | --- |
| `WILLOW_GC_LOG` | Presence: collection/pacing summaries (some legacy summaries require Unicode presence) |
| `WILLOW_GC_PROFILE` | Presence: collection profiles; exactly `1` additionally enables detailed marker/collector measurements |
| `WILLOW_GC_MEASURE` | Exactly `1`: observation measurements, also enabled by trace version 4 |
| `WILLOW_GC_TRACE` | Nonempty OS path: structured trace destination; consumed once when opening the sink, no retained path copy |
| `WILLOW_GC_TRACE_VERSION` | Exactly `2`, `3`, `4`: stop, milestone, observation extensions; any other value selects version 1 |
| `WILLOW_GC_TRACE_CAPACITY` | Observation history: 1–524288, default 4096; malformed/zero/out-of-range/non-Unicode values are reported invalid |
| `WILLOW_GC_STOP_TRACE_CAPACITY` | Stop history: 1–16384, default 64; same invalid policy, sampled when history initializes |
| `WILLOW_GC_STRESS` | Comma-separated, trimmed modes: `all`, `alloc`, `await`, `minor`, `relocate`, `scheduler`; empty tokens ignored, unknown tokens do not match; unset/non-Unicode means no modes |
| `WILLOW_GC_VERIFY_NO_PIN` | Present, nonempty and not exactly `0`: reject pinning during verification |
| `WILLOW_GC_VERIFY_REGIONS` | Unicode presence: region verification |
| `WILLOW_GC_VERIFY_BARRIER` | OS presence: barrier counters; consumers retain Unicode/exactly-`1` verification distinctions |
| `WILLOW_GC_VERIFY_PUBLICATION` | OS presence: publication verifier, also enabled by the listed stress modes |
| `WILLOW_GC_PUBLICATION_STATS` | Exactly `1`: publication/GC summary at main completion |
| `WILLOW_SCHED_TRACE` | OS presence: scheduler trace |
| `WILLOW_TASK_TRACE` | OS presence: task trace |
| `WILLOW_GC_NOTIFY` | Exactly `1`: notification-wait prototype; only test or `gc-notification-prototype` builds |

## Paths, tools and build inputs

Read on demand at existing owner initialization, without a global cache.

| Setting | Value and behavior |
| --- | --- |
| `WILLOW_HOME` | Package cache base; empty/unset falls back to `$HOME/.willow` (Windows prefers USERPROFILE) |
| `WILLOW_REBUILD_RUNTIME` | Exactly `1` opts source-built Willow into rebuilding the runtime with Cargo; other/unset/non-Unicode values disable rebuilding. Packaged builds and explicit runtime paths never rebuild |
| `WILLOW_RUNTIME_LIB` | Explicit runtime library path; unset uses toolchain discovery, CLI `--runtime-lib` overrides |
| `WILLOW_CARGO_HOME` | Cargo home passed to Rust bridge builds; unset uses normal bridge build environment |
| `WILLOW_QUERY_CACHE_DIR` | Persistent cache directory; unset uses project `target/willow-query-cache` |
| `WILLOW_Z3` | Solver executable; unset uses `z3` |
| `WILLOW_VERIFICATION_DIR` | Solver artifacts; unset uses `target/willow-verification` |
| `WILLOW_BUILD_COMMIT` | Build-time override: 40 or 64 ASCII hex characters, otherwise `unknown`; unset tries repository HEAD |
| `WILLOW_TEST_LIR_BLOCK_ORDER` | Regression hook: `reverse` or `index` selects alternate block emission order; other/unset/non-Unicode keeps graph order |

`WILLOW_RUNTIME_STAMP`, `WILLOW_BUILD_TARGET`, `WILLOW_COMPILER_SCHEMA_HASH` and `WILLOW_STDLIB_SCHEMA_HASH` are Cargo-generated
compile-time outputs, not user inputs. The compiler consumes these stamps and
the validated build commit. Runtime environment changes cannot alter them.

## Retired inputs and test protocols

`WILLOW_LIR_BACKEND` and `WILLOW_LIR_REQUIRE` are inert: there is one backend.
`WILLOW_DATA_RACE_CHECK` is inert: Send/Sync checks are mandatory. Active test
setup no longer pretends these switches enable behavior. Retirement regression
tests deliberately still set them to prove they cannot bypass checks.

Child-process dispatch keys in test modules are private test protocols, not
runtime tuning. Their readers remain next to the tests that consume them;
production callers cannot select these modes. Benchmark inputs and reported
metric labels likewise are not compiler/runtime options. The source policy test
prevents direct configuration reads from returning to production sources.
Catalogue matrices exercise every name with unset, unique, empty and malformed
OS values; policy matrices cover the interpreted domains.
