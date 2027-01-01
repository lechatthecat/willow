# Willow

[![Status: experimental](https://img.shields.io/badge/status-experimental-orange)](https://github.com/lechatthecat/willow)
[![Release](https://img.shields.io/github/v/release/lechatthecat/willow)](https://github.com/lechatthecat/willow/releases/latest)
[![CI](https://github.com/lechatthecat/willow/actions/workflows/ci.yml/badge.svg)](https://github.com/lechatthecat/willow/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

**Willow is a programming language whose compiler tells you what a change does to the rest of the program.**

Add a line to one function, and `willow verify-edit` lists every function
whose behavior changed with it: which ones now do I/O, allocate, wait or may
panic. Nothing has to be annotated first. Properties that must not change can
be declared, and the build fails when an edit breaks them.

Underneath, Willow is a statically typed, garbage-collected language with
Go-style lightweight tasks, compiled to native code through
[Cranelift](https://cranelift.dev/). You write it much like Go or Java, and
you don't need to know about effects to start. It is experimental and not
ready for production use.

![Animation: an agent adds a log line to discount_percent and the tests still pass, but verify-edit reports that two callers changed too. With @effects(no_io) on discounted_price, the build stops with error E2610. Then: functions can wait without async/await, memory is garbage-collected, and message passing is compared with Blood and Koka.](guide/images/willow-intro.gif)

## Why Willow exists

Code written by a coding agent often looks clean and passes its tests. Some
bugs still reach production, because nobody asked the right question in
review. In [one story](https://medium.com/@webdeveloper45/my-best-engineer-refused-to-use-ai-six-months-later-i-took-him-off-our-most-important-project-8076c20faf1f)
([Japanese version](https://capsaicin.site/blog/2026-09-21/)), such a change
could run the same operation twice. An engineer found it by asking: what if it
succeeds, but the ack times out?

I have seen this at work too. A cache for request logs passed its tests and
its review, then kept growing in production. Nobody had asked what happens
when requests come in for paths that don't exist.

I think people should make the judgment calls, but catching a bug shouldn't
depend on who reviews the change that day. So I made Willow, a language for
reviewing code that agents write. The compiler reports what a change affects
and checks the rules you wrote down, which leaves people free to judge the
change itself.

A rule says what must never happen, not what the code does today. You write
it only on the functions you want to protect, and an
[effect rule](#effect-contracts) also covers everything they call. If an
agent deletes or weakens a rule to make the build pass, `verify-edit` can
report that too.

Take a payment. The rule is that an order is never charged twice, and the
compiler looks for a case that breaks it:

![A Willow function charge that checks order.paid before charging, with the contract "ensures order.charges <= 1". The compiler rejects it with error E2630 and the counterexample order = new Order(false, 1).](guide/images/double-charge.png)

The function checks `paid` first, so it looks correct. The compiler still
finds `new Order(false, 1)`: the customer was charged once, but our record
says unpaid. Calling `charge` again would charge them twice. The code says
nothing about timeouts, only that a double charge must not happen.

Contracts like this are optional, and this kind is
[proved with Z3](#prove-contracts-with-z3). The next example needs no
annotations at all.

## One line in the diff, three functions changed

<!-- readme:score-source -->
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

<!-- readme:score-edit -->
```diff
--- a/main.wi
+++ b/main.wi
@@ -1,3 +1,4 @@
 fn score(x: i64) -> i64 {
+    println("score", x);
     x * x + 1
 }
```

Try it from the repository root with Python 3, Git and `willow` on `PATH`
(on Windows, use `python` in place of `python3`):

<!-- readme:score-command -->
```sh
python3 example/verify_edit_demos/run.py score
```

The [runner](example/verify_edit_demos/run.py) copies the [source and patch](example/verify_edit_demos/score/)
into a temporary Git repository, commits the baseline, applies the patch and
runs the command below. It prints and returns the command's exit status;
status 1 is expected here. Use `--willow target/debug/willow` for a local build.

<!-- readme:score-output -->
```text
$ willow verify-edit --base HEAD --entry main.wi --fail-on effect-growth
Semantic verification: complete
score now may: write to the console (println) (target main.wi:2:5-12), allocate (target main.wi:2:13-20), block (target main.wi:2:5-12)
  Result change: not checked
  also reaches: main, total
3 functions broke --fail-on effect-growth: main, score, total
Not checked: static field initializer expressions
Contract violations: 0; policy violations: 3
Details: --explain; structured report: --format json.
Exit status: 1
```

`score` now prints, so it does I/O, allocates and may block. `total` calls it,
so it does too. `main` already printed, but now also reaches the new allocation.
The diff does not mention `total` or `main`.

Exit codes:

| Exit | Meaning |
|---:|---|
| 0 | Verification complete, no policy violations |
| 1 | Contract or requested policy violations |
| 2 | The command failed |
| 3 | Evidence incomplete; not a success |

This helps in any code review. With a coding agent, the agent can run the
check itself and fix the edit before a person reads it.

## A larger program

The [chess-search example](example/verify_edit_demos/chess/main.wi) searches a
small, fixed tree of chess material positions in parallel. It uses material-only
evaluation and omits legal-move generation; it is not a complete chess engine.
A debug print goes into the leaf evaluator:

<!-- readme:chess-edit -->
```diff
--- a/main.wi
+++ b/main.wi
@@ -13,6 +13,7 @@
     pub fn eval(self) -> i64 {
         let mut score = 0;
         for i in 0..self.pieces.len() { score = score + piece_value(self.pieces[i]); }
+        println("eval", score);
         return score * self.side;
     }
 }
```

Run the second example from the repository root:

<!-- readme:chess-command -->
```sh
python3 example/verify_edit_demos/run.py chess
```

The runner applies the [stored edit](example/verify_edit_demos/chess/edit.patch)
and runs the same `verify-edit` command:

<!-- readme:chess-output -->
```text
$ willow verify-edit --base HEAD --entry main.wi --fail-on effect-growth
Semantic verification: complete
eval now may: write to the console (println) (target main.wi:16:9-16), allocate (target main.wi:16:17-23), block (target main.wi:16:9-16)
  Result change: not checked
  also reaches: main, negamax (recursive), search_branch, search_parallel
5 functions broke --fail-on effect-growth: eval, main, negamax, search_branch, search_parallel
Not checked: static field initializer expressions
Contract violations: 0; policy violations: 5
Details: --explain; structured report: --format json.
Exit status: 1
```

`eval` now does I/O, allocates and may block. The report follows this change
through the recursive search and the spawned branches. The diff changes one
function; the effect-growth policy flags five, including `main`, whose search
call now does I/O.

## Effect contracts

When a property must not change, declare it. For example, add
`@effects(no_block, no_io, no_alloc)` immediately above `Pos.eval` in the
[chess source](example/verify_edit_demos/chess/main.wi). The baseline passes
`willow check main.wi`; after the debug print, it fails with E2610 for all
three contracts. The checks also cover callees: adding an allocation inside
`piece_value` violates `eval`'s `no_alloc` contract.

Effect checking has precedents: [Koka](https://koka-lang.github.io/koka/doc/book.html#sec-effect-types)
infers effects in function types; [Clang](https://clang.llvm.org/docs/FunctionEffectAnalysis.html)
checks `nonblocking` and `nonallocating` constraints with `-Wfunction-effects`;
[D's `@nogc`](https://dlang.org/spec/function.html#nogc-functions) prohibits GC-heap
allocation, rather than all allocation; and [Nim](https://nim-lang.org/docs/manual.html#effect-system)
tracks exceptions and user-defined effect tags. Willow's focus here is comparing
effects before and after an edit and reporting the impact per function,
including callers absent from the textual diff.

Removing a contract is a one-line change, and
`verify-edit --schema v4 --protected-base COMMIT` reports it as a lost
guarantee. Available contracts include `no_block`, `no_suspend`, `no_alloc`,
`no_io` and `no_panic`; see
[effect contracts](guide/concurrency.md#effect-contracts-declare-the-property-on-any-function).

## Agent workflow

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

Violations, such as waiting inside a lock or adding I/O to a function
declared `no_io`, are compile errors or a failing `verify-edit` exit code,
reported with the call chain that causes them.

The semantic CLI runs on the same frontend and query database as
`willow build`, so its answers match what the compiler builds.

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

`willow impact` lists the callers and callees an edit can reach.
`willow refs` lists references resolved by the compiler, not text matches.

**2. Edit by symbol.** `willow rename` resolves the symbol,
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

The error shows the call and the wait it reaches:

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

The same diagnostic as NDJSON:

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

**4. Verify the edit.** Before handing the change back, the agent runs
`willow verify-edit --base BASE --format json` against the commit it started
from. Effects that grew, contracts that changed and guarantees that were lost
are reported per function. `--fail-on effect-growth` turns growth into a
failure. `--fail-on contract-removal` fails when an `@effects` guarantee is
removed or weakened (including replacement by an unrelated guarantee), in v3
and v4. Additions, strengthening and equivalent annotations do not fail this
policy. In v4, loss relative to `--protected-base` also requires approval even
without `--fail-on`. Default text is a short summary; `--explain` restores full human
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

## What the compiler rejects

None of these need annotations.

| Code | Rule |
|---|---|
| [E2604](guide/concurrency.md#e2604-a-lock-body-never-waits) | A `lock` body never waits, including in functions it calls directly, through function pointers or through interface methods. |
| [E2605](guide/concurrency.md#e2605-nested-locks-follow-one-acyclic-order) | Locks that could be taken in opposite orders, or taken again while held. |
| [E2402](guide/concurrency.md#e2402-async-calls-capture-only-shareable-or-exclusively-lent-values) | A task can't share unprotected non-`Sync` state. Checked transfers and scoped loans are allowed. |
| [E2408](guide/concurrency.md#concurrency-rules) | A value protected by a `Mutex` can't be stored outside its lock scope. |
| E1706 | A local can't be lent mutably to a task while another task still borrows it. |
| E1708 | A task holding a borrow must be joined in the block that lent it. |

Both functions below wait while holding a lock, `handle` through `audit`:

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

## Lend locals to tasks

A spawned task can borrow a local variable. A `TaskScope` joins its tasks
before the block ends, so the borrow can't outlive the variable:

<!-- readme:task-borrow-source -->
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

<!-- readme:task-borrow-error -->
```text
error[E1706]: cannot pass `a` while it aliases a mutable reference
 --> main.wi:10:29
   |
 9 |     scope.add(spawn add_all(&mut a, 1000));
   |                             ------ task borrowing this place has not been joined
10 |     scope.add(spawn add_all(&mut a, 2000));
   |                             ^^^^^^ same place aliases an outstanding task borrow
   |
help: join the earlier task before borrowing this place again
Error: aborting due to 1 error(s)
```

Returning a borrowing task from the function that lent the value fails
with E1708. See the
[runnable example](example/async_scoped_borrow.wi).

`&mut` grants write permission; it does **not** guarantee that an object has
only one reference. For example, this synchronous call accepts two distinct
local variables that refer to the same object:

<!-- readme:object-alias-source -->
```willow
class Cell { pub value: i64; }
fn update(a: &mut Cell, b: &mut Cell) {
    a.value = 1;
    b.value = b.value + 1;
}
fn main() {
    let mut a = new Cell(0);
    let mut b = a;
    update(&mut a, &mut b);
    println(a.value); // 2
}
```

The task-borrow check above tracks borrowed local places and their joins;
it is not a general proof of unique heap references. Separate
[Send/Sync and object-loan checks](guide/concurrency.md#concurrency-rules)
restrict sharing mutable objects across tasks. Use locks or atomics for shared
mutation. See [reference permissions](guide/language.md#reference-arguments-and-storage-permissions).

## Prove contracts with Z3

Mark a function `@verified` and its contract is proved at compile time, with
Z3. `@effects(no_panic)` also proves that no overflow, division or bounds check
can fail. A failed proof reports a counterexample.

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

With `let mid = (lo + hi) / 2;`:

```text
error[E2630]: @verified `lower_bound`: COUNTEREXAMPLE: body safety and termination: sat;
candidate inputs a = [8, 8, 8, …, 8, … (length = 4611686018427402585)]; key = 0
 --> main.wi:12:20
   |
12 |         let mid = (lo + hi) / 2;
   |                    ^^^^^^^ failed overflow safety
```

With `lo = mid` instead of `lo = mid + 1`:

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

Loops take `invariant` and `variant`. Outside the supported fragment
(recursion, mutable arrays in contracts, calls to functions that aren't
`@pure`), the result is `UNKNOWN` and the build fails. See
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

fn deposit(balance: &mut Mutex<i64>, amount: i64) {
    lock balance as mut value {
        value = value + amount;
    }
}

fn main() {
    let a = spawn square(3); // runs alongside main
    let b = square(4);       // ordinary call, same task
    println(a.join() + b);   // 25

    let mut balance = Mutex::new(100);
    deposit(&mut balance, 5);
    lock balance as value { println(value); } // 105
}
```

There is no `async` / `await`. Any function can wait, `spawn` starts a task,
and the compiler tracks which functions may wait. Tasks are preempted, so a
CPU-bound loop can't starve the others. More in the
[language reference](guide/language.md) and the
[runnable examples](example/README.md).

Generic code names the interfaces it needs, and each call is checked and
compiled for its concrete type:

```willow
fn max<T: Comparable<T>>(a: T, b: T) -> T {
    if a.compare_to(b) >= 0 { return a; }
    return b;
}
// max(3, 9), max("pear", "fig"), or a class that implements Comparable
```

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
willow agent sync    # write agent instructions to AGENTS.md / CLAUDE.md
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

Rust's rust-analyzer has a frontend separate from rustc. Go is different:
[gopls uses `go/types`](https://github.com/golang/tools/blob/master/gopls/internal/cache/check.go), while the
Go compiler uses `types2`. The two Go checkers
[share much of their implementation](https://go.dev/src/cmd/compile/internal/types2/README):
many `go/types` files are generated from `types2`. They use different syntax
trees and APIs; gopls is not an independently implemented type system.

```mermaid
flowchart LR
    rs[Rust source] --> rustc[rustc frontend] --> rb[Native binary]
    rs --> ra[rust-analyzer frontend] --> re[Editor]
```

```mermaid
flowchart LR
    gs[Go source] --> gc[Compiler: types2] --> gb[Native binary]
    gs --> gt[gopls: go/types] --> ge[Editor]
    gc -. shared checker implementation .-> gt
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

The build and the daemon share checked facts. On a 14,500-line project, a
`willow check` or `willow effects` right after `willow build` returns in
0.02 s and 0.14 s, and a build after a check reuses its frontend work.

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

Willow is faster than Go at switching between many tasks, about even at parking
them, and slower on channel-heavy work. A few cases from the
[full table](guide/benchmarks.md) (8 workers, median of 5 runs):

| Case | Willow (ms) | Go (ms) | Java (ms) |
|---|---:|---:|---:|
| idle_spawn: 100,000 parked tasks | 112.4 | 124.9 | **97.4** |
| yield_switch: 100,000 tasks × 100 yields | **412.4** | 1,523.2 | 555.2 |
| ping_pong: 1,000,000 channel round trips | 411.7 | **169.0** | 808.9 |
| server_sim_c1000: 1,000 conns × 1,000 requests | 138.5 | **80.4** | 327.3 |

The animation at the top compares message passing with Blood and Koka only. Go
is faster than Willow there, as `ping_pong` and `server_sim_c1000` show.

A parked task uses 1,391 bytes (Go 2,743, Java 1,322). Programs can read their
own GC pauses with `gc_pause_count()`, `gc_pause_total_ns()` and
`gc_pause_max_ns()` ([example](example/gc_pause_stats.wi)).

## What is checked, and what is trusted

Every guarantee falls in one of three groups.

**Rejected at compile time.** Waiting inside a lock body, directly or
through calls; lock orders that could cycle; sharing unprotected non-`Sync`
state between tasks outside checked transfers and scoped loans; two tasks
borrowing the same local mutably, or a borrowing task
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

### Console output and collection names

`print` and `println` write to stdout; `eprint` and `eprintln` write to stderr.
Each accepts zero or more printable arguments, separated by spaces. The `ln`
forms append a newline. All four have the same output lock effect.

`Array`, `Map`, `FrozenArray`, and `FrozenMap` are available without imports.
Explicit `std::collections` imports and aliases remain supported.

Standard arrays, maps, and `Option` values display recursively. String elements
and map keys are quoted and escaped, for example `{"/": 33390}` and
`Some(["hello"])`. Printing a String directly leaves its contents unchanged.
Map entries are sorted by their rendered keys. Unsupported object/function
leaves still require an explicit conversion. See `example/console_collections.wi`.

Tuple patterns in `for` loops follow the same irrefutable binding rules as
`let`: `for (key, value) in map.entries() { println(value); }` is equivalent to
binding each entry and writing `let (key, value) = entry;` at the start of the
body. Nested tuples and wildcard fields are supported for all supported iterable
types; `_` can also discard the entire element. Bindings are immutable and scoped
to the body, so loop annotations cannot refer to destructured names. Patterns that
can fail to match an element are rejected; use a `match` inside the body to filter
values. See [the loop-pattern example](example/for_patterns.wi).

I/O contracts can prohibit individual kinds of external access:
`@effects(no_fs_write, no_net)` permits file reads and console output while
rejecting file writes and networking, including effects of callees. The other
categories are `no_fs_read`, `no_console`, `no_process`, and `no_other_io`.
`no_io` prohibits all categories. These are static checks with call-chain
witnesses and add no runtime permission checks.

File writes include creation/truncation by `fs::write_string` and deletion by
`fs::remove_file`, including their async variants. Reads include
`fs::read_to_string` and `fs::exists` and their async variants. There is currently
no standard rename or directory-mutation API. `fs::temp_path` reads environment
and process information and is classified as process access. Console covers
print/eprint variants; network operations are network access; known remaining
external operations use the other category. Unknown indirect calls and
unreviewed foreign code can perform every category; they cannot prove a
category prohibition. Existing reviewed Rust `no_io` assumptions remain a
trusted boundary, not verification of the Rust body. Category-specific foreign
assumptions are not introduced. `willow effects` and `verify-edit` use the same
category classification as contracts.
