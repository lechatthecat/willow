# Willow Examples

This directory holds user-facing examples: small programs that show how to use
a language feature, a standard-library API, a module or package layout, or a
Rust bridge. It is split into two groups.

- Root `*.wi` files and project directories are intended to compile and run as the current compiler grows.
- `future/**/*.wi` files are intentionally ambitious examples for planned language features. They may not compile yet.

Compiler and runtime regression programs (code-generation, GC, effect-analysis,
module-resolution and semantic-query reproductions) live in
[`tests/regressions/`](../tests/regressions/README.md) instead. Both directories
form one runnable catalog: the example audit runs every entry file in either of
them and checks its output.

Future examples should start with:

```text
// status: future
```

That marker lets tests keep them in the example catalog without treating them as runnable programs.

Interactive or intentionally non-terminating examples should contain:

```text
// test: manual
```

Manual examples remain runnable, but the automated example catalog does not execute them.
The CI example audit also runs `willow check` on every official source (or its
containing project), including manual and future examples. Success is required
by default. `check-expectations.json` records the exact error-code sets for
intentional diagnostic examples and standalone library modules without `main`.
It also names the application entry point that checks each package-library example.
An unexpected error, missing expected error, or stale expectation fails the gate.
The full audit runs in CI; focused checks can select individual integration tests.

## Deferred cleanup

`defer` registers cleanup for the enclosing lexical scope. Registered actions
run once, in reverse registration order (LIFO), when that scope exits through
fallthrough, `return`, `?` propagation, `break`, or `continue`. A loop-body defer
runs at the end of each iteration.

For `defer f(x)`, the arguments are evaluated **at registration time**; a method
call also evaluates its receiver then. The call itself runs at scope exit.
For `defer { f(x); }`, the block runs **at scope exit**, so it reads the value
of `x` then:

```willow
fn show(value: i64) { println(value); }

fn main() {
    let mut x = 1;
    defer show(x);     // Saves 1 now.
    defer { show(x); } // Reads 2 at exit; runs first because defers are LIFO.
    x = 2;
}
```

This prints `2`, then `1`. The runnable
[`defer_cleanup.wi`](defer_cleanup.wi) includes this contrast.
Saving a receiver or argument does not deep-copy a referenced object; later
mutations to that object's fields remain visible to the deferred call.

Registered defers also run during **panic unwinding and task cancellation**.
An inline deferred block or match can call `recover()` to consume a panic;
execution resumes after the lexical scope that owns the defers. A helper
function called by a defer cannot recover its caller's panic, and cancellation
is not a panic that `recover()` can clear. An unrecovered panic reports the
failure and exits the program with status 101 after cleanup. Normal cleanup
may wait, but language waits while a panic remains unrecovered are rejected.
After `recover()` consumes the panic, ordinary waiting is allowed again.
See [`async_defer.wi`](async_defer.wi),
[`defer_panic_termination.wi`](defer_panic_termination.wi), and
[`panic_recover_service.wi`](panic_recover_service.wi).

## Contracts across modules

`willow run example/verified_heap_frames.wi` demonstrates inferred ownership
frames, aliases and field loop invariants. `willow run
example/verified_lock_invariants.wi` demonstrates scalar invariants on individual
and group locks, including early return. The [design note](verified_heap_and_locks.md)
explains the supported subset and the cases that fail closed.

`willow run example/modular_verification/main.wi` proves and runs a caller of an
imported `@verified` function. Its `requires` clause is a caller obligation;
its `ensures` clause supplies the caller's result guarantee. Contracts can call
`@effects(pure)` helpers, including imported helpers. Helper safety and runtime contracts
remain proof obligations. Recursive call graphs are currently UNKNOWN; recursion
is never accepted without a termination proof. Runtime guards remain enabled.

`willow verify-edit --schema v4 --base <revision> --protected-base <revision>`
reports changed proof dependencies across module boundaries. Unknown proofs or
unsupported comparisons exit with code 3.

## Constructors and partially built objects

Inside `init`, a field may be read only after it is assigned on every path
(E0842), and `self` may be used for anything else (calling a method on it,
`super.method(...)`, passing, binding, matching or capturing it) only after
every field is assigned and `super.init(...)` has run (E0842). A lambda or
`defer` body is checked where it is created, since it can only run later.
`super.init(...)` must be a top-level statement of the constructor and run on
every path that returns (E0848). It does not have to come first: own fields
may be assigned before it. They must be, when the base constructor (or one of
its bases) lets `self` escape, for example by calling an overridable method,
because that method may read the subclass fields. See
`constructor_self_use.wi`.

