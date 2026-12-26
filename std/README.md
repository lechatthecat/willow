# Willow standard library

This page lists everything a Willow program can call without a dependency:
the `std` modules, the builtin types and their methods, and the namespace
functions. Complexity is stated per call; *n* is the size of the receiver and
*m* the size of an argument. "Expected" bounds assume hashing; "amortized"
bounds average over a sequence of calls.

Map and set bounds count hash-table operations; ordered-map bounds count key
comparisons. String keys also incur the cost of hashing or comparing their
bytes, so their length is an independent input dimension. Costs exclude later
garbage collection of discarded storage.

Imports bind module or item names in the current source file. Fully qualified
paths such as `std::env::arg`, imported paths such as `env::arg`, and aliases
such as `args::arg` after `import std::env as args;` name the same function.
Functions with concrete signatures can also be stored and passed as values.
The prelude includes the function modules `env`, `fs`, `net`, `parallel`, `path`,
`text` and `time`, so their short paths work without imports unless shadowed.
A missing module or item reports the name-resolution rule E0350, with a nearby
name suggestion when available. See
[names and function values](../guide/language.md#names-modules-and-function-values)
for scope, shadowing and callable-signature rules.

## Overview

| Module | Provides | Example |
| --- | --- | --- |
| `std::collections` | `Array<T>`, `Map<K, V>`, `FrozenArray<T>`, `FrozenMap<K, V>` | [arrays](../example/arrays.wi), [frozen_map](../example/frozen_map.wi) |
| `std::set` | `HashSet<T>` | [hash_set](../example/hash_set.wi) |
| `std::sorted_map` | `SortedMap<K, V>` (ordered map) | [sorted_map](../example/sorted_map.wi) |
| `std::strings` | `StringBuilder`, `lines` | [string_builder](../example/string_builder.wi) |
| `std::sequence` | Sequential `map`, `filter`, `fold` | [expense_report](../example/expense_report.wi) |
| `std::tasks` | `group`, `GroupError`: own and wait for a batch of tasks | [task_group_transfers](../example/task_group_transfers.wi) |
| `std::bytes` | `ByteBuffer`, `Utf8Error` | [byte_buffer](../example/byte_buffer.wi) |
| `std::json` | `Value`, `Member`, `Error`, `parse`, `serialize`, `get`, `at` | [json](../example/json.wi) |
| `std::option`, `std::result` | `Option<T>`, `Result<T, E>` (also in the prelude) | [option_result](../example/option_result.wi) |
| `std::io` | `println`, `print` (also in the prelude) | |
| `std::path` | Lexical path operations | [path_ops](../example/path_ops.wi) |
| `std::env` | Program arguments, environment variables | [env_var](../example/env_var.wi) |
| `std::fs` | Files (synchronous and `_async`) | [file_io](../example/file_io.wi) |
| `std::net` | TCP sockets | [tcp_echo](../example/tcp_echo.wi) |
| `std::parallel` | Data-parallel `map` | [parallel_map](../example/parallel_map.wi) |
| `std::text` | `from_scalar` | |
| `std::chars` | `from_scalar`, `checked_offset`, `is_digit`, `to_digit`, `from_digit` | |
| `std::time` | `now_ns` | |

Concurrency types (`Channel`, `Mutex`, `RwLock`, `TaskScope`,
`CancellationToken`, atomics, cells) are builtin and need no import; see
[below](#concurrency-types).

## Scalars and strings

### `i64`

| Call | Result | Notes |
| --- | --- | --- |
| `x.to_string()` | `String` | |
| `x.wrapping_add(y)`, `wrapping_sub`, `wrapping_mul`, `wrapping_neg()` | `i64` | Two's-complement wrap in every build mode |
| `x.checked_add(y)`, `checked_sub`, `checked_mul`, `checked_neg()` | `Option<i64>` | `None` on overflow |
| `i64::abs(x)`, `i64::min(a, b)`, `i64::max(a, b)`, `i64::clamp(x, lo, hi)` | `i64` | |
| `i64::parse(s)` | `Result<i64, ParseIntError>` | |

Plain `+ - *` overflow panics in every build mode. With
`--overflow-checks=false` it wraps.

### `f64`

| Call | Result | Notes |
| --- | --- | --- |
| `x.to_string()`, `f64::to_string(x)` | `String` | Shortest round-trip form; `1e10` prints `10000000000.0` |
| `f64::abs`, `sqrt`, `floor`, `ceil`, `round` | `f64` | |
| `f64::min`, `f64::max`, `f64::clamp` | `f64` | |
| `f64::from_i64(i)` | `f64` | |
| `f64::trunc_to_i64(x)` | `i64` | |
| `f64::parse(s)` | `Result<f64, ParseFloatError>` | |

### `bool`

`b.to_string()` gives `true` / `false`.

### `String`

Strings are immutable UTF-8. Lengths and offsets count bytes.

| Method | Result | Cost |
| --- | --- | --- |
| `len()` | `i64` (bytes) | O(1) |
| `byte_at(i)` | `i64` | O(1) |
| `substring(start, end)`, `slice(start, end)` | `String` | O(end - start) |
| `find(needle)` | `Option<i64>` (byte offset) | O(n + m) |
| `contains(needle)`, `starts_with(p)`, `ends_with(p)` | `bool` | O(n + m) / O(m) |
| `split(separator)` | `Array<String>` | O(n) |
| `replace(from, to)` | `String` | O(n + output) |
| `trim()`, `trim_start()`, `trim_end()` | `String` | O(n) |
| `to_lower()`, `to_upper()` | `String` | O(n) |
| `repeat(count)` | `String` | O(output) |
| `to_string()` | `String` | O(1) |

`a + b` concatenates in O(len(a) + len(b)). To build text from many pieces,
use [`StringBuilder`](#stdstrings-stringbuilder) instead of repeated `+`.

`char` is a Unicode scalar, distinct from an integer. Use `c.to_u32()` or
`c.to_i64()` for its lossless code point, and `n.checked_to_char()` for an
`Option<char>` from any integer type. `chars::from_scalar(n)` is the i64
function form. Negative values, surrogates (`0xD800`–`0xDFFF`) and values above
`0x10FFFF` return `None`, without truncation or wrapping.

```willow
import std::chars;
let column = chars::checked_offset('a', 7).unwrap(); // 'h'
let digit = chars::to_digit('F', 16).unwrap();       // 15
let letter = chars::from_digit(15, 16).unwrap();    // 'f'
```

`chars::is_digit(c, radix)` and `chars::to_digit(c, radix)` recognize ASCII
`0`–`9`, `a`–`z` and `A`–`Z`; radices must be 2–36. Invalid radices or digits
return `false`/`None`. `chars::from_digit(digit, radix)` returns lowercase ASCII
letters for 10–35 and `None` when the digit is negative or outside the radix.
Non-ASCII numeric characters are not radix digits.

Direct `char + integer` and `char - integer` remain compile errors.
`chars::checked_offset(c, offset)` accepts a signed i64 offset and returns
`None` for overflow or an invalid resulting scalar. It counts code points,
including the surrogate gap, rather than graphemes; it never skips that gap.
All five helpers take O(1) time and space and allocate no heap storage.
They are pure, do not wait, and can be used in `@verified` functions. Their
ordinary arithmetic is conservatively a possible panic in effect summaries;
verification can discharge those bounds. Checked scalar conversions themselves
have no panic effect. Verification also models scalar `Option` construction,
matching, `is_some`, `is_none` and guarded `unwrap`. Give locally constructed
Options an explicit type, such as `let c: Option<char> = Some('a');`, in verified code.

Char comparisons use scalar order. Express inclusive intervals as
`c >= 'a' && c <= 'h'`, including a match guard such as
`c if c >= 'a' && c <= 'h' => ...`. Willow does not have range patterns or
`..=` syntax; its `start..end` iteration syntax takes integer bounds.
See [board_coordinates.wi](../example/board_coordinates.wi) for a runnable example.

`text::from_scalar(code)` returns the one-character string for a Unicode
scalar value and panics on a surrogate or a value above `0x10FFFF`.

## `std::collections`

### `Array<T>`

Growable, indexable sequence. `arr[i]` reads and `arr[i] = v` writes in O(1)
and panic when `i` is out of bounds.

`Array<u8>` and fixed arrays `[u8; N]` store one byte per element, plus
the array handle, buffer header, alignment and spare capacity. GC traces the
buffer owner but never interprets its bytes as pointers. Generic `Array<T>`
code specialized with `T = u8` retains this packed representation: passing,
returning, capturing or storing an array does not widen or copy its elements.
The compiler selects byte loads/stores statically; runtime allocation, growth
and copying share the width-aware array implementation. Other element layouts
and the array handle ABI are unchanged.

Use `concat` for an independent shallow concatenation and `content_equals`
for ordered scalar/string element equality (including empty arrays). These
methods also work in generic code; array `+`, `==` and `!=` operators remain
undefined. Floating element equality follows scalar equality, including NaN.
See [packed byte arrays](../example/packed_byte_arrays.wi).

| Method | Result | Cost |
| --- | --- | --- |
| `Array::new()`, `[a, b, c]` | `Array<T>` | O(1) / O(n) |
| `Array::with_len(n, value)` | `Array<T>` | O(n) |
| `len()` | `i64` | O(1) |
| `push(v)` | | Amortized O(1) (capacity doubles) |
| `pop()` | `T` | O(1); panics when empty |
| `insert(i, v)`, `remove(i)` | / `T` | O(n - i) |
| `swap(i, j)` | | O(1) |
| `fill(v)` | | O(n) |
| `slice(start, end)` | `Array<T>` (copy) | O(end - start) |
| `concat(other)` | `Array<T>` (copy) | O(n + m) |
| `content_equals(other)` | `bool` | O(n) worst case, O(1) for different lengths; scalar and `String` elements |
| `index_of(v)` | `Option<i64>` | O(n); scalar and `String` elements |
| `contains(v)` | `bool` | O(n); scalar and `String` elements |
| `sort()` | | O(n log n); integer and `f64` elements |
| `sort_by(less)` | | O(n log n) comparisons |
| `join(separator)` | `String` | O(total bytes); `String` elements |
| `to_string()` | `String` | O(total); `[1, 2]`, strings quoted |
| `freeze()` | `FrozenArray<T>` | O(n) copy |

### `Map<K, V>`

Hash map. Keys are `i64`, `f64`, `bool` or `String`; `0.0` and `-0.0` are
the same key. Passing a NaN key to any operation (`insert`, `get`,
`contains`, `remove`) panics with `NaN cannot be used as a Map key`.

| Method | Result | Cost |
| --- | --- | --- |
| `Map::new()` | `Map<K, V>` | O(1) |
| `insert(k, v)` | | Expected O(1), amortized over growth |
| `get(k)` | `Option<V>` | Expected O(1) |
| `contains(k)` | `bool` | Expected O(1) |
| `remove(k)` | `Option<V>` | Expected O(1) |
| `len()` | `i64` | O(1) |
| `keys()`, `values()`, `entries()` | `Array<K>`, `Array<V>`, `Array<(K, V)>` | O(n log n); ascending key order |
| `to_string()` | `String` | O(n log n); `{a: 1, b: 2}` |
| `freeze()` | `FrozenMap<K, V>` | O(n) |

### `FrozenArray<T>`, `FrozenMap<K, V>`

Immutable snapshots that may be shared across tasks. `FrozenArray` offers
`len()` and indexing; `FrozenMap` offers `get`, `contains` and `len`, with the
same costs as `Map`.

## `std::set`: `HashSet<T>`

```willow
import std::set::HashSet;

let seen: HashSet<String> = new HashSet();
seen.insert("a");                   // true: newly added
let s = HashSet<i64>::from_array([3, 1, 3]);
```

`T` is `i64`, `f64`, `bool` or `String`. Elements live in a dense array with a
hash index, so iteration is proportional to the size, not the capacity.
NaN is never an element: `insert(NaN)` (and `from_array` with a NaN) panics
with `HashSet element must not be NaN`, while `contains(NaN)` and
`remove(NaN)` return `false`, the same rule as `SortedMap`.

| Method | Result | Cost |
| --- | --- | --- |
| `new HashSet()`, `HashSet<T>::from_array(values)` | `HashSet<T>` | O(1) / expected O(m) |
| `insert(v)` | `bool` (`true` when added) | Expected O(1), amortized |
| `contains(v)` | `bool` | Expected O(1) |
| `remove(v)` | `bool` (`true` when present) | Expected O(1) |
| `len()`, `is_empty()` | `i64`, `bool` | O(1) |
| `clear()` | | O(1) |
| `values()` | `Array<T>` (snapshot) | O(n); internal order, which changes after a removal |
| `union(o)`, `intersection(o)`, `difference(o)` | `HashSet<T>` | Expected O(n + m) / O(n) / O(n) |
| `is_subset(o)` | `bool` | Expected O(n) |
| `copy()` | `HashSet<T>` | Expected O(n) |
| `to_string()` | `String` | O(n log n); ascending, `{1, 2, 3}` |

## `std::sorted_map`: `SortedMap<K, V>`

```willow
import std::sorted_map::SortedMap;

let scores: SortedMap<String, i64> = new SortedMap();
scores.insert("bob", 85);
for name in scores.keys() { ... }   // ascending
```

An AVL tree ordered by key. `K` is `i64`, `f64` or `String` (`String` keys
compare by bytes). Inserting a NaN key panics; looking one up
(`get`, `contains`, `remove`, `floor_key`, `ceiling_key`) finds nothing, and
`range_keys` with a NaN bound is empty.

| Method | Result | Cost |
| --- | --- | --- |
| `new SortedMap()` | `SortedMap<K, V>` | O(1) |
| `insert(k, v)` | | Amortized O(log n); replaces an existing value |
| `get(k)` | `Option<V>` | O(log n) |
| `contains(k)` | `bool` | O(log n) |
| `remove(k)` | `Option<V>` | O(log n) |
| `len()`, `is_empty()` | `i64`, `bool` | O(1) |
| `clear()` | | O(1) |
| `first_key()`, `last_key()` | `Option<K>` | O(log n) |
| `floor_key(k)` / `ceiling_key(k)` | `Option<K>` (largest ≤ k / smallest ≥ k) | O(log n) |
| `range_keys(from, to)` | `Array<K>`: keys in `[from, to)` | O(log n + m) |
| `keys()`, `values()`, `entries()` | arrays in key order | O(n) |

`SortedMap` has no `to_string()`; format `entries()` instead.

## `std::sequence`

Import the module (`import std::sequence as seq;`) or individual functions
(`import std::sequence::{map, filter, fold};`). These are ordinary generic
Willow functions; no Rust adapter or dependency is needed.

| Function | Result | Contract |
| --- | --- | --- |
| `map<T, U>(values: Array<T>, transform: fn(T) -> U)` | `Array<U>` | One transformed value per input |
| `filter<T>(values: Array<T>, predicate: fn(T) -> bool)` | `Array<T>` | Keep values whose predicate is true, preserving order |
| `fold<T, A>(values: Array<T>, initial: A, combine: fn(A, T) -> A)` | `A` | Left fold: `combine(combine(initial, values[0]), values[1])`, etc. |

Each callback runs once per element, sequentially in index order. Empty input
never invokes the callback; map/filter return empty arrays and fold returns
`initial`. No API silently discards errors: callback panics propagate; use
Option/Result as the mapped value or accumulator to represent recoverable
failure. A Result accumulator does not short-circuit callback invocation.
The [report example](../example/expense_report.wi) propagates parsing, overflow
and file errors without unwrapping user data.

The value-array APIs accept read-only input. Callbacks receiving mutable reference
elements need explicit writable access: use `map_mut(&mut values, transform)`,
`filter_mut(&mut values, predicate)`, or `fold_mut(&mut values, initial, combine)`
with a `let mut values` binding. These variants have the same traversal, result,
error and suspension behavior; the mutable reference authorizes access to the
shared elements. The ordinary APIs remain available for read-only inputs.

The functions themselves do not mutate the input. Map/filter return independent shallow
arrays: changing their slots does not change input slots, but reference
elements can still share mutable objects. Callbacks must not structurally
mutate the input array (push/pop/insert/remove), including through aliases.
Callbacks execute in the current task; their I/O, wait and mutation effects
are subject to the ordinary effect and lock checks. The sequence functions
make no purity/no-wait promise about an arbitrary function value.

For *n* input elements and *k* selected elements, all three perform n callback
calls and O(n) traversal work, plus the sum of callback costs. Map uses O(n)
output slots; filter O(k); fold O(1) auxiliary slots, excluding the accumulator
and callback allocations. Elements are copied shallowly, not recursively.
Avoid growing immutable strings inside fold: use StringBuilder or array join.
Reading a whole file and applying these eager operations retains O(file bytes
+ intermediate array slots + callback results); these APIs are not streaming.

## `std::strings`: `StringBuilder`

`import std::strings::lines;` adds
`lines(text: String) -> Array<String>`. It splits at LF and CRLF, removing
terminators. Empty input returns `[]`; `"\n"` returns `[""]`; `"a\n"` returns
`["a"]`; consecutive terminators preserve empty lines. A lone CR, Unicode
line separators and all other UTF-8 text remain data. The result is a fresh
mutable array of immutable strings; the input is unchanged. The operation is
total for every String, has no I/O or waiting effect, and is allowed in lock
bodies. It uses byte positions internally and only slices at UTF-8 boundaries.
For *b* input bytes and *l* lines, time and result storage are O(b + l):
one byte scan, disjoint text copies and amortized array appends. There is no
repeated concatenation. See [expense_report](../example/expense_report.wi).

```willow
import std::strings::StringBuilder;

let out = new StringBuilder();
for i in 0..3 { out.append_i64(i); out.append(", "); }
println(out.to_string());
```

| Method | Result | Cost |
| --- | --- | --- |
| `new StringBuilder()`, `StringBuilder::with_text(s)` | `StringBuilder` | O(1) |
| `append(s)`, `append_line(s)` | | Amortized O(1) (the piece is kept, not copied) |
| `append_i64(x)`, `append_f64(x)`, `append_bool(b)` | | Amortized O(1) plus the formatting |
| `append_scalar(code)` | | Amortized O(1); panics like `text::from_scalar` |
| `len()`, `is_empty()` | `i64` (bytes), `bool` | O(1) |
| `clear()` | | O(1) |
| `to_string()` | `String` | O(total bytes) when anything was appended since the last call; O(1) otherwise |

Each `to_string()` joins the cached text and the pending pieces into one new
string and keeps it, so a build of *k* total bytes that calls `to_string()`
once costs O(k) however many pieces it has, and repeated calls with no append
in between copy nothing. Calling `to_string()` after every append copies the
whole text each time, because strings are immutable.

## `std::bytes`: `ByteBuffer`, `Utf8Error`

```willow
import std::bytes::ByteBuffer;

let b = ByteBuffer::from_string("héllo");
b.write_i64_be(2026);
match b.slice(0, 6).decode_utf8() { Ok(t) => println(t), Err(e) => println(e.position) }
```

A growable buffer of packed `u8` bytes. It interoperates with
the `Array<u8>` byte arrays of `std::net`. Convert computed integers using
`checked_to_u8()` and handle `None`; out-of-range byte literals are rejected
at compile time. Reading integers past the end
panics with `byte buffer read out of bounds`.

| Method | Result | Cost |
| --- | --- | --- |
| `new ByteBuffer()` | `ByteBuffer` | O(1) |
| `ByteBuffer::from_array(bytes)` | `ByteBuffer` (packed copy) | O(m) |
| `ByteBuffer::from_string(s)` | `ByteBuffer` (UTF-8 bytes) | O(m) |
| `len()`, `is_empty()` | `i64`, `bool` | O(1) |
| `get(i)`, `set(i, byte)` | `u8` / | O(1) |
| `push(byte)` | | Amortized O(1) |
| `extend(bytes)`, `write_string(s)` | | Amortized O(m) |
| `write_i64_le(x)`, `write_i64_be(x)` | | Amortized O(1) (8 bytes) |
| `read_i64_le(offset)`, `read_i64_be(offset)` | `i64` | O(1) |
| `slice(start, end)` | `ByteBuffer` (copy) | O(end - start) |
| `to_array()` | `Array<u8>` (copy) | O(n) |
| `clear()` | | O(1) |
| `decode_utf8()` | `Result<String, Utf8Error>` | O(n) |
| `to_string()` | `String` | O(n); `[104, 195, 169]` |

`decode_utf8` is strict: overlong forms, surrogates, values above `U+10FFFF`
and truncated sequences fail with `Utf8Error.position`, the byte offset where
the invalid sequence starts.

## `std::json`

`json::parse(text) -> Result<Value, Error>` and
`json::serialize(value) -> Result<String, Error>` convert between text and the
`Value` enum (`Null`, `Bool`, `Number` (exact spelling as `String`), `String`, `Array`, `Object`). `json::get`
and `json::at` look up an object member (O(member count), last duplicate
wins) or a list element. Parsing and serialization are linear in the input
and output size. See
[json.wi](../example/json.wi).

## `std::option`, `std::result`

| Method | `Option<T>` | `Result<T, E>` | Notes |
| --- | --- | --- | --- |
| `is_some()`, `is_none()` | yes | | |
| `is_ok()`, `is_err()` | | yes | |
| `unwrap()` | yes | yes | Panics on `None` / `Err` |
| `unwrap_err()` | | yes | Panics on `Ok` |
| `expect(message)` | yes | yes | Panics with `message` on `None` / `Err` |
| `unwrap_or(default)` | yes | yes | |
| `map(f)` | yes | yes | Transforms the `Some` / `Ok` value |
| `map_err(f)` | | yes | Transforms the `Err` value |
| `and_then(f)` | yes | yes | `f` returns the same family |
| `or_else(f)` | yes | yes | `f` produces the fallback |

`expr?` returns early from a function on `None` / `Err`.

## Global functions

These are callable anywhere without an import.

| Function | Result | Notes |
| --- | --- | --- |
| `panic(message)`, `panic(spec, args...)` | never returns | Raises a recoverable panic; the variadic form formats `{}` placeholders |
| `format(spec, args...)` | `String` | Replaces each `{}` with the next argument's text |
| `recover()` | `Option<PanicInfo>` | In a `defer`, stops an unwinding panic; `PanicInfo` has `message`, `file`, `line`, `column` |
| `pow(base, exp)`, `powf(base, exp)` | `f64` | Both take `f64` arguments; usable as `fn` values |
| `gc_collect()`, `gc_minor_collect()` | | Force a full / minor collection |
| `gc_task_frame_diagnostics()` | | Prints one snapshot of task-frame lifecycle counters to stdout |

Runtime diagnostics counters also exist as zero-argument functions returning
`i64`: `gc_allocated_bytes`, `gc_total_allocated_bytes`, `gc_minor_collections`,
`gc_pause_count`, `gc_pause_total_ns`, `gc_pause_max_ns` and the other `gc_*`
and `sched_*` counters (`sched_steal_attempts`, ...). They are meant for
measurements and tests, not program logic.

## `std::io`

`println(x)` and `print(x)` print a scalar, a `String`, or a value with
`to_string()`. `eprintln(x)` uses the same formatting as `println(x)` and writes
the line to standard error. All three accept zero or more values and separate
multiple values with a space.

## `std::path`

Lexical operations; none of them reads the file system, so they are allowed
in `@effects(no_io)` functions. Separators, Windows drive and UNC prefixes,
and roots follow the platform the program runs on.

| Function | Result | Notes |
| --- | --- | --- |
| `path::join(base, child)` | `String` | An absolute `child` replaces `base`; an empty `base` adds no separator |
| `path::parent(p)` | `Option<String>` | `None` for a root or empty path; `Some("")` for a bare name |
| `path::file_name(p)` | `Option<String>` | `None` when `p` ends in `..` or is a root |
| `path::extension(p)` | `Option<String>` | After the last `.`; `None` for `.bashrc` |
| `path::file_stem(p)` | `Option<String>` | File name without its extension |
| `path::is_absolute(p)` | `bool` | On Windows needs a prefix and a root (`C:\x`) |

Component queries take O(len(p)); joining takes O(len(base) + len(child)).

## `std::env`

| Function | Result | Notes |
| --- | --- | --- |
| `env::args()` | `Array<String>` | Arguments after the program name |
| `env::arg(i)` | `Option<String>` | |
| `env::args_len()` | `i64` | |
| `env::program_name()` | `String` | |
| `env::var(name)` | `Option<String>` | `None` when unset, when the value is not valid Unicode, or when `name` is empty or contains `=` or NUL |

These read process state, so they count as I/O for `@effects(no_io)`.

## `std::fs`

| Function | Result |
| --- | --- |
| `fs::read_to_string(path)` | `Result<String, IoError>` |
| `fs::write_string(path, text)` | `Result<(), IoError>` |
| `fs::exists(path)` | `bool` |
| `fs::remove_file(path)` | `Result<(), IoError>` |
| `fs::temp_path(prefix)` | `String`: a process-unique path in the OS temp directory |

Each has an `_async` form (`read_to_string_async`, ...) that returns a `Task`
and runs the operation on a bounded blocking pool instead of a scheduler
worker. The pool starts threads on demand up to `WILLOW_BLOCKING_THREADS`
(default 32), and each idle thread exits after 30 seconds. The setting is a
limit, not a number of eagerly started threads. `WILLOW_BLOCKING_QUEUE` bounds
queued jobs (default 16 per allowed thread). Excess callers park as Tasks;
FIFO slot reservations and cancellation apply even at the thread limit.
The runtime gauge `willow_blocking_current_threads` reports general-pool
workers, including reserved starts and excluding workers committed to exit;
reading it does not start workers. Rust calls use a separate elastic pool,
and stdout uses a separate pool limited to one thread and one queued job.

## `std::net`

TCP with numeric `IP:port` addresses (no DNS lookup).

| Function | Result |
| --- | --- |
| `net::bind(addr)` | `Result<TcpListener, IoError>` |
| `net::local_addr(listener)` | `Result<String, IoError>` |
| `net::accept_async(listener)`, `net::connect_async(addr)` | `Task<Result<TcpStream, IoError>>` |
| `net::read_async(stream, max)`, `net::write_async(stream, text)` | `Task<Result<String, IoError>>`, `Task<Result<(), IoError>>` |
| `net::read_bytes_async(stream, max)`, `net::write_bytes_async(stream, bytes)` | `Task<Result<Array<u8>, IoError>>`, `Task<Result<(), IoError>>` |
| `net::peer_addr(stream)`, `net::shutdown(stream)` | `Result<String, IoError>`, `Result<(), IoError>` |

## `std::parallel`, `std::time`

- `parallel::map(values: FrozenArray<i64>, f: fn(i64) -> i64) -> Task<Array<i64>>`
  applies `f` to every element on the worker pool.
- `time::now_ns() -> i64` is a process-local monotonic clock in nanoseconds,
  not a wall-clock timestamp.

## Concurrency types

### Local tasks

`local { ... }` creates a lexical executor on the calling task's current
worker. Within that block, `spawn f(args)` returns `LocalTask<T>` and may
capture non-Send values, including mutable closures and unsynchronized objects.
The worker is fixed before publication; other workers cannot steal these tasks.
The executor works with any configured worker count. Ordinary calls run in the
current task, and `spawn` outside a local block keeps its usual Send checks.
A called function or lambda opens its own `local` block when it needs local spawning.

```willow
fn main() {
    let mut count = 40;
    let increment = || { count = count + 1; return count; };
    local {
        let task: LocalTask<i64> = spawn increment();
        println(task.join());
    }
}
```

Local handles support `join()`, `join_result()`, `cancel()` and `is_cancelled()`.
Joins park the caller cooperatively so its worker can run the child. A handle
may be bound or aliased inside the block, but cannot be returned, captured by a
closure, stored in an aggregate, or passed to a function, Channel, task group,
generic or foreign API. Local handles cannot convert to `Task<T>`. Joined
results obey their own Send/Sync rules; joining does not make a non-Send result
transferable.

Every block exit, including `return`, `break`, `continue`, panic and caller
cancellation, cancels and drains unfinished local children before releasing the
scope. Join children explicitly to ensure their normal work completes. An
unrecovered child panic is retained by its handle and raised by a join. Nested
blocks drain their own children. The calling task keeps its worker affinity
until it terminates, including after the block, so surviving non-Send results
stay on that owner. Local tasks can interleave; shared mutable updates that need
transactional ordering still require explicit synchronization.

See [local_tasks](../example/local_tasks.wi) for a runnable example.

### Task groups

`import std::tasks::{group, GroupError};` provides
`group(body: fn(TaskScope)) -> Result<void, GroupError>`. The callback runs in
the calling task and registers ordinary spawned tasks with `scope.add`:

```willow
import std::tasks::{group, GroupError};

fn add(total: AtomicI64) { total.add(1); }
fn main() {
    let total = AtomicI64::new(0);
    match group(|scope: TaskScope| {
        for i in 0..12 { scope.add(spawn add(total)); }
    }) {
        Ok(done) => println(total.load()), // 12; all children have finished
        Err(GroupError::Cancelled) => println("a task was cancelled"),
        Err(GroupError::Panicked(info)) => println(info.message),
    }
}
```

No individual join list is needed, including for an empty or dynamically sized
batch. This API collects completion only; it does not collect return values.
`spawn` and individual `join`/`join_result` keep their existing behavior.

The scope strongly retains registered task frames. Adding the same task twice
to one scope registers it once; `add` returns the original handle, which may
still be joined or cancelled. Nested scopes created with `scope.child()` are
included. Normal callback return, including an early `return`, closes the scope
and waits for every registered child. A cancelled child produces
`Err(GroupError::Cancelled)` **after all children finish**, without cancelling
its siblings. Use the existing token or scope cancellation when the remaining
work should be cancelled too.

A panic in the callback is recovered at the group boundary, cancels the
remaining children, and becomes `Err(GroupError::Panicked(info))` only after
their cleanup completes. `info` retains the original message, file, line and
column. A panic recovered inside a child does not fail the group. An unrecovered
panic in a separately spawned child is retained by its handle. Scope completion
alone does not raise it; explicitly joining that child raises it in the caller.
If the callback does not recover that joined panic, the group boundary handles
it like any other callback panic.

Cancelling the task calling `group` runs its deferred scope cancellation and
waits for child cleanup before the caller becomes terminal. Cancellation remains
cooperative. A child that never reaches a cancellation point, or whose own
cleanup waits forever, can prevent completion; there is no new timeout API.

A finished scope cannot be reopened. Repeated `finish().join()` calls are safe
and retain the completion outcome. As with existing `TaskScope`, a task passed
to `add` after closing is rejected by requesting its cancellation; it is not
included in the closed batch. If manually closing a scope inside the callback,
retain and join any late task's returned handle before leaving. Use a new
`group` call for a new batch. Dropping an ordinary `TaskScope` does not wait;
the `group` function provides the structured cleanup boundary.

The wait in `group`, including deferred cleanup, participates in the ordinary
waiting-effect checks: calling it directly, through a helper or through a
function value while holding a Willow lock is rejected. Place the group call
outside locks; its workers may acquire their own locks. A borrowed callback
local must still be joined in its originating block before it escapes. The
checker conservatively rejects handing an unfinished borrowed task to the
callback's scope parameter; grouping does not extend stack-local lifetimes.

Registration is expected amortized O(1) per distinct task; a flat group of N
tasks uses O(N) storage and O(N) completion work, excluding child work, GC and
extra wakeups. Membership is indexed, and waiting keeps a cursor rather than
rescanning completed tasks. The helper adds constant work per group, with no
new per-task scheduler instrumentation. See the
[12-transfer example](../example/task_group_transfers.wi) for checked balances
and conservation of the total.

| Type | Construct | Methods |
| --- | --- | --- |
| `Channel<T>` | `Channel<T>::new()`, `Channel<T>::with_capacity(n)` | `send(v)`, `recv()`, `recv_opt()`, `close()` |
| `LocalTask<T>` | `spawn f(args)` inside `local { ... }` | `join()`, `join_result()`, `cancel()`, `is_cancelled()`; lexical handles only |
| `Task<T>`, `JoinHandle<T>` (same type) | `spawn f(args)` | `join()`, `join_result()`, `cancel()`, `is_cancelled()` |
| `TaskScope` | `TaskScope::new()` | `add(task)`, `child()`, `cancel()`, `is_cancelled()`, `finish()`, `track(task)`, `next_index()` |
| `std::tasks::Results<T>` | `Results<T>::group(callback)` | `add(task)`, `next()` |
| `CancellationToken` | `CancellationToken::new()` | `cancel()`, `is_cancelled()`, `child()`, `attach(task)` |
| `Mutex<T>`, `RwLock<T>` | `Mutex::new(v)`, `RwLock::new(v)` | `lock m as mut v { ... }`, `lock read` / `lock write` |
| `AtomicI64` | `AtomicI64::new(x)` | `load`, `store`, `swap`, `add`, `sub`, `compare_exchange` |
| `AtomicBool` | `AtomicBool::new(b)` | `load`, `store`, `swap`, `compare_exchange` |
| `BlockingCell<T>`, `BlockingRwCell<T>` | `::new(v)` | `get` / `set`, `read` / `write` |

See the [concurrency rules](../guide/concurrency.md#concurrency-rules)
for the rules the compiler checks around these types.

### Collecting completed task results

`Results<T>::group` owns homogeneous tasks for the duration of its callback.
`T` follows the ordinary generic value-type rules; use `group` for tasks with
no return value (`void`).
Pass ordinary spawned functions to `add`; the library arranges completion
notifications. `next()` parks until a registered result is available, without
waiting for an unfinished task earlier in registration order. See
[completed_task_results.wi](../example/completed_task_results.wi): 500 results
sum to 125250, and a channel keeps the first task unfinished until a later
result has been collected.

`next()` returns `Option<Result<T, Cancelled>>`:

- `None`: the collection is empty or every registered result was collected.
- `Some(Ok(value))`: one completed value.
- `Some(Err(Cancelled))`: one cancelled task, after its cleanup has finished.
- For fallible work, use `Result<V, E>` as `T`. An application failure is
  `Some(Ok(Err(error)))`. An unrecovered child panic is raised by `next()` when
  it joins that child; a recovered child panic follows that child's normal return.

Each distinct task is collected at most once. Duplicate `add` returns false;
new membership returns true. Task aliases retain their ordinary repeatable
`join` semantics. Aliases of the collection share its consumption state. It
contains Task handles and is not Sync. The callback borrows the collection,
so it cannot lend or transfer it to another task. Ordinary Send rules still
apply to independently owned values; no Send/Sync guarantee is relaxed. New tasks may be added after an empty `next()` while the
callback remains active. Results follow notification enqueue order; tasks
already terminal when registered are enqueued during registration. Simultaneous
completions have no guaranteed total order.

Returning early, ignoring an application error, or leaving results uncollected
still waits for every child. Callback panic or caller cancellation cancels and
drains children using the same contract as `group`. The group returns
`GroupError::Panicked` for callback panic or `GroupError::Cancelled` if a child
was cancelled, including a cancellation already observed through `next()`.
An escaped collection is closed after the callback; `next()` then returns
`None`, and `add` cancels and joins its rejected task before returning false.
The constructor is private, so there is no unstructured collection destructor
that could silently leave live tasks behind. Pending next-wait registrations
are cancelled when their caller exits. Queued values remain rooted until
collection or group cleanup; the owning scope retains frames until all tasks
finish. User-retained Task aliases or collected values keep their normal GC
lifetimes. Both explicit `next()` and implicit group cleanup are checked as
waiting effects, including helper calls and deferred calls inside locks.

The low-level `TaskScope.track(task)` returns the owned task's insertion slot,
or -1 for duplicate/closed membership. `next_index()` creates a task returning
one tracked completion slot, -1 when drained, or -2 when another next-index
task is already parked on this scope. Only one parked next-index waiter
is supported; already ready slots can be atomically consumed by distinct calls. Cancelling that waiting task removes its registration. Prefer
`Results<T>` for typed, structured use; mixing raw `add` and `track` does not
make untracked tasks collectable. Raw scope dropping continues to release
ownership without waiting, as before.

Registration and notification are expected amortized O(1) each. For N tasks,
K collected results and W calls to `next`, collection work is O(N + K + W),
excluding task execution, GC and scheduler wakeups. Storage is O(N), plus
ordinary wait-task frames. Each `next` creates one small runtime task; no
helper task is created per registration, and no per-result full scan or
re-registration of N tasks occurs.

### Everyday text and collection operations

`Map<K,V>.get_or(key, default)` and its frozen-map counterpart return the stored
value or the supplied default. Arguments, including the default, are evaluated
once eagerly. `Map<K,i64>.increment(key, delta)` treats a missing count as zero
and returns the updated count. Overflow panics without changing the entry.

`String.parse_int()` aliases `parse_i64()`: both return `Option<i64>`, accept a
leading sign and decimal ASCII digits, and reject empty input, whitespace,
separators, trailing text and overflow. `parse_f64()` returns `Option<f64>` for
finite decimal/exponent values. It rejects nonfinite values and overflow;
rounding underflow can produce signed zero. Use `.trim()` explicitly when desired.
The existing `f64::parse` Result API retains its nonfinite-value behavior.

String, Array, FrozenArray, Map and FrozenMap provide `is_empty()`. See
`example/everyday_collections.wi` for a small aggregation program.

The surface audit retained existing split/trim/find/replace/case conversion,
line splitting and StringBuilder; array indexing, push/pop, fill, slicing,
concatenation, search and sorting; and map membership, removal and snapshots.
The additions above address default lookup, counting, member numeric parsing
and uniform emptiness checks. Quoted CSV parsing, locale-aware numbers, regex,
and callback-based map entry APIs are intentionally not added here.
