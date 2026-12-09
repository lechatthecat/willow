# Willow

[![Status: experimental](https://img.shields.io/badge/status-experimental-orange)](https://github.com/lechatthecat/willow)
[![Release](https://img.shields.io/github/v/release/lechatthecat/willow)](https://github.com/lechatthecat/willow/releases/latest)
[![CI](https://github.com/lechatthecat/willow/actions/workflows/ci.yml/badge.svg)](https://github.com/lechatthecat/willow/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

**Willow is a language for people who write code with coding agents.** Its compiler answers
questions an agent can't safely guess — *may this function wait, allocate or
panic, and where?* — as machine-readable facts, and it rejects the concurrency
mistakes that are invisible at a call site.

Underneath, Willow is a statically typed, garbage-collected language with
Go-style lightweight tasks, compiled to native code through
[Cranelift](https://cranelift.dev/).

Willow is experimental and not ready for production use.

## Why an agent can trust it

An agent edits code it has only partly read. Willow is designed so that a
wrong edit fails loudly instead of compiling quietly:

- **The compiler follows effects through calls.** A helper that waits three
  calls deep is still a waiting helper.
- **Unknown means no.** When an analysis can't prove something, Willow rejects
  or reports `UNKNOWN` — it never reports "safe" or "proven" on a guess.
- **One frontend for everything.** The semantic CLI runs on the same frontend
  and query database as `willow build`, so a query answer and a compile result
  can't disagree.
- **Stable machine output.** Every command has a versioned JSON / NDJSON
  schema and documented exit codes. Agents read the schema, never the human
  text.

## The loop: ask, edit, check

**1. Ask before editing.** `willow effects` reports what a function may do,
with a witness location for each effect:

```text
$ willow effects ok::handle --source ok.wi
effects ok::handle: ok
may-allocate: may
  Witness: ok.wi:1:47
may-block: none
may-suspend: may
  Witness: ok.wi:4:5
may-panic: may
  Witness: ok.wi:4:5
may-io: none
no_panic: UNPROVEN (unproven; runtime checks retained)
```

**2. Make the edit.** Suppose the agent moves `audit` inside the lock:

```willow
fn audit(ch: Channel<i64>) { let v = ch.recv(); }

fn handle(balance: Mutex<i64>, ch: Channel<i64>) {
    lock balance as mut value {
        audit(ch);
        value = value + 5;
    }
}
```

**3. Check.** The compiler traces the wait back to its cause:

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

`willow agent sync` writes these instructions into `AGENTS.md` or
`CLAUDE.md`. See the [semantic CLI guide](guide/semantic-cli.md).

## What the compiler rejects

None of these need annotations.

| Code | Rule |
|---|---|
| [E2604](guide/concurrency.md#e2604-a-lock-body-never-waits) | A `lock` body never waits, including inside the functions it calls — direct calls, function pointers, interface methods. |
| [E2605](guide/concurrency.md#e2605-nested-locks-follow-one-acyclic-order) | Locks that could be taken in opposite orders, or taken again while held. |
| [E2402](guide/concurrency.md#e2402-async-calls-capture-only-shareable-or-exclusively-lent-values) | A non-`Sync` value can't be lent to a spawned task, including through a field of another object. |
| [E2408](guide/concurrency.md#concurrency-rules) | A value protected by a `Mutex` can't be stored outside its lock scope. |

At run time, if `main` and all its tasks are stuck on channels or joins, the
program prints which tasks wait on what and exits
([deadlock detection](guide/concurrency.md#runtime-channeljoin-deadlock-detection)).
Integer overflow, division overflow and out-of-bounds access panic with a
source location.

## Prove contracts with Z3

Mark a function `@verified` and its contract is proved at compile time.
`@effects(no_panic)` also proves that no overflow, division or bounds check
can fail.

```willow
@effects(no_panic)
@verified
fn inc(x: i64) -> i64
    requires x >= 0 && x < 100
    ensures result == x + 1
{
    return x + 1;
}
```

Drop the `requires` line and the proof fails with a concrete input — exactly
what an agent needs to fix it:

```text
error[E2630]: @verified `inc`: COUNTEREXAMPLE: body safety and termination: sat;
candidate inputs x = 9223372036854775807
```

Loops take `invariant` and `variant`. Outside the supported fragment —
recursion, mutable arrays in contracts, calls to functions that aren't `@pure`
— the result is `UNKNOWN` and the build fails. A proof is never accepted on
partial evidence. See
[`@verified`](guide/concurrency.md#verified-prove-a-contract-with-z3).

Other contracts:

- [`@effects(no_block, no_alloc, no_panic, ...)`](guide/concurrency.md#effect-contracts-declare-the-property-on-any-function):
  the function and everything it calls lacks these effects.
- [`requires` / `ensures`](guide/concurrency.md#pure-and-run-time-contracts)
  without `@verified`: checked at run time.

## The semantic CLI

```sh
willow overview                # modules, types and functions, one screen
willow effects main::handle    # may it wait, allocate, panic? and where
willow refs    main::handle    # every reference, resolved by the compiler
willow impact  main::handle    # callers and callees an edit can reach
willow rename  main::total sum --dry-run --diff
willow check   --format ndjson # diagnostics with causes and fixes
```

`rename` and `refs` work on resolved symbols, not text, so they don't confuse
two functions that share a name.

### Edits bound to a revision

Commands that propose a change return a transaction tied to the source
revision they analyzed. The agent previews, validates and applies it with
`willow edit`. If the files changed in between, the edit is refused instead of
being applied to code the analysis never saw.

### Parallel work

`willow parallel` shows the dependency graph inside a function.
`willow suggest parallel` finds adjacent calls it can prove safe to overlap
with `spawn` / `join`, and prepares the edit. Both are deliberately
conservative: they report what blocks a rewrite and why. See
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
and the compiler tracks which functions may wait. More in the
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
```

To build from source (Rust 1.96+):

```sh
git clone https://github.com/lechatthecat/willow.git
cd willow
cargo build --release
./target/release/willow --version
```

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

## Rust interop

Put Rust code in `src/native.rs`, write `import native;`, and call
`native::add(20, 22)`. Cargo crates go under `[rust-dependencies]`. The
standard library is still small, so this is how Willow reaches existing
crates. See [Rust interop](guide/language.md#rust-interop).

## Performance

Willow is faster than Go at parking and switching many tasks, and slower on
channel-heavy work. A few cases from the
[full table](guide/benchmarks.md) (8 workers, median of 5 runs):

| Case | Willow (ms) | Go (ms) | Java (ms) |
|---|---:|---:|---:|
| idle_spawn: 100,000 parked tasks | **59.0** | 121.4 | 84.3 |
| yield_switch: 100,000 tasks × 100 yields | **343.6** | 1,417.7 | 548.9 |
| ping_pong: 1,000,000 channel round trips | 721.1 | **166.4** | 778.0 |
| server_sim_c1000: 1,000 conns × 1,000 requests | 205.4 | **79.9** | 323.8 |

A parked task uses 757 bytes (Go 2,743, Java 1,348).

## Current limits

- Rust code, native threads and native memory aren't analyzed; Rust effect
  declarations are trusted.
- The checks don't prove termination, fair scheduling, or freedom from every
  data race or from deadlock outside locks.
- `@verified` covers a fragment of the language; outside it, the result is
  `UNKNOWN`.
- Conservative analysis can reject correct programs, and `suggest parallel`
  finds few opportunities in ordinary code.

## Documentation

- [Semantic CLI](guide/semantic-cli.md): queries, parallelism suggestions,
  structured edits, query cache
- [Concurrency, contracts and proofs](guide/concurrency.md)
- [Language reference](guide/language.md): syntax, tasks, overflow checks,
  stacks, Rust interop
- [Benchmarks](guide/benchmarks.md)
- [Standard library](std/README.md) · [Examples](example/README.md) ·
  [Runtime model tests](formal/README.md) ·
  [Configuration](crates/willow_abi/ENVIRONMENT.md)

This README describes `main`. For a released version, see the README at its tag.

MIT licensed. See [LICENSE](LICENSE).