## Calls and spawning

`f()` runs in the current task, including any waits inside the call.
`spawn f()` starts a separate task and returns `Task<T>`.
`t.join()` waits for one task; `join(a, b)` evaluates both operands before
waiting and returns their results as a tuple. No `async` or `await` keyword is
needed or supported. See [same_task_await.wi](same_task_await.wi).

```willow
let n = depth(10);
let (sum, name) = join(spawn total([10, 20]), spawn label(7));
```

## Shared operations and callable parameters

A by-value parameter gives read-only access to ordinary mutable storage.
Invoking a function value and operating on a synchronized handle do not replace
that handle. Pass them directly to named helpers:

```willow
pub fn apply(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); }
fn worker(jobs: Channel<i64>, stats: Mutex<i64>) {
    let job = jobs.recv();
    lock stats as mut total { total = total + job; }
}
```

`spawn worker(jobs, stats)` uses the same rule. `RwLock` guard operations and
atomic operations also accept shared handles. Guarded writes still require the
appropriate lock mode, and sending or storing a borrowed mutable object is
checked independently. Ordinary class fields, arrays, maps and sets still need
`&mut` for writes through parameters. A callback that writes captured storage
also needs a mutable callable parameter and an explicit `&mut` argument;
read-only callback parameters accept readers and immutable captures.
See [locks.wi](locks.wi) and [function_values.wi](function_values.wi).

## Sharing mutable objects

