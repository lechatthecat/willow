# Concurrency, contracts and proofs

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Runtime and Rust interop](runtime.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

## Concurrency rules

The [concurrency core](../formal/README.md) defines the Send/Sync and loan, E2604
and lock-order rules, with executable models and differential tests.

<a id="e2402-async-calls-capture-only-shareable-or-exclusively-lent-values"></a>

**Captures and transfers (E2402/E2408).** `Send` and `Sync` are inferred from a
type's structure. Mutable arrays and maps aren't `Sync`. A fresh local value
with `Send` contents can be lent to one task until that task is joined
unconditionally in the same block. Loans across loops or through escaping
aliases have stricter rules. Tasks can't reach non-`Sync` statics, even through
helpers. See [loans](../example/owned_task_loans.wi) and
[ownership transfer](../example/ownership_transfer.wi).

**Reference arguments.** `&mut` grants write permission, not uniqueness of
all references to an object. E1706 checks overlapping borrows of local places
while a borrowing task is outstanding; E1708 requires the task to be joined
in the lending block. These checks complement the Send/Sync and object-loan
rules above. Distinct local bindings can still alias one object in a synchronous
call; see [reference permissions](language.md#reference-arguments-and-storage-permissions)
and the [README examples](../README.md#lend-locals-to-tasks).

**Shared array readers.** A read-only `Array<T>` parameter, or an unescaped
local array with `Sync` elements, can be lent to several known reader functions
using `let task = spawn reader(array)`. Join every reader before using the array
in the parent again. Aliases refer to the same loan; joining one reader does not
permit writes while another remains active. `&mut` arguments, mutable element
graphs and arrays obtained from mutable shared objects retain their restrictions.
See [the array reduction example](../example/parallel_readonly_arrays.wi).

Each such local task binding has lexical cleanup. If it is still unfinished
when the block exits, cleanup cancels it and waits until it has stopped, including
its deferred work. This also happens on return, loop exit, panic and cancellation
of the parent. Cleanup preserves the parent's panic; explicit source-order joins
observe child results and failures. A cancellation request alone does not release
the array. Cleanup may suspend, so these loans cannot be created inside a lock.

**Spawned panics and ordered joins.** A language panic escaping a spawned
call is retained by its task handle. `join()` raises that panic in the joining
task, with its original message, location and call stack; `join_result()` also
raises panics and returns `Err(Cancelled)` only for cancellation. A surrounding
`defer` can recover a joined panic. Joining the same failed task again raises
its panic again. A failed task that is never joined does not report its panic.
`TaskScope.finish()` waits for completion; observe failures by joining the
individual child handles. An unhandled panic in `main` still reports the
failure and exits.

For independent computations, spawn in source order and join in that same
order. The first failing join is then the first panic in sequential program
order, even if a later task fails first. Later joins are skipped when that
panic leaves the scope. Explicitly changing join order changes which failure
is observed first. See [the ordered-panic example](../example/joined_panic.wi).

The parallel queries allow pure child computations to overlap even when they
can overflow, fail a bounds check, or have unproven termination. Both calls
already belong to the sequential path; source-order joins preserve the point
at which a result or panic becomes observable. A diverging first call still
prevents observing the second result. This rule does not permit moving I/O,
shared-state effects or synchronization across calls. Argument evaluation
still occurs in the parent: possible argument failures or divergence remain
barriers, as do conditional execution, cleanup and lifetime constraints that
would change observable behavior. Parallel-map suggestions keep their own
finite, nonpanicking mapper requirement.

**Shared mutable objects.** `spawn f(args)` starts a task. An ordinary `f(args)`
runs the call in the current task and returns its result. A mutable object
can't be shared with another task through arguments, closures, channels or
fields while unprotected access to it remains.
The diagnostic names the boundary or alias involved.

To share mutable state, use `Mutex<T>`, `RwLock<T>` or atomics, or share frozen
data. Sending a non-`Sync` object through a channel transfers it: the sender
and its aliases can't use it afterwards. A fresh local object can be lent to one
task and used again after that task is joined unconditionally in the block
that lent it. See the
[shared-object example](../example/shared_object_safety.wi).

To fix rejected code, create the object inside the task, wrap it in a mutex and
share the mutex, send it and stop using it, or send a frozen copy. A factory
function needs a `@sending` return contract to show its result is fresh. Some
race-free code needs these changes because branches, loops, unknown calls and
escaping aliases are analyzed conservatively.

<a id="sending-after-channel-close"></a>

**Closed channels.** Sending on a closed channel raises a recoverable panic;
values already buffered can still be received. A `select` send arm on a closed
channel panics before its body runs. See the
[closed-send example](../example/channel_closed_send.wi).

<a id="e2604-a-lock-body-never-waits"></a>
<a id="how-the-effect-analysis-follows-calls"></a>

**Lock bodies (E2604).** If the lock is taken, the task parks until it is
free. The lock is released on every exit from the body. Task joins, `select`,
channel waits, blocking cells and synchronous file APIs are rejected inside a
lock body, including through helpers, dynamic dispatch and imports. Console output and reviewed nonblocking
Rust calls are allowed. See the [lock example](../example/scheduler_aware_lock.wi).

A helper that sometimes waits is allowed when known arguments select a
non-waiting path, such as `receive_if(channel, false)`. Boolean guards and
payload-free enum variants keep this information through forwarding helpers,
immutable aliases, callbacks and captured or returned closures. Every possible
callback or dispatch target must be safe. Unknown arguments, possible mutation,
reference escape and unresolved targets remain conservative. Evaluating an
argument or condition can still wait even when the selected helper path does
not. See the [non-waiting argument example](../example/lock_nonwaiting_argument.wi).

Captured values also survive reads from fresh arrays and memberwise objects
whose uses are limited to field or element reads. Escaping aliases, writes and
reference arguments invalidate these storage facts. Conditional choices and
`match` expressions preserve every feasible target; a safe alternative does not
hide a waiting one. Imported indirect calls retain their arguments while later
modules supply function values, and their diagnostics are finalized after that
discovery completes.

Rejections identify the selected waiting path and, when a safe alternative is
proved, suggest an argument value. Summaries are shared across calls, with at
most 63 specialized environments and one conservative all-unknown environment
per function. Callable unions larger than 64 targets and active recursive
applications remain conservative. Advice searches at most eight argument
positions and eight typed alternatives each; no suggestion does not imply that
no safe argument exists.

<a id="effect-contracts-declare-the-property-on-any-function"></a>

**Effect contracts.** `no_block` excludes blocking, `no_suspend` excludes
suspension and `no_wait` excludes both. `no_panic` excludes language faults,
`no_alloc` excludes Willow allocation and `no_io` excludes external access.
Each covers called functions too, and an override can't weaken an inherited
contract. `no_alloc` doesn't cover allocation for panic reports or runtime
bookkeeping, `no_io` isn't an OS sandbox, and `no_panic` doesn't cover running
out of memory. See [contract examples](../example/effect_contracts.wi),
[I/O examples](../example/io_contracts.wi) and
[tests](../tests/effect_contracts.rs).

### Optional positive interaction bounds

Write `uses { ... }` after an explicit return type on a function, method,
interface method, or function type:

```willow
effect db;
fn lookup(id: i64) -> i64 uses { db } { return id; }
fn increment(x: i64) -> i64 uses {} { return x + 1; }
class Hook {
    pub f: fn(i64) -> i64 uses {};
    pub fn fire(self, x: i64) -> i64 uses {} { return (self.f)(x); }
}
fn apply(f: fn(i64) -> i64, x: i64) -> i64 uses { | f } {
    return f(x);
}
```

The built-in names are `console`, `fs_read`, `fs_write`, `net`, `process`, and
`other_io`; `io` admits all six. `effect db;` declares an application marker.
Export it with `pub effect db;`, then use module or item imports with the usual
visibility rules. Unknown names are errors. `uses` and `effect` remain valid
variable and function names.

A declaration is a checked ceiling and the promise exposed to callers. Even
an empty body declared `uses { console }` contributes `console`. A body that
exceeds its ceiling is rejected with an effect path. A bounded callable field
is checked from its type independently of values constructed elsewhere; a value
that exceeds the bound is rejected where it is supplied. A smaller callable
bound can widen to a larger one or to an unrestricted type. Mutable containers
preserve exact element bounds. Callable parameters are contravariant and
results covariant, including nested callable types.

An inferred callback value is evidence about that value, not a permanent bound
on mutable storage. An unannotated callback stored in a class, array, map, or
lock payload remains unrestricted when read later. Write an explicit callable
bound on the storage type when later code needs that promise. Local assignments
and branch or loop joins retain possible value origins; a definite overwrite
replaces the earlier local value.

Future callback parameters also need declared bounds. Inferring a generic type
from one quiet function does not prove that every later argument to a returned
callback is quiet. Such future domains discard value-specific inferred origins;
explicit `uses` clauses remain. Ordinary generic identity/selection of values
retains their possible origins. Captured mutable values are conservative across
possible writes, including escaped callbacks and loop iterations.

An omitted declaration keeps ordinary inference; an omitted function-type bound
admits unrestricted interactions. Neither omission means empty. `uses {}`
excludes external interactions and application markers, but **does not promise
absence of panic, allocation, blocking, or suspension**. Keep `no_panic`,
`no_alloc`, `no_block`, `no_suspend`, or `no_wait` for those separate guarantees.
`@pure` additionally restricts mutable state and is stronger than `uses {}`.
`@effects(no_io)` prohibits built-in I/O; `@effects(no_db)` prohibits the named
marker. Positive bounds state all permitted interactions. Contradictory positive
and negative promises are rejected.

The part after `|` names callable parameters whose interactions are added for
each invocation. `apply(lookup, 1)` contributes `db`; `apply(increment, 1)`
contributes none. A listed parameter contributes even if the current body does
not invoke it. Parameter identity is positional, so renaming an override's
parameter preserves its contract. Unknown targets cannot establish a finite
bound or a named prohibition.

A bound belongs to the nearest callable return type. In
`fn make() -> fn(i64) -> i64 uses { console }`, it belongs to the returned
function. To bound `make`, group that return type:
`fn make() -> (fn(i64) -> i64) uses {}`. To bound both, write
`fn make() -> (fn(i64) -> i64 uses { console }) uses {}`.
Bounds precede `where`, `requires`, and `ensures`.

These annotations are compile-time metadata and add no runtime effect dispatch.
`effects`, `impact`, and `verify-edit` expose named interactions and declared
bounds in text and JSON. Review widening and removal as well as implementation
changes; `verify-edit --fail-on effect-growth` and `--fail-on contract-removal`
can reject them.

A marker asserts which application entry points perform an interaction. The
compiler **cannot detect a missing marker**, infer database work from SQL text,
or recover a deleted assertion from the current program. Mark the entry points
and review annotation removal. Operation-bearing effect declarations and effect
handlers are not part of this feature.

See the runnable [positive bounds example](../example/positive_effect_bounds.wi).

<a id="e2607-a-bug-finder-for-some-permanent-waits"></a>

**Permanent waits (E2607).** [E2607](../src/semantic/permanent_wait.rs)
reports some permanent waits in simple straight-line code. It is a bug finder:
a program without E2607 can still hang. See the
[supported and unsupported cases](../src/semantic/permanent_wait/tests.rs).

## Contracts and proofs

<a id="verified-prove-a-contract-with-z3"></a>

**`@verified`** implies purity and proves a function's contracts with Z3. It
supports integers, bool, char, String equality and byte length, frozen arrays
and immutable data. Other String methods aren't supported yet. Unsupported code
and failed proofs are compile errors. Install Z3 4.15.4 and put `z3` on PATH,
or set `WILLOW_Z3`. See [the proof example](../example/static_verification.wi),
[strings](../example/verified_strings.wi), [immutable data](../example/verified_data.wi),
[loops](../example/verified_loops.wi) and
[no-panic proofs](../example/proven_no_panic.wi).

Proofs also apply when a pure function runs inside a task. All functions use
`fn`; the former `async fn` and `await` syntax has been removed. An ordinary
call completes in the current task, and a proved callee contributes its contract
to the caller's proof. See [verified task calls](../example/verified_tasks.wi).
`spawn` and task joins belong outside the pure function. Sleep, clocks, channels,
select, locks and waiting on a `Task` parameter are rejected with E2610 under
plain `@verified`. The separate `@verified(heap)` mode supports its documented
local lock invariants and closed, nonrecursive, nongeneric owned records.
For `@sending` record parameters, `ensures` reads fields after the body;
`old(expression)` reads their entry values. Void-returning functions can prove
these postconditions too. See [the runnable entry-state example](../example/verified_heap_entry_state.wi).

`old` is allowed only in `ensures`, never in a body, `requires`, or loop invariant.
Its argument may read entry parameters, fields, scalar arithmetic, and supported
pure verified calls. It must produce an integer, bool, char or String; whole mutable objects,
nested `old`, `result`, and local or quantifier bindings are rejected. Each
occurrence evaluates once after the runtime precondition checks and before the
body, including occurrences inside short-circuited postconditions. Arithmetic
safety applies at entry and exit. For example, incrementing an i64 counter needs
an upper-bound precondition. Caller proofs instantiate a callee's entry snapshot
at the call, and contract comparison includes distinct entry and exit states.
Passing an owned record onward consumes its frame: later field observations,
including a caller postcondition, are unsupported. Entry captures and scalar
results remain available. A declared ordinary function named `old` still works
outside postconditions; within `ensures`, `old(...)` denotes the entry operator.

Proofs check arithmetic and callee preconditions, and loops need the supported
invariant/termination evidence. They do not promise that a scheduler runs a task
to completion or that another task will not cancel it. Runtime contract checks
remain active, including for callers that do not satisfy a proved function's
preconditions. Contract comparison and `contracts.lock` include these functions
just like other verified functions.

A failed proof points at the clause that failed. Replacing `non_negative`'s
body in [this example](../example/verification_diagnostics.wi) with `return x;`
gives:

```text
error[E2630]: @verified `non_negative`: COUNTEREXAMPLE: ensures truth: sat; candidate inputs x = -1; result = -1
```

The label points at `result >= 0`. Inputs use source names and Willow values
such as `[-3]`, `new Point(-4)` and `Choice::Yes(-6)`; records built by
explicit constructors are shown as `Point { x: -4 }`. The values come from the
solver, so with loops or abstracted calls they may not reproduce the failure
when run. `UNKNOWN` also fails the proof.

The same diagnostics are available as structured JSON for tools. See the
[AI toolchain protocol](../protocol/ai_toolchain/README.md) for output formats.

<a id="pure-and-run-time-contracts"></a>

**`@effects(pure)`** forbids any interaction beyond arguments and results,
including reads of mutable heap data and calls to unknown functions. It
combines with other effects, as in `@effects(pure, no_panic)`. Purity alone
allows panics and allocation. Impure bodies are rejected with E2610, also under
`@verified` alone. `@pure` is an alias, and repeating a contract has no extra
effect. An override that lists its effects must keep inherited purity (E2611);
an override without a list inherits it.

**`requires` / `ensures`** are checked at run time in debug and release builds
and raise recoverable panics. See [pure functions](../example/pure_functions.wi)
and [runtime contract cases](../tests/regressions/runtime_contracts.wi).

## Locks

<a id="e2605-nested-locks-follow-one-acyclic-order"></a>

**Nested locks (E2605)** follow one project-wide order and can't reacquire a
held lock. Locks the compiler can't tell apart, such as two parameters of the
same lock type, can't be nested. Locks are released on every exit, panic and
cancellation; writes are not rolled back. See [ordered locks](../example/ordered_locks.wi),
[parent/child locks](../example/parent_child_locks.wi) and
[tests](../tests/integration/concurrency/ordered_locks.rs).

<a id="acquiring-multiple-locks"></a>

**Group locks**, such as `lock from as mut debit, to as mut credit { ... }`,
acquire their members in runtime identity order. If one is taken, the group
releases the others before parking. Duplicate handles are rejected. Group
acquisition isn't fair, so a group can starve. See the
[implementation](../crates/willow_runtime/src/lock_group.rs).

**Hand-over-hand traversal** uses `lock walk cursor as node { ... }`, where
`cursor` is a local `Mutex<T>` variable. Set `cursor` to the next node in the
body. At the end of each iteration, the walk takes the next lock before
releasing the current one. `break` ends the walk; `return`, panic and
cancellation release the held lock. Body `defer`s run at the end of each
iteration.

The first lock is waited for normally. Each handover tries once: if the next
lock is taken, or the cursor points back at the held node, the walk panics.
Two walks in opposite directions therefore can't deadlock. In a longer cycle
the walk can revisit an earlier node, so the program decides when to stop. At
most two locks are held during a handover and one while the body runs.
Nesting a walk and another lock is rejected by E2605. See the
[linked-list example](../example/lock_coupling.wi).

<a id="runtime-channelawait-deadlock-detection"></a>

## Runtime channel/join deadlock detection

When an unfinished `main` and all of its tasks are suspended on channel
operations, task joins or `select`, and nothing else can wake them (no runnable
task, timer, I/O waiter or blocking operation), the runtime prints
`runtime deadlock` with a wait witness and exits with status 1. This covers
empty receives, full bounded sends, channel cycles and join chains.

```text
runtime deadlock: task 1 (main) blocked on await; no runnable task or wake source remains
witness (registered waits; select entries are alternatives):
  task 1 (main) blocked on await
    await -> task 2
  task 2 (receiver) blocked on channel/select
    RecvWait -> channel 0x1234
```

The report follows task joins from `main` and lists the tasks and channel
operations involved. It includes task names and spawn sites to help locate
the wait in source code.

Pending timers, I/O and blocking calls prevent this check from firing.
Returning from `main` does not wait for detached tasks. See the
[channel protocol example](../example/channel_wait_protocol.wi).

Not detected:

- Some tasks are stuck while another keeps running, or keeps a timer, I/O
  registration or blocking call outstanding.
- An external peer never answers, a system call never returns, native code
  breaks its declared effects, or the program livelocks.
- Nested native scheduler drives and native blocking paths.
- Detached tasks still blocked after main returns.

See the [deadlock tests](../tests/integration/concurrency/async_deadlock.rs) for examples.

<a id="current-boundaries"></a>

## Current limits

- The checks cover Willow code. Rust adapters, native threads and native memory
  aren't analyzed; Rust effect declarations are trusted.
- The checks don't prove termination, fair scheduling, freedom from every data
  race or freedom from deadlock outside locks.
- Conservative analysis can reject correct programs.

### Channel constructor type arguments

Use `Channel<i64>::new()` for an unbuffered channel or
`Channel<i64>::with_capacity(2)` for a buffered channel. The element type can
also come from context: `let ch: Channel<i64> = Channel::new();`, a function
parameter, or a return type. Without such context, omitted type arguments
produce an error at the constructor; a later `send` does not infer the type.
Write the type explicitly instead. `Channel::bounded` is not an associated
function; use `with_capacity`.

Generic constructors need concrete type information. Array constructors accept
an explicit element type or contextual annotation; empty array literals can
infer from later writes. Map bindings can infer from an insertion. Lock and
cell constructors infer from their initial value. Unresolved types are errors,
not an implicit request for `void` elements.

Generic instances that differ only in interaction bounds share executable code
and runtime type identity. Their static fields also share storage, so every
view of a static field must have the same full type, including nested callback
bounds. For example, two instances cannot expose the same static `Array<T>` as
both an array of `fn() -> void uses {}` and an array of
`fn() -> void uses {console}`. Use one common static field type, or put that
storage in instance fields. Ordinary generic instances with different runtime
payload types keep their existing behavior.
