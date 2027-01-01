# Language reference

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Runtime and Rust interop](runtime.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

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

Every instance method declares `self`, `&self` or `&mut self` as its first
parameter. `self` and `&self` are read-only; mutation requires `&mut self`. This applies
to class methods, interface declarations and default bodies, overrides and
generic classes. Omitting it is an error (E0550), even when the body does not
use the receiver. Calls supply the receiver before the dot, not as an argument.

```willow
interface Value { fn get(self) -> i64; }
class Counter implements Value {
    pub value: i64;
    pub fn get(self) -> i64 { self.value }
    pub fn add(&mut self, amount: i64) { self.value += amount; }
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

## Generics and interface bounds

Functions, classes, interfaces, enums and methods take type parameters. A
parameter can be bounded by one or more interfaces, inline or in a `where`
clause on functions, classes and methods:

```willow
fn max<T: Comparable<T>>(a: T, b: T) -> T {
    if a.compare_to(b) >= 0 { return a; }
    return b;
}
fn join<T>(items: Array<T>) -> String where T: Comparable<T> + Display { ... }
class SortedList<T: Comparable<T>> { ... }
```

Inside the body only the bound interfaces' methods (and those of their
super-interfaces) can be called on `T`; an unbounded `T` supports only
operations valid for every type. Each use checks its type arguments, written
or inferred: a function call, `new`, an enum variant, a written enum or
interface type, and an `implements` clause. A class or interface meets a bound
by declaration (`implements`, inherited from a base class, or `extends`).
Builtin scalars and `String` meet it when they have every method with the same
signature, including parameter modes and method type parameters. Builtin methods
do not declare type parameters, so they cannot satisfy an interface method that
does. The prelude's `Comparable<T>` (`compare_to`) and `Display`
(`to_string`) are met that way. A subclass meets `Comparable<Base>`, not
`Comparable<Sub>`; call `max<Base>(...)` to compare as the base type.
`Send` and `Sync` keep their inferred meaning as bounds. An unsatisfied bound
is E0201, naming the interface and the missing methods.

Each instantiation is compiled separately: a call through a bound uses the
concrete type's ordinary method dispatch, with no boxing introduced by the
bound. Final methods are static calls; open class methods retain their virtual
dispatch. Effect contracts, read-only array
checks and `@verified` obligations are judged on each instance with its
concrete methods. Effect and parallel queries on the generic template itself
report the union over its instances.

### Method type parameters

Class, interface and static methods can declare their own type parameters. A
method can use them together with its class's parameters. A method parameter
cannot repeat a class parameter's name (E0351).

```willow
class Box<T> {
    pub value: T;
    pub fn map<U>(self, f: fn(T) -> U) -> Box<U> { new Box(f(self.value)) }
    pub fn show<U>(self, u: U) -> String where U: Display { u.to_string() }
    pub static fn of<U>(u: U) -> Box<U> { new Box(u) }
}
fn main() {
    let b = new Box(3);
    println(b.map(|x| x * 2).value);       // inferred: U = i64
    println(b.map<f64>(|x| 0.5).value);    // written
    println(Box<i64>::of<bool>(true).value);
}
```

Type arguments are inferred from the arguments and the expected type, or
written after the method name. A wrong count, or type arguments on a method
without type parameters, is E0201. Each distinct set of method type arguments
on each class instance compiles to its own copy, like a generic function.
Equivalent calls share one copy.

A method with its own type parameters is statically dispatched and final.
It cannot be `open`, cannot override a method, and a subclass cannot declare
a method with the same name (E0701). A subclass inherits and calls it unchanged.

An interface method can declare its own type parameters. An implementation
must declare the same number of type parameters. Its signature must match
after renaming them in order. Its bounds may be weaker than the interface's, never stronger
(E0201). A default body with method type parameters is copied per call, like any
method with its own type parameters.
A class cannot implement a second instantiation of an interface whose default
with method type parameters it already inherits from a base (E0701).

An interface whose method declares its own type parameters, or one that extends
such an interface, is bound-only. It can appear only as a bound (`fn f<M: Mapper>(m: M)`,
`class C<M: Mapper>`), in `implements` and in `extends`. Using it as a value
type, for a parameter, local, field, return or array element, is E0836.
Calls through the bound compile per concrete type, so no dynamic dispatch
table is needed.

## Reference arguments and storage permissions

`&mut` is permission to write, not a guarantee of an exclusive reference to
an object. Distinct local bindings may alias the same object and be passed as
separate `&mut` arguments; see the [checked example](../README.md#lend-locals-to-tasks).
Task borrows additionally check outstanding loans of local places and require
joins before the lending block ends. Separate Send/Sync and object-loan rules
restrict sharing between tasks; ordinary write permission does not replace them.

By-value parameters grant read-only access to everything reachable from them.
This applies to maps, sets, arrays, objects, enum payloads and nested fields,
including scalar fields of an object. Writes to caller-visible storage require
`&mut`. Aliasing, rebinding, container storage and shallow outer copies preserve
the restriction; an independent copy can be modified. Values returned by getters
retain the provenance of their shared children.

Storing a value is distinct from writing through it. A method such as
`add(&mut self, item: Item)` can store `item`, and a generic helper can use
`fn add<T>(xs: &mut Array<T>, x: T) { xs.push(x); }`. The compiler carries
source-to-destination storage conditions to callers. Fresh values and values
with writable ownership satisfy those conditions; an explicit shared borrow
cannot escape into writable storage. Within the method, the by-value input
remains read-only even after storage, so accessing it through the destination
does not permit a write. Shallow copies preserve restrictions on shared children.
See the [object-storage example](../example/storing_objects.wi).

Synchronized handles obey the same rule: cancelling a task or token, creating
child tokens or scopes, registering tasks, and finishing or consuming a scope’s
completion queue require writable provenance. Cancellation-status queries and
repeatable task joins remain readable. `std::tasks::group` passes its callback
a mutable scope (`fn(&mut TaskScope)`).

Instance receivers follow the same rule. Constructor `self` initializes fresh
storage, while borrowed constructor inputs retain their permissions. Interface
implementations and overrides must preserve the declared receiver mode. E0301
identifies the original parameter and suggests the declaration and call-site
changes needed for mutable borrowing. See the
[runnable parameter-access example](../example/readonly_parameters.wi).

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

Invoking a callback with unknown captured-storage effects requires a mutable
callable parameter such as `callback: &mut fn()`, with `&mut callback` at the
call site. Proven readers can remain by value. Mutable callable access never
grants writes through captures derived from read-only parameters.

Operations that a handle synchronizes itself need no write permission. A
read-only parameter may store to an atomic, send on a channel, lock a `Mutex` or
`RwLock`, and read or write a `BlockingCell` or `BlockingRwCell`. Read-only
collections may be lent to concurrent readers, with overlapping writes excluded
until the readers finish. Scoped loans do not make mutable collection types
intrinsically `Sync`.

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

Calls on class and interface elements use shared declaration-scoped method summaries, including
transitive calls through stable receiver aliases and open-class override families. A write to another instance
elsewhere does not make a reading method mutating. A mutating method call reports
the written field and its write location; use an `&mut` parameter and pass
`&mut` when changing the caller's elements is intended. For read-only consumers,
copy the affected objects or use `FrozenArray` with reading methods. Unknown
call effects still require independent data. Interface dispatch joins the workspace
conformance set, including inherited implementations and defaults. Every possible
implementation must have read-only evidence. A rejected interface call names an
implementation that may mutate or expose data and suggests `FrozenArray` or a
read-only implementation. Generic interface templates conservatively include
all their instantiations.

Helpers that only read enum or class elements containing arrays are checked
using the same interprocedural summaries as receiver methods. This includes
nested payloads and recursive helpers. Unknown effects still require writable
access; a read-only summary does not detach aliases returned by a helper.

Storing borrowed mutable data into an external receiver or its containers is
rejected at the storing operation. External storage includes static fields and
aliases derived from them. A rejected store does not make earlier or independent
receiver calls invalid. Copy scalar arrays at the store with `slice(0, len)`;
mutable referenced elements need their own independent copies. Fresh local
containers retain contained read-only aliases without making their outer
storage read-only. A binding that can receive a read-only array remains
read-only in that body.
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

### The `Self` type in method signatures

In a class or interface method's parameter and return annotations, `Self` means
that declaration's type, including its generic parameters. For example,
`Cell<T>::choose(self, other: Self) -> Self` has the same types as
`choose(self, other: Cell<T>) -> Cell<T>`. Nested annotations such as
`Array<Self>`, `Self?`, tuples and callable types use the same rule.
Static class methods may also use it.

This is a lexical alias: an inherited method keeps its declaring base type.
In an interface it means the interface type, not the implementing class; an
implementation can write the interface name explicitly. It does not introduce
a covariant or dynamically rebound return type. The lowercase `self` receiver
is unchanged.

`Self` cannot take additional type arguments or path components. It is not
available in fields, constructors, enum payloads, free functions, method bodies,
type-parameter bounds or `where` clauses. Type declarations and type parameters
cannot be named `Self`. Owner renames preserve the `Self` spelling.
See `example/self_type.wi` for a runnable generic example.