For safe shared mutation, see [shared_object_safety.wi](shared_object_safety.wi):
share a mutex, transfer a channel payload, or join an exclusive local loan.
If a program receives E2402/E2408, follow the
[ownership migration guidance](../guide/concurrency.md#e2402-async-calls-capture-only-shareable-or-exclusively-lent-values).
The boundary-witness diagnostics do not change which programs are accepted.

## Synchronous helpers in tasks

A task can call an ordinary synchronous helper, including loops and recursion,
on GNU/Linux x86_64/aarch64, macOS aarch64, and Windows x86_64 MSVC.
Compiler-inserted safepoints let other tasks run while preserving the helper's
stack. See `parallel_tasks.wi`, `task_sync_preemption.wi`,
`task_sync_recursion.wi` (recursive helpers), and
`task_aware_imported_helper.wi`.

E0810 still rejects calls whose preemptibility cannot be proven (for example,
unresolved callbacks or foreign functions without a preemption contract).
Targets without native sync-stack support also reject synchronous loops and
recursion from tasks; an explicit cooperative wait gives the compiler a suspension boundary.

## Optional values

`Option<T>` is Willow's only absence type. Construct it explicitly with
`Some(value)` or `None`, and inspect it with `match`, `is_some()`, `is_none()`,
`unwrap()`, or `expect(...)`:

```willow
let name: Option<String> = Some("willow");
match name {
    Some(value) => println(value),
    None => println("missing"),
}
```

The type spelling `T?` is retained as parser sugar and means exactly
`Option<T>`; repeated suffixes preserve nesting, so `T??` means
`Option<Option<T>>`. Willow does not implicitly wrap a `T` as `Some(T)`.
See `option_absence.wi`, `gc_linked_list.wi`, and `option_linked_chain.wi`.

[lock_coupling.wi](lock_coupling.wi) traverses a linked list with `lock walk`:
the next node is acquired before the previous node is released. A contested
handover fails with a recoverable panic; it never parks while retaining the
previous node. Each iteration has a fresh protected-value scope.

## Interface bounds on type parameters

[generic_bounds.wi](generic_bounds.wi) writes `fn max<T: Comparable<T>>` and
calls `compare_to` on `T`. `max`, `sort` and `SortedList<T>` run over `i64`,
`String` and a user class. Each call's type argument must implement the bound;
builtin scalars and `String` meet the prelude's `Comparable<T>` and `Display`.
Methods of `SortedList<T>` use the class's bounded `T`.
[generic_interface_alternatives.wi](generic_interface_alternatives.wi) shows
the two other forms: an interface-typed parameter and a function parameter.

## Method type parameters

[generic_methods.wi](generic_methods.wi) declares methods with their own type
parameters: `Box<T>::map<U>`, a bounded `where U: Display` method, a static
`of<U>` and an inherited method with its own type parameters. Type arguments are inferred or written
(`b.map<f64>(...)`). An interface whose method declares its own type
parameters is used only as a bound (`fn total<M: Mapper>(m: M)`); its default
with method type parameters runs on each class that implements it.

## `if let`, `while let` and match guards

[if_let_guards.wi](if_let_guards.wi) matches a single pattern without a full
`match`:

```willow
if let Some(port) = config { println(port); } else { println("no port"); }
while let Some(top) = stack.pop() { total = total + top; }
```

The pattern's bindings exist only inside the first block. `else if let` and
`else if` chain as usual. `while let` evaluates its scrutinee again before every
iteration and stops at the first value that does not match; `break` and
`continue` work as in `while`.

A `match` arm may add a guard, `P if cond => ...`. The guard runs after `P`
binds and sees its bindings. When the guard is false, the next arm is tried. A
guarded arm never makes a match exhaustive, so `match n { x if x > 0 => 1, 0 =>
2 }` is still error E1202; add an unguarded arm such as `_ => ...`. A guard must
be `bool` (E0201).

## Nested patterns and let chains

[nested_patterns.wi](nested_patterns.wi) nests patterns to any depth in
`match`, `if let`, `while let` and `let ... else`:

```willow
match r { Ok(Some(n)) => n, Ok(None) => 0, Err(_) => -1 }
if let (Some(a), Some(b)) = pair && a + b < limit { println(a + b); }
let Item::Plain(Some(shape)) = item else { continue; };
```

Inside a pattern the enum name may be omitted when the expected type is a known
enum that declares the variant (`Circle(r)` for a `Shape`). A let chain runs its
steps left to right and each step sees the earlier bindings; `||`, `?:` and
ranges next to a chain need parentheses. Exhaustiveness checks nested
payloads: a missing case is reported with a witness such as `Ok(Option::None)`
(E1202), and an arm that can never match warns (W1201). Payload literals may be
`bool` or integers; duplicate bindings in one pattern are E0351, a `let ... else`
whose else block falls through is E1212, and a refutable tuple `let` is E1213.

## Asynchronous filesystem operations

The unsuffixed `fs::read_to_string`, `fs::write_string`, `fs::exists`, and
`fs::remove_file` functions are synchronous compatibility APIs. They return
their result directly.

Use the blocking-pool variants so the scheduler worker is
free to run other Tasks:

```willow
let text = fs::read_to_string_async(path).join();
let written = fs::write_string_async(path, contents).join();
let present = fs::exists_async(path).join();
let removed = fs::remove_file_async(path).join();
```

See `file_io.wi` for synchronous and asynchronous forms in one program.

## Asynchronous TCP

`std::net` accepts numeric `IP:port` addresses, which keeps DNS resolution off
scheduler workers. `net::bind` creates a non-blocking `TcpListener`; readiness
operations return eagerly scheduled Tasks:

```willow
let listener = net::bind("127.0.0.1:0")?;
let address = net::local_addr(listener)?;
let accepting = net::accept_async(listener);
let client = (net::connect_async(address).join())?;
(net::write_async(client, "hello").join())?;
let server = accepting.join()?;
let text = (net::read_async(server, 4096).join())?;
```

`connect_async`, `accept_async`, `read_async`, and `write_async` park their Task
on epoll (Linux), kqueue (macOS), or WinSock readiness polling (Windows). Task
cancellation removes the operation's registration. See `tcp_echo.wi`.

## Cancellation and structured Tasks

`CancellationToken` fans one cancellation request out to attached Tasks. Child
tokens inherit cancellation from their parent, while cancellation never travels
from a child back to its parent:

```willow
let token = CancellationToken::new();
let first = token.attach(spawn work());
let second = token.attach(spawn work());
token.cancel();
```

`TaskScope` explicitly owns Tasks and nested scopes. `spawn` still starts a Task eagerly;
`add` adopts and returns the same Task rather than spawning another frame.
`finish` closes the scope to new Tasks and returns a Task that waits for every
owned child:

```willow
let scope = TaskScope::new();
let task = scope.add(spawn work());
match scope.finish().join() {
    Ok(done) => println("all children completed"),
    Err(Cancelled) => println("a child was cancelled"),
}
```

Call `scope.cancel()` before `finish()` to cancel all descendants. Task panic
still aborts the process; ordinary cancellation is observed through
`task.join_result()` or the `finish()` result. See `structured_tasks.wi`.

For a batch with automatic cleanup on callback failure or caller cancellation,
use `std::tasks::group`. [task_group_transfers.wi](task_group_transfers.wi)
registers twelve transfers and waits once, then checks balances 922 and 1078
and the conserved total 2000. The [task-group API](../std/README.md#task-groups)
describes its error, lifetime and waiting-effect rules.

For completion-order result collection, use `std::tasks::Results<T>::group`.
[completed_task_results.wi](completed_task_results.wi) sums 500 returned values
to 125250 and uses a channel to prove that a completed later task can be
collected while the first registered task remains unfinished.

## Bounded parallel mapping

`parallel::map` distributes immutable scalar input over the existing M:N
worker pool. It creates at most one chunk Task per active worker, writes output
at the original input index, and therefore preserves deterministic result
ordering:

```willow
let values: Array<i64> = [5, 1, 4, 2, 3];
let squared = parallel::map(values.freeze(), |value| value * value).join();
println(squared.join().to_string());
```

The v1 mapper is `fn(i64) -> i64` — a bare code address with no environment, so
the lambda passed here must not capture an enclosing local. A lambda that does
capture is a `closure` value instead; see `call_result_binding.wi`. Cancelling the returned Task cancels all chunk Tasks and exposes no
partial result. An unrecovered mapper panic follows the normal Task policy:
its defers run, then the process exits with status 101. See `parallel_map.wi`.

## Map type inference

`map_inference.wi` shows an unannotated local map whose first `insert(key, value)`
determines its key and value types. Later insertions must match those types.
Use an explicit `Map<K, V>` annotation for an empty map or when reading its
contents before an insertion provides type information.

`map_float_keys.wi` demonstrates `Map<f64, V>` key equality: both signed
zeros use the single canonical `+0.0` key. All other non-NaN numbers, including
infinities, retain their bits. NaN keys raise the recoverable runtime panic
`NaN cannot be used as a Map key` in `insert`, `get`, and `contains`.
`FrozenMap` uses the same rules. Ordinary floating-point arithmetic and `==`
keep IEEE semantics, and NaN remains valid as a map value. Map `to_string()`
sorts entries by rendered key text for deterministic output.

## Integer arithmetic

[`u8_scalar.wi`](u8_scalar.wi) uses unsigned eight-bit integers in functions,
classes, arrays, generics, Option/Result, closures and tasks. `u8` ranges from
0 through 255. Literals receive their expected integer type; out-of-range
literals and implicit mixing with `i64` are errors. Unannotated integer literals
remain `i64`.

- `byte.to_i64()` widens without losing information.
- `integer.wrapping_to_u8()` keeps the low eight bits (`-1` becomes 255).
- `integer.checked_to_u8()` returns `Option<u8>`; values below 0 or above 255
  produce `None` in either build mode.
- `+`, `-`, `*`, `**`, and unary `-` panic recoverably on overflow, and wrap
  modulo 256 with `--overflow-checks=false`. Division/remainder by zero always
  panic.
- Comparisons and `>>` are unsigned. Shift amounts have type `u8`: checked
  builds require 0 through 7; with checks off they mask to the low three bits.
  Left shifts discard high bits in every mode. `&`, `|`, `^`, and `!` operate on eight bits.
- `wrapping_add/sub/mul/neg` return `u8`; `checked_add/sub/mul/neg` return
  `Option<u8>`. Their behavior is independent of the build mode.

`u8` follows the same effect-contract rules as `i64`. Array elements retain
the existing storage-slot representation.

[Integer overflow](integer_overflow.wi) shows the `i64` overflow policy:

- Debug and release builds check `+`, `-`, `*`, `**` and
  prefix `-` on `i64`. On overflow they raise the recoverable panic
  ``integer overflow: `<op>` `` (for negation, ``integer overflow: negation of
  `i64::MIN` ``) at the operator's `file:line:col`. `defer` and `recover()`
  can catch it, as they can a division by zero.
- With `--overflow-checks=false` these operators are not checked: they wrap
  modulo 2^64 (two's complement).
- Division and remainder by zero, and `i64::MIN / -1` and `i64::MIN % -1`,
  panic in every build.
- Constant expressions fold only when the result fits. An overflowing constant
  expression follows the same rule at run time.

The explicit methods behave the same with checks on or off:

| Method | Result and semantics |
| --- | --- |
| `wrapping_add(other: i64)` | `i64` sum modulo 2^64. |
| `wrapping_sub(other: i64)` | `i64` difference modulo 2^64. |
| `wrapping_mul(other: i64)` | `i64` product modulo 2^64. |
| `wrapping_neg()` | `i64` negation modulo 2^64; `i64::MIN` stays `i64::MIN`. |
| `checked_add(other: i64)` | `Option<i64>`: `Some(sum)`, or `None` on overflow. |
| `checked_sub(other: i64)` | `Option<i64>`: `Some(difference)`, or `None` on overflow. |
| `checked_mul(other: i64)` | `Option<i64>`: `Some(product)`, or `None` on overflow. |
| `checked_neg()` | `Option<i64>`: `Some(-value)`, or `None` for `i64::MIN`. |

Code that relies on modular arithmetic, such as hashes or random-number
generators, should use the `wrapping_*` methods so that it does not panic in
debug builds.

[Bitwise operators](bitwise_operators.wi) shows `&`, `|`, `^`, `<<`, `>>`
and prefix `!` on `i64`, with the compound forms `&=`, `|=`, `^=`, `<<=` and
`>>=`:

- They accept only `i64` operands. On `bool`, use `&&`, `||` and `!=`.
  Prefix `!` is bitwise not on `i64` and logical not on `bool`; there is no
  `~` operator.
- Precedence follows Rust, from loosest to tightest: `||`, `&&`, comparisons,
  `|`, `^`, `&`, `<<`/`>>`, `+`/`-`, `*`/`/`/`%`, prefix `-`/`!`, `**`. All
  binary operators are left-associative except `**`. So `1 + 2 << 3` is 24 and
  `flags & READ != 0` compares the masked value.
- `>>` is an arithmetic shift: it copies the sign bit, so `-16 >> 2` is -4.
- A shift amount outside `0..64` raises the recoverable panic
  ``integer overflow: `<<` shift amount outside 0..64`` (or `` `>>` ``) in a
  debug build. A `--release` build uses the amount's low six bits. `<<` never
  checks for bits shifted out of the top, so `3 << 62` is a valid negative
  number.
- `<<` and `>>` are written without a space between the two characters.
  A generic type such as `Option<Option<i64>>` still closes normally.

## String assembly

`Array<String>.join(separator: String) -> String` assembles elements in order,
placing the separator only between elements. Empty arrays return `""`; singleton
arrays return their element's text. Empty elements are preserved, and an empty
separator concatenates directly. Unicode and embedded NUL bytes are preserved
without normalization. Other element types must first be converted to strings.
The array is unchanged and the result is an independent string. Size overflow
raises a recoverable panic.

The runtime makes two element passes, allocates one output string, and copies
exactly the output bytes: O(n + B) time for n elements and B output bytes,
O(B) output space and O(1) auxiliary space (excluding GC work). Accumulate pieces
with `push`, then call `join` once instead of repeatedly extending a string with
`+`. See [the runnable example](array_join.wi).

## String methods

`String.len()` returns an `i64` UTF-8 byte count in constant time, excluding
the trailing NUL: `"".len()` is 0, `"abc".len()` is 3, and `"日本語".len()`
is 9. It does not measure Unicode characters, grapheme clusters, or terminal
columns. See `string_metadata.wi` for byte lengths and substring boundaries.

[Byte access and tokenization](string_bytes.wi) uses
`s.byte_at(index: i64) -> i64` to read one unsigned UTF-8 byte (0–255).
Access is constant time with no allocation on success; negative or past-end
indices raise a recoverable panic, including every index into an empty string.
Offsets need not be Unicode character boundaries: `"é".byte_at(1) == 169`.
This is byte access, not Unicode scalar or grapheme indexing.

Byte literals such as `b'a'` have type `i64`. They accept one printable ASCII
character or `\n`, `\r`, `\t`, `\e`, `\0`, `\\`, `\'`, `\"`, and
`\xHH` (exactly two hexadecimal digits, allowing all 256 byte values).
Empty, multiple-character, raw non-ASCII, and unknown-escape literals are
compile errors. Use `for i in 0..s.len() { let byte = s.byte_at(i); ... }`
for O(n) traversal with O(1) extra space; bytes can be compared with literals,
used in arithmetic, or stored in existing `Array<i64>` values.

[String methods](string_methods.wi) demonstrates the remaining core API:

| Method | Result and semantics |
| --- | --- |
| `substring(start: i64, end: i64)` / `slice(start: i64, end: i64)` | New `String` containing the byte range `[start, end)`. Both positions must be UTF-8 boundaries, with `0 <= start <= end <= len()`. Invalid ranges raise a recoverable panic. |
| `find(needle: String)` | `Option<i64>`: `Some` byte offset of the first exact match, or `None` when absent. An empty needle returns `Some(0)`. |
| `contains(needle: String)` | `bool` indicating an exact substring match. An empty needle always matches. |
| `starts_with(prefix: String)` | `bool` indicating an exact prefix match. An empty prefix always matches. |
| `split(separator: String)` | `Array<String>` of non-overlapping literal matches; preserves leading, trailing, and adjacent empty fields. Empty separator splits at Unicode scalar boundaries, including leading/trailing empty fields: `"é".split("")` gives `["", "é", ""]`, and `"".split("")` gives `["", ""]`. |
| `trim()` | New `String` with Unicode whitespace removed from both ends. Interior whitespace is preserved. |
| `repeat(count: i64)` | New `String` repeated `count` times; zero produces `""`. Negative counts and size overflow raise recoverable panics. |
| `to_string()` | The original `String`, unchanged. |

Matching is case-sensitive and performs no Unicode normalization. Embedded NUL
bytes are ordinary string content. Slicing copies bytes and does not retain the
original allocation. `"日本語".find("本")` returns `Some(3)`, and
`"日本語".slice(3, 6)` returns `"本"`. Slicing at byte `1` panics because it
would split a UTF-8 character. `split` returns a normal mutable array; an explicit
`Array<String>` type annotation requires `import std::collections::Array;`.

`String.find` reports absence as `None`, like `Map.get` and `Array.index_of`;
no Willow API answers "not found" with a sentinel value such as `-1`. Use
`match`, `if let Some(index) = ...` or `.unwrap_or(...)` on its result, and
`contains` when only existence matters. See [string_find.wi](string_find.wi)
for a runnable example.

### Method naming

Every builtin and `std` method and function name is `snake_case`:
`to_string`, `is_some`, `wrapping_add`, `trim_start`, `read_to_string`.
Types are `PascalCase` and modules are lowercase. The former `toString`
spelling was retired without a transition period; calling it on a value that
has `to_string` is an error that names the replacement:

```text
error[E0201]: no method `toString` on type `i64`; it was renamed to `to_string`
```

A class that declares its own `toString` keeps it; the rule covers the names
Willow provides. See [method_naming.wi](method_naming.wi).

### Printing several values

`print("x =", 7, true)` writes `x = 7 true`; `println` also appends a newline.
Both accept zero or more mixed displayable values, with one ASCII space between
values. `println()` writes a blank line and `print()` writes nothing. Collections
and records with `to_string() -> String` use their existing display method.
Argument expressions run in order before the output is written as one unit, so
concurrent calls do not interleave within a line. Scalar arguments do not need
individual string conversions. See [print_and_println.wi](print_and_println.wi).

`eprintln` uses the same spacing and newline as `println` and writes to
standard error. [fresh_container_readers.wi](fresh_container_readers.wi)
prints a map on each stream. Its local functions omit the `Array` element
type, which the compiler infers from the calling function's string array.
The function has one concrete signature, so all calls must agree. Write
`Array<T>` explicitly when there is no concrete argument to infer from.

### Default floating-point display

`println(value)`, `value.to_string()`, `format("{}", value)`, and
`f64::to_string(value)` retain the fractional suffix for integral `f64` values
in fixed notation: `2.0`, `0.0`, and negative zero `-0.0`.
`f64::parse` round-trips these strings, preserving negative zero's sign.
Fractional values retain their round-tripping decimal representation;
`NaN`, `Infinity`, and `-Infinity` keep those spellings. Explicit precision
placeholders such as `{:.6f}` retain their requested decimal places.
Collections use the same default formatting for floating-point elements.
See [f64_integral_display.wi](f64_integral_display.wi) for all four entry points.

Significant digits use the shortest decimal that parses back to the same `f64`;
integral values in fixed notation also retain `.0`.
Magnitudes in `1e-6 <= |x| < 1e21` print in fixed notation (`0.000001`,
`100000000000000000000.0`); smaller or larger values switch to exponent form,
so `5.3622168208462125e-20`, `1e30`, `1e21`, and the smallest subnormal
`5e-324` stay compact. The exponent has no `+` sign: every printed finite
value is also a valid Willow `f64` literal and parses back with `f64::parse`
bit for bit. See [f64_exponent_display.wi](f64_exponent_display.wi).

## Rust regex bridge

`cargo run --bin willow -- run example/rust_regex` resolves the crates.io
`regex = "1"` dependency, builds the Rust static bridge, links it into Willow,
and prints `true`, `Err`, `true` on separate lines. The last two lines confirm
that an invalid pattern returns a nonempty error through `Result<bool, String>`.
The example uses `match` for both success and error handling.

This example requires Cargo, rustc, a native linker, and crates.io network access
on the first build. A populated Cargo registry cache permits an offline run:
`cargo run --bin willow -- run example/rust_regex --offline`.
For an offline focused audit, set `CARGO_NET_OFFLINE=true` (the actual regex
crate and its transitive dependencies must already be cached).
Missing tools or unavailable dependencies produce a failed audit with captured
compiler diagnostics; the audit does not skip this example. CI installs Rust and
runs the example audit on Linux, Windows, and macOS arm64, with
registry access required. The focused check is
`cargo test --test integration runtime::examples::test_rust_regex_project_example -- --exact --nocapture`.

We do not vendor regex or substitute a path crate here: exercising a real registry
dependency is the purpose of this example. Existing `rust_value_bridge` and
`tests/fixtures/rust_bridge/path` cover bridge behavior with offline path crates;
they do not establish that regex resolves from crates.io.

## Monotonic time

`monotonic_clock.wi` measures elapsed nanoseconds across a sleep using
`std::time::now_ns`. After `import std::time;`, `time::now_ns() -> i64` returns
nonnegative nanoseconds from a process-local epoch shared by every thread and
task; it also works in synchronous code. Subtract an earlier reading from a
later one to measure elapsed time. The value is not Unix, calendar or CPU time,
so do not compare it across processes or store it as a timestamp. Successive
readings can be equal, wall-clock adjustments do not move the epoch, and
readings saturate at `i64::MAX` instead of wrapping. Subtract timestamps rather
than adding a budget to one, since that addition can overflow.

### Integer parsing

`i64_parse.wi` demonstrates `i64::parse(String) -> Result<i64, ParseIntError>`.
It accepts ASCII decimal digits with an optional leading `+` or `-`, including
leading zeros and the full signed 64-bit range. Empty input, whitespace (including
leading/trailing whitespace), separators, radix prefixes, non-ASCII digits and
overflow return `ParseIntError::Invalid(String)`. Trim input explicitly if desired.
The error string describes the failure; callers should match the variant rather
than depend on its exact wording.

## Integer widths and Unicode scalars

[board_coordinates.wi](board_coordinates.wi) uses `std::chars` to construct
board squares with checked character offsets and radix digits. It demonstrates
scalar conversion, invalid-coordinate handling, and inclusive character intervals
in match guards. Run it with `willow run example/board_coordinates.wi`.

[scalar_widths.wi](scalar_widths.wi) uses `i8`, `i16`, `i32`, `u16`, `u32`,
`u64`, and `char`, alongside `u8`, `i64`, and `f64`. This extension retains
`f64` as the floating-point type; it does not introduce `f32`.

Integer literals use their expected type, otherwise `i64`. Decimal and radix
literals support the complete `u64` range when that type is expected. Types
never widen implicitly. `value.to_i32()` (and other integer destinations)
is available when every source value fits; `checked_to_i32()` returns an
`Option`, and `wrapping_to_i32()` keeps the low destination bits. These
conversions share one implementation across widths. Ordinary arithmetic
panics on overflow and wraps with `--overflow-checks=false`; `wrapping_*` and
`checked_*` methods keep their behavior either way. Division by zero and signed
minimum divided or reduced modulo `-1` always panic.

Character literals contain one Unicode scalar, for example `'猫'`, `'🌲'`,
`'\n'`, or `'\u{10ffff}'`. Surrogates are invalid. Characters support
comparison and display; arithmetic requires an explicit integer conversion.
`number.checked_to_char()` validates a code point and `character.to_u32()`
returns it. `text.parse_char()` accepts exactly one scalar. For integers,
`text.parse_u16()` and the corresponding width methods return `Option`;
parsing consumes the whole decimal string and rejects whitespace and overflow.
`to_string()` emits decimal integers or UTF-8 characters.

Arrays, including fixed arrays and generic instantiations, store integer and
character elements at their native widths (char uses four bytes). Array
operations share the same implementation for every width. Other element types
retain their storage representation. Rust bridges preserve each scalar type,
with checked Unicode conversion through a `u32` wire representation for char.

## Primitive type names and identifiers

[primitive_type_names.wi](primitive_type_names.wi) demonstrates names such as
`f64_value` alongside type annotations and `f64::parse`. The primitive names
`i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`, `f64`, `bool`, and `char`
are reserved. Using one as a declaration or member name produces a diagnostic
explaining that it is a type name and suggesting a different identifier.
`f32` is an ordinary identifier; Willow does not currently have an `f32` type.

## Standalone blocks

`{ statements }` is a statement wherever a statement is allowed. Each block
introduces a lexical scope: inner bindings can shadow outer names, outer
assignments persist, and inner names disappear at `}`. Defers run when their
block exits; block-local GC roots are cleared then. Escaping closures and
returned objects retain their captured or returned values. Borrowed tasks must
obey the ordinary scoped-task rules; reference-borrowed tasks must be explicitly
joined, directly or through their TaskScope, before their owning block exits.
The join, finish, or task attachment may occur in a nested standalone block (or
`if true` without `else`): those scopes execute straight through. An unknown
conditional, a loop, a deferred body, or another callable cannot discharge an
outer block's loan. A recovery-capable block also cannot prove an outer join:
recovery can skip it and resume after the block. A task borrowing an inner local
must still finish before that inner block exits. This also applies when recovery
exits the task's own block: a possibly panicking operation before its join cannot
prove completion. Join before that operation, or keep the task in an outer block
and join it after recovery. Cleanup can panic during `return`, `?`, `break`, or
`continue`, so a join after such an exit is not completion evidence. A completed
join remains valid if later work or cleanup panics; return operands execute
before their exit cleanup.
A `lock` still owns its guard until its own body exits.

```willow
let value = 40;
{
    let value = value + 2;
    defer println("leaving inner");
    println(value); // 42
}
println(value); // 40, after the inner defer
```

A standalone block is **not a value expression**: `let x = { 42 };`,
`return { 42 };`, and passing `{ 42 }` as an argument are rejected. As with a
terminal statement `if`, a block at the end of a function, method or closure
can contain that callable's trailing expression: `fn answer() -> i64 { { 42 } }`.
Elsewhere expression statements need `;`; explicit `return`, `break`, and
`continue` leave their usual enclosing function or loop and run scope cleanup.
Blocks do not introduce a loop or an independent return destination.
Recovery resumes after its lexical block. A block with a registered
recovery-capable defer does not prove that a value-returning function returns;
provide a return or callable tail after that block.

Value forms of `if` and `match` remain expressions. Match block arms remain
statement bodies and cannot yield a trailing value, including through a nested
standalone block; use an expression arm or a helper function. No semicolon is
needed after a standalone block. Braces at statement start always mean a scope,
not an object or map: construct objects with `new Class(...)` and maps with
`Map<K, V>::new()`. See [the runnable block example](standalone_blocks.wi).

### Unconditional loops

`loop { ... }` repeats its body unconditionally, with the same semantics as
`while true { ... }`. `break;` leaves the innermost loop and `continue;`
starts its next iteration. Deferred cleanup runs when an iteration exits,
including by `break`, `continue`, or `return`.

A loop without an exit is diverging, so a value-returning function can end in
`loop { ... }` without a trailing return. A loop with a possible `break`
requires the normal return handling after it. Nested-loop breaks belong to
that inner loop. As with `while`, break analysis is conservative.

This is a statement, not a value-producing expression. Loop labels and
`break` values are not supported. `loop` remains usable as an identifier in
other contexts. See [the runnable example](unconditional_loop.wi).
