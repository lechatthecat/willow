# Language reference

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

Names resolve to declarations; calls use the resolved signature; access to shared
storage follows its permissions; and task boundaries add ownership and effect
checks. These rules apply to user code and standard-library functions alike.
Operation-specific types, formatting and failure behavior are documented in the
[standard library](../std/README.md).

<a id="standard-function-modules-and-user-modules"></a>

## Names, modules and function values

A module path names a declaration in that module. A fully qualified standard
path, an imported module name and an imported alias identify the same function,
with the same signature and effects. For example, `std::env::arg(0)`,
`env::arg(0)` after `import std::env;`, and `args::arg(0)` after
`import std::env as args;` call the same function. Item imports bind the
function directly: `import std::env::arg;` permits `arg(0)`.

The prelude makes `print`, `println` and the function modules `text`, `time`,
`env`, `fs`, `path`, `net` and `parallel` available without an import. Explicit
bindings take precedence over prelude names. Importing a user module named
`env`, including an item import such as `import env::level;`, selects that
user module for the short path `env::...` in that file. Use `std::env::arg`
or an alias of `std::env` to name the standard function unambiguously.
Imports are local to each source file; they do not grant access to private
members. The `std` root is reserved for the standard library.

A module function with a concrete signature can be stored, passed and called
as a value. Resolving a name does not invoke the function: its effects occur when
it is called, whether directly or through a value.

```willow
import std::text as letters;
import std::env::arg as argument;

fn apply(f: fn(i64) -> String, value: i64) -> String { f(value) }

fn main() {
    let scalar = std::text::from_scalar;
    println(scalar(65));                 // A
    println(apply(letters::from_scalar, 66)); // B
    println(argument(-1).is_none());     // true
    println(std::env::arg(-1).is_none()); // true
}
```

Type arguments and callable signatures must be determined by the declaration
and its use (E1001). In particular, variable-arity output functions accept many
argument types, so their name alone does not specify a concrete callback type.
Use a typed lambda such as `|value: i64| println(value)` for that callback.
This is a signature requirement, not a restriction on standard module paths.
See [standard function values](../example/std_function_values.wi) and
[user modules with standard names](../example/std_named_module/main.wi).

<a id="basics"></a>

## Calls, construction and results

A call supplies arguments matching the callable's parameter types, reference
modes and arity (E0201/E1702). This applies to named functions, methods and
function values. A type name identifies a type, not a callable: construct a
class instance with `new User(args...)` or `new model::Box<i64>(...)`.
Enum variants, factory functions and other callable declarations use ordinary
call syntax. Resolution determines which declaration a name denotes, so a
function or local callable named `User` is still called as `User(...)`.

Every completing path of a value-returning callable must provide its result
(E0205). A function, method or block lambda returns its final expression when
it has no trailing semicolon; each branch of a final `if` / `else` or `match`
can supply that value. A semicolon discards a value. Use `return value;` to
return early, including from inside a loop. Loop and `defer` bodies are
statement contexts, so their expression statements need `;`. A loop that may
run zero times cannot supply a required result. A path that never completes
owes no result. Deferred cleanup runs on scope exit and cannot transfer control
out of the enclosing callable.

```willow
class User { pub score: i64; }

fn score(user: User) -> i64 {
    match user.score { 0 => 10, n => n }
}

fn main() {
    let user = new User(2);
    println(score(user));
    println(2.0); // 2.0
}
```

The executable entry point has a process-exit convention: reaching the end of
`fn main() -> Result<void, E>` means successful exit, like `return Ok();`.
This convention belongs to the entry point; a function named `main` in an
imported module owes its caller a result like any other function.

## Classes and methods

Every instance method declares bare `self` as its first parameter. This applies
to class methods, interface declarations and default bodies, overrides and
generic classes. Omitting it is an error (E0550), even when the body does not
use the receiver. Calls supply the receiver before the dot, not as an argument.

```willow
interface Value { fn get(self) -> i64; }
class Counter implements Value {
    pub value: i64;
    pub fn get(self) -> i64 { self.value }
    pub fn add(self, amount: i64) { self.value += amount; }
    pub static fn zero() -> Counter { new Counter(0) }
}
fn main() {
    let counter = Counter::zero();
    counter.add(3);
    println(counter.get());
}
```

For a class method without a receiver, write `static fn` and omit `self`.
Using `self` in a static method's parameters or body is an error. Interfaces
declare instance methods; static interface members are unsupported. The
explicit receiver is also required on constructors: `init(self, ...)`.

## Reference arguments and storage permissions

