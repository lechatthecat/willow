# Willow

[![Status: experimental](https://img.shields.io/badge/status-experimental-orange)](https://github.com/lechatthecat/willow)
[![Release](https://img.shields.io/github/v/release/lechatthecat/willow)](https://github.com/lechatthecat/willow/releases/latest)
[![CI](https://github.com/lechatthecat/willow/actions/workflows/ci.yml/badge.svg)](https://github.com/lechatthecat/willow/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Willow is a statically typed, garbage-collected language with Go-style
lightweight tasks, compiled to native code through
[Cranelift](https://cranelift.dev/). Its compiler rejects common concurrency
mistakes, such as waiting while holding a lock, with no annotations.

Willow is experimental and not ready for production use.

## The compiler follows waits through your calls

```willow
fn audit(ch: Channel<i64>) {
    let v = ch.recv();
}

fn main() {
    let balance = Mutex::new(100);
    let ch = Channel<i64>::new();
    lock balance as mut value {
        audit(ch); // E2604
        value = value + 5;
    }
}
```

```text
error[E2604]: cannot call a waiting helper while holding a Willow lock
 --> main.wi:9:9
  |
2 |     let v = ch.recv();
  |                ---- `Channel.recv` causes this transitive effect
...
9 |         audit(ch); // E2604
  |         ^^^^^ `audit` may suspend the task before returning
```

`audit` looks harmless at the call site. The compiler sees that it can wait
on a channel and points at the line that does.

<a id="concurrency-checks-what-the-compiler-guarantees"></a>

## What the compiler checks

These run on all code, with no annotations:

| Check | Rule |
| --- | --- |
| [E2402 / E2408](guide/concurrency.md#e2402-async-calls-capture-only-shareable-or-exclusively-lent-values) | A task captures only shareable values, or values lent to it until it is joined. A transferred value can't be used through old aliases. |
| [E2604](guide/concurrency.md#e2604-a-lock-body-never-waits) | A `lock` body never waits, including inside the functions it calls. |
| [E2605](guide/concurrency.md#e2605-nested-locks-follow-one-acyclic-order) | Nested locks follow one acyclic order and never reacquire a held lock. |

Where you want more, add contracts:

- [`@effects(no_block, no_alloc, no_panic, ...)`](guide/concurrency.md#effect-contracts-declare-the-property-on-any-function):
  the function and everything it calls lacks these effects.
- [`requires` / `ensures`](guide/concurrency.md#pure-and-run-time-contracts):
  checked at run time.
- [`@verified`](guide/concurrency.md#verified-prove-a-contract-with-z3):
  contracts proved with Z3 at compile time.

At run time, if `main` and all its tasks are stuck on channels or joins, the
program prints which tasks wait on what and exits
([deadlock detection](guide/concurrency.md#runtime-channeljoin-deadlock-detection)).

These checks don't rule out every deadlock or data race. See
[current limits](#current-limits).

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
needed only for Rust interop. Releases include checksums.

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

Rust and Go: the language server has its own analysis next to the compiler.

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

Willow: one frontend serves both the build and the semantic CLI.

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

The semantic CLI runs on the same frontend and query database as
`willow build`: a query answer and a compile result come from the same code.

```sh
willow effects main::handle    # may it wait, allocate, panic? and where
willow impact  main::handle    # callers and callees an edit can reach
willow rename  main::total sum --dry-run --diff
willow parallel main::handle   # which operations can run together, and what orders the rest
willow suggest parallel        # adjacent calls proven safe to overlap with spawn/join
willow check   --format ndjson # diagnostics with causes and fixes
```

Coding agents get the same answers: `willow agent sync` writes instructions
into `AGENTS.md` or `CLAUDE.md`. See the [semantic CLI guide](guide/semantic-cli.md).

### Find work that can run in parallel

`willow parallel` shows the dependencies inside one function: which operations
can run together and what keeps the others in order. `willow suggest parallel`
finds adjacent calls that the compiler can prove safe to run at the same time
with `spawn` and `join`, and estimates whether the work is large enough to gain
from it. Without a function name, `suggest parallel` scans the whole file or
project. Add `--explain` to see the reasons and source locations. Both commands only report;
they don't change your code. See
[finding parallel work](guide/semantic-cli.md#find-work-that-can-run-in-parallel).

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
- Conservative analysis can reject correct programs.

## Documentation

- [Language reference](guide/language.md): syntax, tasks, overflow checks,
  stacks, Rust interop
- [Concurrency, contracts and proofs](guide/concurrency.md)
- [Semantic CLI](guide/semantic-cli.md): queries, parallelism suggestions,
  structured edits, query cache
- [Benchmarks](guide/benchmarks.md)
- [Standard library](std/README.md) · [Examples](example/README.md) ·
  [Formal models](formal/README.md) ·
  [Configuration](crates/willow_abi/ENVIRONMENT.md)

This README describes `main`. For a released version, see the README at its tag.

MIT licensed. See [LICENSE](LICENSE).
