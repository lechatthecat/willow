# Semantic CLI

[README](../README.md) · [Language](language.md) · [Concurrency](concurrency.md) · [Runtime and Rust interop](runtime.md) · [Semantic CLI](semantic-cli.md) · [Benchmarks](benchmarks.md)

## Compiler-owned semantic evidence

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

The semantic CLI runs on the same compiler frontend and query database as
`willow check` and `willow build`. Language servers usually keep their own
analysis next to the compiler: rust-analyzer has a frontend separate from
rustc, and gopls uses `go/types` while the Go compiler uses `types2`. In
Willow a query answer and a compile result come from the same code, so a
tool or coding agent doesn't have to guess the rules from source text.

Besides symbols, types and references, the CLI reports what the compiler
decided about safety:

- `willow check --format ndjson`: diagnostics with spans, the location that
  caused them, and fix suggestions.
- `effects`: what a function may do (wait, allocate, panic, ...) and the
  source location that causes it, as `MAY`, `NONE` or `UNKNOWN`. `UNKNOWN`
  is treated as possible. Unresolved calls and trusted native declarations
  are listed.
- `impact`: the callers and callees an edit can reach, across modules.
- [Contract comparison](#compare-scalar-contracts-across-an-edit): whether
  an edit keeps a function's contracts.
- `willow edit prepare / preview / validate / apply / recover`: structured
  edits run as a transaction. The candidate is checked against the current
  source revision and validated before it is written; a failed apply rolls
  back the files it wrote.
- `willow agent instructions <codex|claude>` prints agent instructions from
  the current binary; `willow agent sync` writes them into `AGENTS.md` or
  `CLAUDE.md`. See [agent instructions](../protocol/ai_toolchain/AGENT_INSTRUCTIONS.md).

The persistent query cache is enabled by default with performance admission.
An initial check/build can create and calibrate a snapshot; later checks and
semantic queries reuse it when profitable and compatible. Unprofitable or changed
inputs use a clean check without rebuilding the cache on every invocation.
Set `WILLOW_QUERY_CACHE=0` to disable it. See [cache tuning](../crates/willow_abi/TUNING.md)
for initial-generation costs and explicit incremental diagnostics.

## Read diagnostics

`willow check --format ndjson` reports diagnostics with source locations,
causes and fixes. Each code names a general rule; messages and evidence explain
its application to the source. For example, E0350 is a name-resolution failure
for a local name, member or module path, and E0201 covers incompatible types,
signatures and argument counts. E1001 instead means type or signature
information is missing.

Use the [active code and migration tables](../DIAGNOSTICS.md) when consuming
structured output. Retired codes are no longer emitted or accepted as serialized
`ErrorCode` values. Numeric prefixes do not identify compiler phases; lexical
and contextual range failures can both use E0052. A shared code also does not
establish that two diagnostics have the same cause. Use the reported causes and
witnesses. Under E2610, `undetermined` distinguishes uncertain effect evidence
from a known violating operation.

## Find work that can run in parallel

`willow parallel` shows dependencies inside a function: which operations can
run together and what keeps others in order.

```sh
willow parallel sequential --source example/parallel_query.wi
```

Here, `sequential` is the name of a function in the file. The report marks
barriers to parallel execution; add `--explain` to see the reasons and source
locations behind them.

`willow suggest parallel` finds adjacent calls that the compiler can prove
safe to overlap with `spawn` and `join`. It reports the source locations and
an estimate of whether the work is large enough to benefit.

```sh
willow suggest parallel inspect --source example/parallel_suggestions.wi
```

Omit the function name to scan the whole file, or use `--project-dir .` to
scan a project. Add `--explain` to see why a pair was ruled out. Both commands
leave the source unchanged; suggestions can be turned into an edit for preview
and validation. See the [parallel suggestions guide](../protocol/ai_toolchain/PARALLEL_SUGGESTIONS.md).

Both commands use the same checked analysis for adjacent-call verdicts and
benefit estimates. `parallel` also shows the whole-function dependency graph;
`suggest parallel` prepares explicit edits. Proven independence alone does not
permit a rewrite: the pair must be `ELIGIBLE`. Compare both commands on
[`example/parallel_benefit.wi`](../example/parallel_benefit.wi) with `main` as the
selector. Its recursive Fibonacci and counted sum calls are eligible and likely
beneficial. The example includes the prepare/validate/apply commands; sequential
and generated spawn/join versions print the same result. Benefit is a static work
estimate, not a measured speedup.

## Semantic tooling

The CLI provides `effects`, `impact`, `refs`, `type`, `symbol`, `rename` and
`overview`, with structured output. See the
[AI toolchain protocol](../protocol/ai_toolchain/README.md).

- <a id="exact-rename-change-a-symbol-preserve-unrelated-names"></a>**Rename** edits every resolved occurrence in the project and checks the result. Strings and code outside the project are untouched. Preview with `willow rename SELECTOR NEW_NAME --dry-run --diff`. See [rename tests](../tests/semantic_rename.rs).
- <a id="what-an-agent-can-trust"></a>**Effect states:** `MAY` comes with a witness. `UNKNOWN` means the analysis couldn't decide and treats the effect as possible. `NONE` means the analysis found no way for the effect to happen (native declarations are trusted). See the [effect-state example](../example/effect_states.wi).
- <a id="compare-scalar-contracts-across-an-edit"></a>**Contract comparison** checks whether an edit preserves a function's contracts. This is narrower than proving that both versions behave identically. Approval uses a protected base revision, an evidence file and an external verifier. See the [comparison](../example/contract_comparison.wi) and [repair](../example/contract_repair.wi) examples, and the [approval protocol](../protocol/ai_toolchain/README.md).

## Type parameter queries and rename

A type parameter's selector is `module::owner::parameter`, for example
`util::fold::T` for `fn fold<T>` or `util::TopK::T` for `class TopK<T>`.
`symbol` also accepts `file:line:column` on the parameter or any use of it.
`refs` lists its uses inside the owner, and `rename` changes them together with
the declaration; `--dry-run --diff` previews the edit. Same-named parameters of
other owners don't change. Rename refuses names that would clash inside the
owner. See the [type parameter example](../example/semantic_type_parameters.wi).