The parameter signature determines the callee's access. An `&mut T` parameter
requires `&mut place`; an `&T` parameter accepts `&place` or `&mut place` and
reborrows it read-only. A plain argument cannot satisfy a reference parameter.
Forwarding a reference obeys the same rule. Reference operands must be
addressable places (E1704), and a mutable reference to a local binding requires
`let mut` (E0301). A stronger call-site marker cannot grant write access to an
`&T` parameter. These rules also apply at construction, foreign-call and task
boundaries.

Callable signatures retain reference modes: `fn(&i64) -> i64` and
`fn(&mut i64)` are distinct types. Lambdas can declare `|x: &mut i64|`,
and inferred lambda parameters retain the expected callable mode. See the
[runnable reference-call example](../example/explicit_reference_calls.wi).

Rebinding a local and mutating the storage it refers to are distinct operations.
`let mut` permits rebinding; it does not grant write access to read-only shared
storage. Conversely, writing an element of a writable local array does not
require rebinding the local.

## Array arguments and mutation

Arrays share their storage when passed to a function. A value parameter
`values: Array<T>` and a read-only reference parameter `values: &Array<T>`
permit reading, but cannot modify the array or its aliases. This permission
follows the storage through aliases, including fixed arrays and generic
instantiations. A writing function declares `&mut Array<T>`:

```willow
import std::collections::Array;

fn update(values: &mut Array<i64>) { values[0] = 9; }
fn first(values: Array<i64>) -> i64 { return values[0]; }

fn main() {
    let mut values = [1];
    println(first(values));
    update(&mut values);
    println(values[0]); // 9
}
```

The checker follows array aliases through local bindings, branches, loops,
containers and closures. Copying an argument into `let mut alias` does not
grant write access. Mutable-reference forwarding and mutating methods such as
`push`, `pop`, `fill`, `insert`, `remove`, `swap` and `sort` require write access.
Read-only access includes indexing, iteration, `len`, search, comparison,
formatting, `slice`, `concat` and `freeze`. Scalar-element copies from `slice`
and `concat` have independent writable storage. Shallow copies of reference
elements retain read-only access to those elements. Likewise, `[values]` and
`Array::with_len(1, values)` allocate writable outer storage: replacing its
slots is allowed, while mutation through a contained read-only array is rejected.

The analysis is conservative: a binding that can receive a read-only array
stays read-only in that body. Unknown object methods and passing a container
that holds such an array to an arbitrary function require writable access;
the checker does not infer a read-only contract for those operations. Storing
a read-only argument in external object or static fields is rejected. Use an
explicit mutable-reference parameter when these operations are needed.
An `@sending` value parameter instead receives exclusive ownership: its caller
must relinquish every alias, so it can mutate the transferred array. The
permission follows exclusive ownership of the storage.

See the runnable [array argument example](../example/array_argument_access.wi).

## Tasks

