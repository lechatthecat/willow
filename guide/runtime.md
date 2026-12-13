# Runtime and Rust interop

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Runtime and Rust interop](runtime.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

How built programs find and configure the Willow runtime, and how Willow calls
Rust code. Language rules are in the [language reference](language.md).

## Runtime instances

Generated Willow programs use the process-default runtime. Embedding hosts have
no public API to create, select, drive or destroy additional runtimes. This is
a host-integration limit, not a restriction on the number of Willow tasks; see
[embedding](../crates/willow_runtime/EMBEDDING.md).

## Native task stacks

Native task stacks default to 8 MiB on Linux, macOS and Windows. Set
`WILLOW_TASK_STACK_BYTES` before running a built program to raise the budget for
main and spawned tasks without rebuilding, for example
`WILLOW_TASK_STACK_BYTES=67108864 ./program` on Linux/macOS or
`$env:WILLOW_TASK_STACK_BYTES="67108864"` before `./program.exe` in PowerShell.
Values must be decimal bytes from 1 MiB (1048576) to 1 GiB (1073741824);
invalid values fail at startup. Larger stacks reserve more virtual memory per
active stack and may retain more resident memory, including in the bounded idle
stack cache. See [native stack budgets](../crates/willow_runtime/NATIVE_STACKS.md)
and the [runnable example](../example/task_stack_size.wi).

For compiler and runtime settings, see the [configuration reference](../crates/willow_abi/ENVIRONMENT.md).

## Runtime installation

Source builds (`cargo build` or `cargo build --release`) also run plain Willow
programs without Cargo, rustc, or rustup. Keep the resulting runtime archive
(`libwillow_runtime.a`, or `willow_runtime.lib` on Windows) beside the `willow`
binary. Both Willow debug and release modes use that same archive, regardless
of `CARGO_TARGET_DIR` at invocation time. Relocated distributions can instead
keep `bin/willow` beside `lib/<runtime>`. An explicit `--runtime-lib` or
`WILLOW_RUNTIME_LIB` takes precedence. Missing or mismatched archives produce a
diagnostic; rebuild the compiler and runtime together to refresh the pair.

Runtime developers can explicitly request a source rebuild with
`WILLOW_REBUILD_RUNTIME=1` (source builds only, ignored with an explicit runtime
path). This uses the original compiler workspace and its Rust toolchain, the
Willow program's debug/release mode, and `CARGO_TARGET_DIR` when set. Ordinary
runs never rebuild the runtime. `willow doctor` reports the archive's path,
origin, compatibility, and whether Cargo is required. Rust interop still uses
Cargo and Willow's build toolchain, explicitly selected independently of the
compiler repository's `rust-toolchain.toml`. `RUSTUP_TOOLCHAIN` or explicit Rust
tool paths can override this selection; the chosen Rust toolchain must be
compatible with the runtime archive.

## Rust interop

Put Rust code in `src/native.rs` and write `import native;` in Willow. Public
functions and structs become the interface, and inherent methods become Willow
methods: `pub fn add(a: i64, b: i64) -> i64 { a + b }` is called as
`native::add(20, 22)`. List Cargo crates under `[rust-dependencies]`. Bind an
owned resource with `use resource = native::Resource::new();` to close it when
the scope exits, including on errors and cancellation. See the
[native module example](../example/rust_modules).

Willow generates the ABI wrappers but doesn't analyze Rust function bodies.
Synchronous Rust calls made from tasks run on a bounded blocking pool, so the
worker keeps running other tasks while one waits. Inside `no_wait`,
`no_suspend` or a lock body, a Rust call needs a reviewed
`#[willow::assume(no_block)]` attribute. See the
[parallel example](../example/rust_blocking_pool) and the
[execution policy](../protocol/ai_toolchain/RUST_BRIDGE.md#synchronous-foreign-execution-paths).

- <a id="boundary-types"></a>**Boundary types:** scalars, strings, supported arrays, records, opaque handles, and Option/Result built from them. Classes, closures and raw pointers can't cross. See the [record mapping](../example/rust_record_bridge/README.md).
- <a id="async-calls-willow-task-awaits-rust-future"></a>**Rust futures:** Willow can wait for a Rust `Future` that is `Send + 'static` and owns its inputs. Rust can't call back into Willow. See the [async example](../example/rust_async_pull) and [interop directions](../protocol/ai_toolchain/RUST_BRIDGE.md#remaining-interop-directions).
- <a id="where-the-guarantees-stop"></a>**Assumptions:** `#[willow::assume(no_block)]` and `no_io` are the developer's claims about Rust code, including its conversions and destructors. Each needs a current review fingerprint. See [bounded calls](../protocol/ai_toolchain/RUST_BRIDGE.md#bounded-synchronous-calls-from-tasks) and [reviewed assumptions](../protocol/ai_toolchain/RUST_BRIDGE.md#reviewed-effect-assumptions).
