# Willow

[![Status: experimental](https://img.shields.io/badge/status-experimental-orange)](https://github.com/lechatthecat/willow)
[![Release](https://img.shields.io/github/v/release/lechatthecat/willow)](https://github.com/lechatthecat/willow/releases/latest)
[![CI](https://github.com/lechatthecat/willow/actions/workflows/ci.yml/badge.svg)](https://github.com/lechatthecat/willow/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

**Willow is a programming language whose compiler tells you what a change does to the rest of the program.**

Add a line to one function, and `willow verify-edit` lists every function
whose behavior changed with it: which ones now do I/O, allocate, wait or may
panic. Nothing has to be annotated first. When something must not change, you
can write that down, and the build fails when an edit breaks it.

Underneath, Willow is a statically typed, garbage-collected language with
Go-style lightweight tasks, compiled to native code through
[Cranelift](https://cranelift.dev/). It is experimental and not ready for
production use.

## One line in the diff, three functions changed

A small program:

```willow
fn score(x: i64) -> i64 {
    x * x + 1
}

fn total(n: i64) -> i64 {
    let mut sum = 0;
    for i in 0..n { sum = sum + score(i); }
    sum
}

fn main() {
    println(total(10));
}
```

A debug print goes into `score`:

```diff
 fn score(x: i64) -> i64 {
+    println("score", x);
     x * x + 1
 }
```

`verify-edit` compares the program before and after the edit:

```text
$ willow verify-edit --base HEAD --entry main.wi --fail-on effect-growth
Semantic verification: complete
main.wi::function::main: exact
  Effects added: may-allocate; removed: none
main.wi::function::score: exact
  Effects added: may-allocate, may-io; removed: none
main.wi::function::total: exact
  Effects added: may-allocate, may-io; removed: none
Contract violations: 0; policy violations: 3
$ echo $?
1
```

`score` now prints, so it does I/O and allocates. `total` calls it in a loop,
so it does too. `main` already printed, so it only gains the allocation. The
diff never mentions `total` or `main`.

Scripts and agents read the exit code:

| Exit | Meaning |
|---:|---|
| 0 | Verification complete, no policy violations |
| 1 | Contract or requested policy violations |
| 2 | The command failed |
| 3 | Evidence incomplete — never treat this as success |

This is useful in any code review. It matters most when the change comes from
a coding agent, which can run the check itself and fix the edit before a person
looks at it.

## The same check in a parallel search

In a parallel chess search, the evaluation function runs on every node of
every search task. Someone adds a debug print to it:

```diff
     pub fn eval(self) -> i64 {
         ...
+        println("eval", score);
         score * self.side
     }
```

`verify-edit` reports:

```text
$ willow verify-edit --base HEAD --entry main.wi --fail-on effect-growth
Semantic verification: complete
main.wi::method::Pos::eval: exact
  Effects added: may-allocate, may-io; removed: none
main.wi::function::negamax: exact
  Effects added: may-io; removed: none
main.wi::function::search_parallel: exact
  Effects added: may-io; removed: none
...
Contract violations: 0; policy violations: 8
$ echo $?
1
```

The evaluation function now does I/O and allocates, and so does everything
that calls it, including the search tasks it spawns. Eight functions changed;
the diff shows one.

## Declare what must not change

Some properties should hold no matter who edits the code next. The evaluation
function of the chess search above must not wait, do I/O or allocate. Say so:

```willow
@effects(no_block, no_io, no_alloc)
fn piece_value(p: i64) -> i64 { ... }

class Pos {
    @effects(no_block, no_io, no_alloc)
    pub fn eval(self) -> i64 {
        ...
        let mut v = piece_value(p);
        ...
        score * self.side
    }
}
```

Now the same debug print doesn't compile:

```text
error[E2610]: effect contract `no_io` violated by `Pos::eval`
 --> main.wi:213:9
    |
191 |     @effects(no_block, no_io, no_alloc)
    |     ------------------------ effect contract declared here
...
213 |         println("eval", score);
    |         ^^^^^^^ root operation `$output::println`
    |
note: certainty: compiler-proven; call chain: Pos::eval -> $output::println
```

`no_alloc` and `no_block` fail too. The contract holds through calls: an
allocation added two levels down, inside `piece_value`, is reported against
`eval` as well, with the call that reaches it:

```text
error[E2610]: effect contract `no_alloc` violated by `Pos::eval`
 --> main.wi:19:37
    |
 19 |     if a == 6 { let t: Array<i64> = [20000]; return t[0]; }
    |                                     ^ root operation `allocation`
...
191 |     @effects(no_block, no_io, no_alloc)
    |     ---------------------------------- effect contract declared here
...
200 |             let mut v = piece_value(p);
    |                         ----------- `Pos::eval` calls `piece_value`
    |
note: certainty: compiler-proven; call chain: Pos::eval -> piece_value -> allocation
```

Whoever edits `eval` next doesn't need to know why the rule exists. To break
it, they have to delete the contract: a one-line change a reviewer can't miss,
and one `verify-edit` reports as `Contract removed`. Available contracts
include `no_block`, `no_suspend`, `no_alloc`, `no_io` and `no_panic`; see
[effect contracts](guide/concurrency.md#effect-contracts-declare-the-property-on-any-function).

## The loop: ask, edit, check, verify

```text
  declare ─▶ @effects(no_block, no_io, no_alloc)  what must stay true, in the code
     │
  write ───▶ willow check         rejects edits that break it, with the call chain
     ▲           │
     │           ▼
     │       willow effects/impact  what may this wait on, allocate, panic? who calls it?
     │           │
     │           ▼
     └────── willow verify-edit     what did this edit change? (exit 0 / 1 / 2 / 3)
```

Ordinary compilers stop at "it compiles". Waiting inside a lock, a debug
print that now runs on every node of a parallel search — those usually wait
for a human reviewer, or for production. In Willow they fail the build or the
verification, so the agent's trial-and-error loop runs to the end without a
human in it, and the human reviews the one line that states the intent
instead of every line that might break it.

Willow's semantic CLI runs on the same frontend and query database as
`willow build`. What it tells an agent and what the compiler does can't
disagree.

**1. Ask before editing.** `willow effects` reports what a function may do,
with a witness location for each effect:

```text
$ willow effects main --source example/effect_states.wi
effects main: ok
Symbol: effect_states::main (function)
effect_states.wi:10:4
may-block: may at effect_states.wi:11:5
may-panic: may at effect_states.wi:8:36
may-io: may at effect_states.wi:11:5
```

The default omits absent effects. `--explain` restores full evidence, including
absent states, the `no_panic` proof status, bounds and witness chains.
`--verbose` alone restores the former compact-evidence view, including absent
states, `no_panic`, unknown-cause details and builtin paths, and includes
non-allocating builtins. Add `--all` to either detail mode to remove evidence caps.

`willow impact` lists the callers and callees an edit can reach, and
`willow refs` finds every reference the compiler resolved — not every line
that happens to contain the same name.

**2. Edit by symbol, not by text.** `willow rename` resolves the symbol,
prepares the edit, validates it and applies it atomically:

```sh
willow rename main::total sum --dry-run --diff   # inspect
willow rename main::total sum                    # apply
```

Commands that propose a change return a transaction tied to the source
revision they analyzed. If the files changed in between, the edit is refused
instead of being applied to code the analysis never saw.

**3. Check.** Suppose the agent moves `audit` inside a lock:

```willow
fn audit(ch: Channel<i64>) { let v = ch.recv(); }

fn handle(balance: Mutex<i64>, ch: Channel<i64>) {
    lock balance as mut value {
        audit(ch);
        value = value + 5;
    }
}
```

The compiler traces the wait back to its cause:

```text
error[E2604]: cannot call a waiting helper while holding a Willow lock
 --> main.wi:4:9
  |
1 | fn audit(ch: Channel<i64>) { let v = ch.recv(); }
  |                                         ---- `Channel.recv` causes this transitive effect
...
4 |         audit(ch);
  |         ^^^^^ `audit` may suspend the task before returning
  |
help: move the helper call outside the critical section
```

The same diagnostic as an event stream, for the agent:

```sh
willow check main.wi --format ndjson
```

```json
{"code":"E2604","message":"cannot call a waiting helper while holding a Willow lock",
 "labels":[{"kind":"Primary","message":"`audit` may suspend the task before returning",
            "path":"main.wi","span":{"line":4,"col":9}},
           {"kind":"Secondary","message":"`Channel.recv` causes this transitive effect",
            "path":"main.wi","span":{"line":1,"col":41}}],
 "helps":["move the helper call outside the critical section"], ...}
```

**4. Verify the whole edit.** Before handing the change back, the agent runs
`willow verify-edit --base BASE --format json` against the commit it started
from. Effects that grew, contracts that changed and guarantees that were lost
are reported per function. `--fail-on effect-growth` turns growth into a
failure. Default text is a short summary; `--explain` restores full human
detail (the complete pretty-printed report for `--schema v4`).

**Set your agent up.** `willow agent instructions claude` (or `codex`) prints
the startup set, under 3 KB. `willow init` creates it in `AGENTS.md` and
`CLAUDE.md`; `willow agent sync` refreshes existing managed blocks while
preserving user text. Request details with `--topic navigation`, `effects`,
`verification`, `parallel` or `protocol`, or use `--topic all` for everything.
For example: `willow agent instructions claude --topic effects`.
See the [semantic CLI guide](guide/semantic-cli.md).

## The semantic CLI

```sh
willow overview                # modules, types and functions, one screen
willow effects main::handle    # may it wait, allocate, panic? and where
willow refs    main::handle    # every reference, resolved by the compiler
willow impact  main::handle    # callers and callees an edit can reach
willow type    src/main.wi:12:9  # the inferred type at a position
willow rename  main::total sum --dry-run --diff
willow check   --format ndjson # diagnostics with causes and fixes
willow verify-edit --base HEAD --fail-on effect-growth  # what an edit changed
willow suggest parallel main   # calls that can provably run in parallel
```

Every command has a versioned JSON / NDJSON schema and documented exit codes.
Agents read the schema, never the human text.

## Why an agent can trust it

An agent edits code it has only partly read. Willow is designed so that a
wrong edit fails loudly instead of compiling quietly:

- **The compiler follows effects through calls.** A helper that waits three
  calls deep is still a waiting helper — including through function pointers
  and interface methods.
- **Unknown means no.** When an analysis can't prove something, Willow rejects
  or reports `UNKNOWN` — it never reports "safe" or "proven" on a guess.
- **One frontend for everything.** Queries, edits and builds share one
  frontend and one cache.
- **Stable machine output.** Versioned schemas, documented exit codes,
  coverage and truncation reported with every answer, so "not found" and
  "not checked" are never confused.

## What the compiler rejects

None of these need annotations.

| Code | Rule |
|---|---|
| [E2604](guide/concurrency.md#e2604-a-lock-body-never-waits) | A `lock` body never waits, including inside the functions it calls — direct calls, function pointers, interface methods. |
| [E2605](guide/concurrency.md#e2605-nested-locks-follow-one-acyclic-order) | Locks that could be taken in opposite orders, or taken again while held. |
| [E2402](guide/concurrency.md#e2402-async-calls-capture-only-shareable-or-exclusively-lent-values) | A non-`Sync` value can't be lent to a spawned task, including through a field of another object. |
| [E2408](guide/concurrency.md#concurrency-rules) | A value protected by a `Mutex` can't be stored outside its lock scope. |
| E1706 | A local can't be lent mutably to a task while another task still borrows it. |
| E1708 | A task holding a borrow must be joined in the block that lent it. |

Both of these wait while holding a lock. Code like this usually compiles and
then hangs at run time; Willow finds both waits, including the one hidden
inside `audit`:

```willow
fn audit(ch: Channel<i64>) { let v = ch.recv(); }

fn handle(balance: Mutex<i64>, ch: Channel<i64>) {
    lock balance as mut value {
        audit(ch);
    }
}

fn deposit(balance: Mutex<i64>, ch: Channel<i64>) {
    lock balance as mut value {
        ch.send(5);
    }
}
```

```text
error[E2604]: cannot suspend or block while holding a Willow lock
 --> main.wi:11:12
   |
11 |         ch.send(5);
   |            ^^^^ `Channel.send` suspends the task inside the critical section

error[E2604]: cannot call a waiting helper while holding a Willow lock
 --> main.wi:5:9
  |
1 | fn audit(ch: Channel<i64>) { let v = ch.recv(); }
  |                                         ---- `Channel.recv` causes this transitive effect
...
5 |         audit(ch);
  |         ^^^^^ `audit` may suspend the task before returning
```

At run time, if `main` and all its tasks are stuck on channels or joins, the
program prints which tasks wait on what and exits
([deadlock detection](guide/concurrency.md#runtime-channeljoin-deadlock-detection)).
Integer overflow, division overflow and out-of-bounds access panic with a
source location.

## What's new here

Willow's parts are not new on their own. Effect systems, lock-order
checking and compiler databases all exist in research and in tools.
What Willow changes is where they live: in an ordinary Go-style language,
on by default, with no annotations to write — and exposed to agents as an API.

- **Effects are inferred, then followed through every call.** You never
  write `async`, effect rows or `throws`. The compiler still knows which
  functions may wait, allocate or panic, and points at the line that
  causes it, however deep it is.
- **Edits are judged by what they change.** `verify-edit` compares effects
  and contracts between two revisions, function by function.
- **Tasks can borrow your locals.** Pass `&x` to a spawned task the way
  you'd pass it to a function. The compiler makes sure the task is joined
  before `x` goes out of scope, and that no two tasks write to it at once.
- **Proofs fail with an input.** When a `@verified` contract can't be
  proved, Z3's counterexample is in the error, so an agent can fix the code
  on the next try.

## Lend locals to tasks

A spawned task can borrow a local variable. A `TaskScope` joins its tasks
before the block ends, so the borrow can't outlive the variable:

```willow
fn add_all(total: &mut i64, n: i64) {
    for i in 0..n { total = total + i; }
}

fn main() {
    let mut a = 0;
    let mut b = 0;
    let scope = TaskScope::new();
    scope.add(spawn add_all(&mut a, 1000));
    scope.add(spawn add_all(&mut b, 2000));
    scope.finish().join();
    println(a + b); // 2498500
}
```

Lend `a` to both tasks instead and the program doesn't compile:

```text
error[E1706]: cannot pass `a` while it aliases a mutable reference
 --> main.wi:9:29
  |
8 |     scope.add(spawn add_all(&mut a, 1000));
  |                             ------ task borrowing this place has not been joined
9 |     scope.add(spawn add_all(&mut a, 2000));
  |                             ^^^^^^ same place aliases an outstanding task borrow
  |
help: join the earlier task before borrowing this place again
```

Returning a borrowing task from the function that lent the value fails
with E1708. See the
[runnable example](example/async_scoped_borrow.wi).

## Prove contracts with Z3

Mark a function `@verified` and its contract is proved at compile time, with
Z3. `@effects(no_panic)` also proves that no overflow, division or bounds check
can fail. When a proof fails, the error carries a concrete counterexample —
exactly what an agent needs to fix the code on the next try.

Install Z3 with `python -m pip install z3-solver==4.15.4.0`; put `z3` on `PATH` or set `WILLOW_Z3` to its executable path.

A binary search, proved to stay in bounds, never overflow and always stop:

```willow
@effects(no_panic)
@verified
fn lower_bound(a: FrozenArray<i64>, key: i64) -> i64
    ensures result >= 0 && result <= a.len()
{
    let mut lo = 0;
    let mut hi = a.len();
    while lo < hi
        invariant lo >= 0 && lo <= hi && hi <= a.len()
        variant hi - lo
    {
        let mid = lo + (hi - lo) / 2;
        if a[mid] < key { lo = mid + 1; } else { hi = mid; }
    }
    return lo;
}
```

Write the midpoint the textbook way, `(lo + hi) / 2`, and the proof fails:

```text
error[E2630]: @verified `lower_bound`: COUNTEREXAMPLE: body safety and termination: sat;
candidate inputs a = [8, 8, 8, …, 8, … (length = 4611686018427402585)]; key = 0
 --> main.wi:12:20
   |
12 |         let mid = (lo + hi) / 2;
   |                    ^^^^^^^ failed overflow safety
```

This is the overflow that sat in the JDK's `Arrays.binarySearch` for nine
years. Write `lo = mid` instead of `lo = mid + 1`, and the loop can stop
making progress — Z3 finds an input where it does:

```text
error[E2630]: @verified `lower_bound`: COUNTEREXAMPLE: body safety and termination: sat;
candidate inputs a = [8, 8, 8, …, 8, … (length = 15922)]; key = 0
 --> main.wi:10:17
   |
10 |         variant hi - lo
   |                 ^^^^^^^ failed variant decrease
```

The same fragment proves loop results (`sum_to(n) * 2 == n * (n + 1)`),
clamping and range properties, and quantified facts over frozen arrays such as
"no element is larger than the result", with `forall(0, a.len(), |k| ...)` in
`requires` and loop invariants.

Loops take `invariant` and `variant`. Outside the supported fragment —
recursion, mutable arrays in contracts, calls to functions that aren't `@pure`
— the result is `UNKNOWN` and the build fails. A proof is never accepted on
partial evidence. See
[`@verified`](guide/concurrency.md#verified-prove-a-contract-with-z3), and
[`contract_repair.wi`](example/contract_repair.wi) for a small exercise in
fixing a function from its counterexample.

Other contracts:

- [`@effects(no_block, no_alloc, no_panic, ...)`](guide/concurrency.md#effect-contracts-declare-the-property-on-any-function):
  the function and everything it calls lacks these effects.
- [`requires` / `ensures`](guide/concurrency.md#pure-and-run-time-contracts)
  without `@verified`: checked at run time.

When contracts change, `verify-edit --schema v4 --protected-base COMMIT`
reports lost guarantees and counterexamples against an approved commit.

## Parallel work

`willow parallel` shows the dependency graph inside a function.
`willow suggest parallel` finds adjacent calls it can prove safe to overlap
with `spawn` / `join`, and prepares the rewrite as a revision-bound edit.
Only rewrites with a proof are offered. For everything else, both commands
report what blocks the rewrite and why, so the agent can see whether a
small change would unlock it. See
[finding parallel work](guide/semantic-cli.md#find-work-that-can-run-in-parallel).

For data-parallel loops, `std::parallel::map` splits work across the
scheduler's workers and keeps the source order:

```willow
let squared = parallel::map(values.freeze(), |v| v * v);
println(squared.join().to_string());
```

## A taste of Willow

```willow
fn square(x: i64) -> i64 { x * x }

fn deposit(balance: Mutex<i64>, amount: i64) {
    lock balance as mut value {
        value = value + amount;
    }
}

fn main() {
    let a = spawn square(3); // runs alongside main
    let b = square(4);       // ordinary call, same task
    println(a.join() + b);   // 25

    let balance = Mutex::new(100);
    deposit(balance, 5);
    lock balance as value { println(value); } // 105
}
```

There is no `async` / `await`. Any function can wait, `spawn` starts a task,
and the compiler tracks which functions may wait. Tasks are preempted, so a
CPU-bound loop can't starve the others. More in the
[language reference](guide/language.md) and the
[runnable examples](example/README.md).

## Try Willow

Download a [prebuilt release](https://github.com/lechatthecat/willow/releases/latest)
for Linux x86_64, macOS arm64 or Windows x86_64 and keep its `bin/` and
`lib/` directories together. Linking needs a system C toolchain. Rust is
needed only for Rust interop. Releases include checksums. `@verified` needs
[Z3](https://github.com/Z3Prover/z3) 4.15.4 on `PATH`.

```sh
willow --version
willow init hello
cd hello
willow run
willow agent sync    # teach your coding agent the semantic CLI
```

To build from source (Rust 1.96+):

```sh
git clone https://github.com/lechatthecat/willow.git
cd willow
cargo build --release
./target/release/willow --version
```

<details>
<summary>Runtime archive, rebuilding the runtime, and debugging</summary>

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

Debug a source program with `willow debug src/main.wi`. This builds native debug
information and a source map, then starts GDB (or LLDB on macOS) stopped at the
first statement of `main`. Install GDB or LLDB and use `--debugger gdb|lldb` to
select it. Commands include `break`, `step`, `next`, `continue`, `backtrace`,
`locals`, and `print variable`. `willow run --debug` runs directly without a
debugger. `--batch --command 'continue'` runs a scripted session; repeat
`--command` for more commands and pass program arguments after `--`.
The command returns the debugger's exit status. Native debug builds retain
source variable storage; aggregate values expose their runtime representation.
Windows MSVC builds do not keep DWARF yet, so source debugging needs Linux or macOS.

</details>

See [installation and toolchain requirements](RELEASE_README.md).

## One frontend for the build and the tools

In Rust and Go, the language server has its own analysis next to the compiler:

```mermaid
%%{init: {'flowchart': {'subGraphTitleMargin': {'top': 4, 'bottom': 28}}}}%%
flowchart TD
    src[Source] --> cfe
    src --> lfe
    subgraph cfe["Compiler<br/>rustc / types2"]
        ctc["Type checking<br/>and borrow checks"]
    end
    subgraph lfe["Language server<br/>rust-analyzer / gopls"]
        ltc["Own parsing,<br/>name resolution<br/>and type inference"]
    end
    cfe --> cg[Code generation] --> bin[Native binary]
    lfe --> ide[Editor or coding agent]
```

In Willow, one frontend serves both the build and the semantic CLI:

```mermaid
flowchart TD
    src[Willow source] --> fe
    subgraph fe[Shared compiler frontend]
        tc[Type checking]
        cc[Concurrency checks]
        ea[Effect analysis]
        cv[Contract verification]
        db[(Compiler DB)]
    end
    fe --> cg[Code generation] --> bin[Native binary]
    fe --> cli[Semantic CLI] --> agent[Coding agent]
```

### Managing the compiler daemon

`willow check` starts one local daemon per canonical query cache. Subsequent
checks and `willow effects` reuse checked functions after verifying source
contents and import resolution. With a compatible daemon already running,
`build` and the compilation phase of `run` can send a changed function and its
checked facts. Compilation continues locally if the daemon is busy or unavailable.
Changes to declarations, specializations or project structure can require a fresh
check. Set `WILLOW_COMPILER_OWNER=0` to disable the daemon.

Each command that needs a solver proof runs verification with the invoking
client's configured solver. Keep the solver installation, wrappers and search
path stable during that invocation. A later command reruns the obligations,
including after a successful check. A missing solver or an unknown result
prevents proof success. The daemon can reuse independent frontend work, but
projects requiring solver proofs skip the optional build and run transfer.

Run `willow daemon stop` from a project to release its daemon, or
`willow daemon stop --all` to release all of your Willow daemons.
Requests already running finish first. The next check can restart the daemon.

The idle timeout defaults to 30 minutes. Set `WILLOW_DAEMON_IDLE_SECONDS` to
change it. `WILLOW_DAEMON_MEMORY_MB` sets a shared resident memory target in
MiB (default 1024). When clients specify different targets, the lowest active
target applies. The daemon samples memory after requests and periodically
releases the least recently used idle projects first. Active work can temporarily
exceed the target. Linux and Windows reclaim idle memory when available memory
falls below 5% of physical memory or 512 MiB, whichever is smaller. Linux also
checks the cgroup v2 limit. macOS uses the system memory pressure warning.
Private leases in `~/.willow-owners-v1` identify live daemons across projects.

## Rust interop

Put Rust code in `src/native.rs`, write `import native;`, and call
`native::add(20, 22)`. Cargo crates go under `[rust-dependencies]`. The
standard library is still small, so this is how Willow reaches existing
crates. See [Rust interop](guide/runtime.md#rust-interop).

### HTTP and JSON API server examples

- [HTTPS JSON echo server](example/https_api/README.md): a local `POST /echo`
  server and client. Willow Tasks handle socket I/O, routing and JSON; Rust
  interop supplies rustls TLS and httparse HTTP framing. Start here: the guide
  includes a single OpenSSL command to generate a temporary localhost certificate
  and the `willow run` command. The demo prints the echoed JSON and exits.
- [PostgreSQL-backed HTTPS API](example/postgres_api/README.md): extends the
  server example with parameterized PostgreSQL queries through Rust interop.
  It reuses the TLS/HTTP bridge and keeps socket I/O in Willow Tasks. Requires
  a TLS-enabled PostgreSQL server, certificates and credentials; the guide
  covers setup, transactions, errors and cancellation.

## Performance

Willow is faster than Go at parking and switching many tasks, and slower on
channel-heavy work. A few cases from the
[full table](guide/benchmarks.md) (8 workers, median of 5 runs):

| Case | Willow (ms) | Go (ms) | Java (ms) |
|---|---:|---:|---:|
| idle_spawn: 100,000 parked tasks | **51.0** | 115.8 | 85.7 |
| yield_switch: 100,000 tasks × 100 yields | **323.0** | 1,441.1 | 573.1 |
| ping_pong: 1,000,000 channel round trips | 455.1 | **173.4** | 794.4 |
| server_sim_c1000: 1,000 conns × 1,000 requests | 202.9 | **79.1** | 337.5 |

A parked task uses 708 bytes (Go 2,738, Java 1,348). Programs can read their
own GC pauses with `gc_pause_count()`, `gc_pause_total_ns()` and
`gc_pause_max_ns()` ([example](example/gc_pause_stats.wi)).

## What is checked, and what is trusted

Every guarantee falls in one of three groups.

**Rejected at compile time.** Waiting inside a lock body, directly or
through calls; lock orders that could cycle; lending non-`Sync` values to
tasks; two tasks borrowing the same local mutably, or a borrowing task
outliving its block; letting a `Mutex`'s contents escape its lock; and, under
`@verified` or `@effects`, a contract or effect the compiler can't prove.

**Rejected as `UNKNOWN`.** When an analysis can't decide, the build fails or
the tool reports `UNKNOWN`. This covers recursion and mutable arrays in
`@verified` contracts, calls to functions that aren't `@pure`, and rewrites
`suggest parallel` can't prove safe. Conservative analysis can therefore
reject correct programs.

**Trusted, not checked.** Rust code, native threads and native memory
aren't analyzed. Rust effect declarations are taken as written; a Rust call
inside a lock needs a reviewed nonblocking declaration.

Outside all three: the checks don't prove termination, fair scheduling, or
freedom from every data race or from deadlock outside locks. Channel and
join deadlocks are detected at run time instead.

## Current limits

- **Embedding hosts:** there is no public API to create, select, drive or destroy
  additional runtimes within a process. Generated programs use the process-default
  runtime. See [embedding](crates/willow_runtime/EMBEDDING.md).
- **Rust interop:** Rust cannot call back into Willow. Classes, closures and raw
  pointers cannot cross the generated bridge; use its supported value types and
  opaque handles. See [Rust interop](guide/runtime.md#rust-interop).
- **Proof coverage:** `@verified` cannot prove recursive calls or mutable-array
  reasoning. Unsupported obligations report `UNKNOWN`; conservative checks can
  reject valid programs. See [contracts and proofs](guide/concurrency.md#contracts-and-proofs).

## Documentation

- [Semantic CLI](guide/semantic-cli.md): queries, edit verification,
  parallelism suggestions, structured edits, query cache
- [Concurrency, contracts and proofs](guide/concurrency.md)
- [Language reference](guide/language.md): syntax, tasks, overflow checks
- [Runtime and Rust interop](guide/runtime.md): runtime installation, task
  stacks, calling Rust
- [Benchmarks](guide/benchmarks.md)
- [Standard library](std/README.md) · [Examples](example/README.md) ·
  [Runtime model tests](formal/README.md) ·
  [Configuration](crates/willow_abi/ENVIRONMENT.md)

MIT licensed. See [LICENSE](LICENSE).