An ordinary call `f(args)` runs in the current task and returns its result.
It can wait without a special function declaration or call-site keyword.
`spawn f(args)` evaluates the callable, receiver and arguments once, in order,
then starts a separate task and returns `Task<T>`. Task capture and loan checks
apply at that boundary. Inside a `local { ... }` executor, `spawn` returns
lexical `LocalTask<T>` handles instead: it keeps execution and cleanup on one worker, allowing
non-`Send` captures without exposing them to other workers. See
[local executors](../std/README.md#local-tasks).

```willow
fn square(x: i64) -> i64 { x * x }

fn main() {
    let a = spawn square(3); // runs alongside main
    let b = square(4);       // returns in this task
    spawn square(5);         // detached on purpose
    println(a.join() + b);   // 25
    let (c, d) = join(spawn square(6), spawn square(7));
    println(c + d);          // 85
}
```

`t.join()` waits for one task; `join(a, b, ...)` evaluates all task operands
before waiting and returns their results in order. `t.join_result()` reports
cancellation as a result. Join and channel operations can also be selected with
`select`. `async fn`, call-site `async` and `await` are rejected with migration
diagnostics; there is no compatibility mode.

Task results should be observed or explicitly detached (W0802). The statement
`spawn f(args);` expresses deliberate detachment. Binding a spawned task to a
local that is never read instead warns because its result may have been lost.
See the [task example](../example/spawn_await.wi) and the
[same-task call example](../example/same_task_await.wi).

`willow debug file.wi` builds native debug information and starts GDB (or LLDB
on macOS), stopped at the first statement of `main`. `willow run file.wi --debug`
runs a debug build directly. Both accept program arguments after `--`; use `run`
for project directories or release builds.

## Diagnostics report rule violations

A diagnostic code identifies the failed rule, while its message, labels, notes
and fixes identify the particular operation. E0350 means a name did not resolve
in its scope, whether it was written as a local name, member or module path.
E0201 covers incompatible supplied types, signatures and argument counts;
E1001 means the context cannot determine the required type or signature.
Changing a call's spelling does not bypass these checks.

The [diagnostic reference](../DIAGNOSTICS.md) lists all active rules and maps
removed codes to their replacements. Codes are not compiler phases: for
example, E0052 can describe either lexical overflow or a contextual literal
range error. Tools should use structured diagnostics and their evidence rather
than infer a phase or a particular fix from the numeric prefix. See
[diagnostics in the semantic CLI](semantic-cli.md#read-diagnostics).

## Display and numeric operations

Display requires a supported conversion (E1402); numeric operations require
compatible operand types (E0201/E0202). Integers are not implicitly converted
to floating point. Individual APIs define their rounding and failure behavior.

`print` and `println` are ordinary functions from `std::io`, available without
an import. They can be imported, aliased, shadowed or called as
`std::io::println("x =", x)`. Both accept zero or more displayable values,
separated by one ASCII space. `println` adds one newline (`println()` writes a
blank line); `print()` writes nothing. Scalars keep their existing formatting;
collections and records with a `to_string()` method returning `String` use that
method. Each call writes its output as one unit across concurrent tasks.
Printing scalars never panics, so it adds no panic path to the caller.

`f64` values print with a decimal point when integral: `2.0`, `0.0`, `-0.0`.
This applies to output, `.to_string()`, `format` and array display. Values
outside `1e-6 <= abs(x) < 1e21` use scientific notation (`1e30`), and finite
values round-trip exactly. Integers print as `2`. JSON numbers keep
their source spelling, so parsing and writing `2` yields `2`. See the
[language example](../example/concise_surface.wi) and
[float display example](../example/f64_integral_display.wi).

## Floating-point transcendental functions

The `f64` transcendental functions are `sin`, `cos`, `tan`, `asin`, `acos`,
`atan`, `atan2`, `exp`, `ln`, `log2`, `log10`, `sinh`, `cosh`, and `tanh`.
Each takes one `f64` and returns `f64`, except `f64::atan2(y, x)`, which takes
two `f64` arguments in that order. Integers are not implicitly converted.
Angles are in radians; `ln` is the natural logarithm.

These functions call the target's C math library directly: libm on Linux and
macOS arm64, and the CRT on Windows. Returned bits match that
library for the same inputs and floating-point environment. Accuracy and
rounding are those of the target library; Willow promises neither correctly
rounded results nor bitwise agreement between different platforms or library
versions. NaN payloads and signs are library-dependent. Constant arguments
also call the runtime: the compiler does not fold these functions using the
build host's math library. They have no allocate, panic, or block effects.

All functions propagate NaN. Domain errors return NaN, including `sin`, `cos`
and `tan` of either infinity, `asin`/`acos` outside [-1, 1], and logarithms of
negative values. `ln`, `log2` and `log10` of either signed zero return negative
infinity; of positive infinity, positive infinity. `exp(-Infinity)` is positive
zero; `exp(+Infinity)` and positive overflow return positive infinity.
`sinh` preserves the sign of infinity, `cosh` returns positive infinity for
either infinity, and `tanh(±Infinity)` returns ±1. `atan(±Infinity)` returns
±π/2, rounded by the library.

`sin`, `tan`, `asin`, `atan`, `sinh` and `tanh` preserve signed zero.
`cos`, `cosh` and `exp` return 1 for either zero; `acos(±0)` returns π/2.
`atan2(±0, positive x)` returns ±0 and `atan2(±0, negative x)` returns ±π,
including positive/negative zero for x. Finite y with positive infinite x
returns zero with y's sign; negative infinite x gives π with y's sign.
Infinite y with finite x gives ±π/2; when both are infinite, x's sign selects
π/4 or 3π/4 and y supplies the sign. Results at underflow and overflow follow
the same target library. See the checked [example](../example/math_transcendental.wi).

## Integer overflow checks

Integer arithmetic is checked in debug and release builds. Turn the checks off
with `--overflow-checks=false`:

```sh
willow run example/integer_overflow.wi --release
willow run example/integer_overflow.wi --release --overflow-checks=false
```

`build`, `run` and `debug` accept `--overflow-checks=true|false` or
`--overflow-checks true|false`; the last value wins. In the library API, set
`options.target.overflow_checks: Option<bool>`, where `None` means checked.

The setting covers `+`, `-`, `*`, `**`, unary `-`, `+=`, `-=` and `*=` on every
integer width, and shift amounts outside the type's bit width, in every
compiled module. A failed check raises a recoverable `integer overflow` panic
with the source location and runs `defer`. `wrapping_*` and `checked_*`
methods, division, remainder and array bounds keep their own behavior. See the
[example](../example/integer_overflow.wi).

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
