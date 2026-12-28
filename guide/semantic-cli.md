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
  first source witness. Human defaults list only `may` or `unknown` states;
  `unknown` never means absence. JSON retains `may`, `none` and `unknown`,
  and `evidence_kind` tells a witnessed `may` (`compiler-proven`) from a
  bound-only one (`conservative-bound`). The states match what `willow check`
  uses for `@effects` contracts, including effects that depend on the
  function values a caller passes.
  `--explain` shows full evidence; `--verbose` alone shows the former compact
  evidence view plus non-allocating builtins. Both detail modes include absent
  states, `no_panic` and unknown-cause details; add `--all` to remove caps.
- `impact`: the callers and callees an edit can reach, across modules.
- [`verify-edit`](#verify-an-edit): what an edit changed, function by
  function — effects added or removed, contracts, public API and call
  targets — between a Git revision and the working tree.
- [Contract comparison](#compare-scalar-contracts-across-an-edit): whether
  an edit keeps a function's contracts.
- `willow edit prepare / preview / validate / apply / recover`: structured
  edits run as a transaction. The candidate is checked against the current
  source revision and validated before it is written; a failed apply rolls
  back the files it wrote.
- `willow agent instructions <codex|claude>` prints the startup set under 3 KB;
  `--topic navigation|effects|verification|parallel|protocol|all` selects detail.
  `willow agent sync` refreshes existing managed startup blocks in `AGENTS.md`
  and `CLAUDE.md`. See [agent instructions](../protocol/ai_toolchain/AGENT_INSTRUCTIONS.md).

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

## Verify an edit

`willow check` says whether the edited program compiles. `willow verify-edit`
says what the edit changed. It analyzes a Git revision and the working tree,
including uncommitted edits, and compares them declaration by declaration.

```sh
git rev-parse HEAD                      # choose the base before editing
# ... the agent edits ...
willow check . --format ndjson
willow verify-edit --base HEAD --format json
```

An agent adds `println("eval", score);` to `Pos::eval` in a parallel chess
search. The diff is one line; the report shows where it reaches:

```text
$ willow verify-edit --base HEAD --entry main.wi --fail-on effect-growth --explain
Semantic verification: complete
...
main.wi::function::Pos::eval (forwarding summary): exact
  Effects added: may-allocate, may-block, may-io; removed: none
  ...
main.wi::function::negamax: exact
  Effects added: may-io; removed: none
  Contract unchanged: none -> none
  Contract violations: base none; target none
  cause: target may-io via main.wi::function::negamax -> main.wi::function::quiesce -> main.wi::method::Pos::eval (conservative-bound)
    main.wi:210:9-16
  Impacted callers: main.wi::function::main, main.wi::function::negamax (recursive), main.wi::function::search_child, main.wi::function::search_parallel, main.wi::function::search_sequential, main.wi::function::think
...
main.wi::method::Pos::eval: exact
  Effects added: may-allocate, may-io; removed: none
  Contract unchanged: none -> none
  Contract violations: base none; target none
  cause: target may-allocate via main.wi::method::Pos::eval (conservative-bound)
    main.wi:210:17-23
  cause: target may-io via main.wi::method::Pos::eval (conservative-bound)
    main.wi:210:9-16
  ...
Contract violations: 0; policy violations: 8
```

The full v3 JSON report retains the following for each changed declaration:

- **Match:** `exact`, or `renamed` with `renamed_to` when a declaration was
  renamed without changing its signature or body structure.
- **Effects:** the effects on each side, and which were added or removed.
- **Causes:** for each added effect, the call chain that reaches it, its
  source location and its certainty (`--explain` in text, always in JSON).
- **Impacted callers:** declarations whose behavior the change can reach.
- **Contracts:** declared contracts on each side, and violations.
- **Public API** and **call targets**, when they change.

Default v3 text is a short summary: declaration matches/renames, added or removed
effects, changed contracts, nonempty contract violations, public API/call-target
changes, total violations and incomplete evidence. Assumptions are counted.
It omits base/target digests, successful `no_panic` proof inventories, individual
assumption locations, unchanged effect/contract lines, empty violation lines,
causes and impacted callers. `--explain` restores those details: digests, proof
and assumption inventories, unchanged/empty lines, witness chains with source
ranges, and impacted callers. `--format json` always retains the full v3 report,
including effect sets on both sides, whether or not `--explain` is supplied.

With `--schema v4`, default text summarizes comparison/effect counts, approval
and specification provenance, per-comparison preservation/verification status,
violation counts and uncertainty. `--explain` restores the complete pretty-printed
v4 JSON report, including bindings, digests, proof/comparison evidence and nested
effect reports. `--format json` emits the full compact v4 JSON report. These
presentation choices do not change verification policy or exit codes.

Body edits are reported as `body changed`. Matching, proven `@pure @verified`
functions also receive a result comparison; other edits remain `Result change:
not checked` with a reason. This does not establish that a specification is
correct. Whitespace and comments do not count as edits.
In v3 changes (and v4 effect changes), `body_changed`, `result_change`,
`behavior_equivalent` and `behavior` expose this evidence; see
[Comparing verified results](#comparing-verified-results). Consumers must not
interpret a nonempty `changes` list as a violation: use status and violation
counts. Body-only changes do not trigger `--fail-on effect-growth`.
Short text lists at most eight impacted callers per body edit; `--explain` and
JSON include all callers. Output grows with the number of changed declarations.
Constants and constant static arrays use declaration-signature change reporting.
Other static initializer expressions are not covered by function body fingerprints;
reports explicitly list this limitation in `summary.unchecked` (v4: the semantic
summary) and text.
Instance fields are initialized in constructor bodies. Default parameter values
are not supported syntax. This is token-level reporting, not an equivalence
proof: even an equivalent rewrite or an identifier rename can change a body.
See `example/verify_edit_body.wi` for a runnable example.

### Options

| Option | Meaning |
|---|---|
| `--base REV` | Git revision to compare against (required). Any revision Git resolves: `HEAD`, a branch, a commit. |
| `--root DIR` | Workspace root (default `.`). Evidence paths are relative to it. |
| `--entry FILE` | Entry file, relative to the root. Default: project analysis when `project.toml` exists, otherwise `main.wi`. |
| `--project` | Use project analysis. |
| `--format json\|text` | Full JSON document (`willow.semantic-diff.v3`, or `.v4` with `--schema v4`), or short text (default). |
| `--explain` | Restore full v3 human detail, including digests, proofs, assumptions, unchanged/empty lines, causes and impacted callers; for v4, print the complete pretty JSON report. JSON content is unchanged by this flag. |
| `--fail-on effect-growth` | Treat added effects as policy violations (exit 1). Without it, effect growth is reported but doesn't fail. |
| `--schema v4` | Contract approval policy: `--protected-base COMMIT`, `--approval-evidence FILE --approval-verifier EXECUTABLE`, `--write-contracts-lock`. See [contract comparison](#compare-scalar-contracts-across-an-edit). |

### Exit codes

| Exit | Meaning |
|---:|---|
| 0 | Complete, no contract or policy violations. |
| 1 | A contract violation, or a policy violation you opted into. Contract violations already present in the base are still reported and return 1. |
| 2 | Invalid arguments, or a base revision that can't be resolved. |
| 3 | Incomplete — for example, either side doesn't compile, the analysis scope changed, or the working tree changed during analysis. |

Incomplete takes precedence over violations. Never treat exit 3 as success,
even when the change list is empty.

### Reading the report

- `effect_growth` and `impacted_callers` in `summary` count the changes; each
  entry in `changes` has `symbol`, `match`, `effects`, `cause`,
  `impacted_callers`, `contract`, `public_api`, `signature` and `targets`.
- A cause `location` has a workspace-relative `path` and zero-based byte
  offsets `start`/`end`. Explained v3 text converts them to 1-based Unicode
  `path:line:column-end-line:end-column` ranges using the corresponding captured
  base or target source. Same-line ranges shorten to `path:line:start-end`;
  zero-width spans show one position. Ends are exclusive, and unavailable
  coordinates are marked explicitly.
- Calls through a class method go through a forwarding summary as well as the
  method itself, so one edited method can produce two entries. The summary has
  `"forwarding": true` in JSON (its `symbol` contains `$dispatch$`) and prints
  as `function::Class::method (forwarding summary)` in text, next to the
  method's own `method::Class::method` entry. Both are counted.
- `"recursive": true` marks a declaration that calls itself. In
  `impacted_callers` text, a declaration that reaches itself is printed with
  `(recursive)`.
- Treat `symbol` and caller identities as opaque: they can carry a `#N`
  suffix in JSON.
- `certainty` is `compiler-proven` when a witness reaches the effect,
  `conservative-bound` when the analysis assumes the effect is possible,
  `unknown` when it depends on code the compiler can't see (for example an
  unresolved function value), and `missing-source` when a declaration's
  source wasn't available. For allocation, blocking, suspension, panic and
  I/O these match the certainty `willow check` prints for the same function.

The command reads local Git objects and doesn't check out the base, fetch
dependencies, build executables, run tests or modify the working tree. The
full report format, matching rules and input limits are in
[structured edits](../protocol/ai_toolchain/STRUCTURED_EDITS.md#git-revision-verification).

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

### Portable parallel candidates and edit workspaces

Parallel suggestion JSON includes `candidate_identity: "project-relative-content-v1"`.
Candidate IDs use source content and project-relative module locations. External
libraries use resolver-owned logical module and package identities, independent of
their filesystem location. Copying a
standalone file to another directory preserves its IDs. Transaction revisions
remain workspace-specific: query the destination for its revision before preparing
with the original candidate ID. Real source changes invalidate the revision.

Keep the same workspace selector throughout the edit workflow:

```sh
willow suggest parallel main --source example/parallel_benefit.wi --all --format json
willow suggest parallel --source example/parallel_benefit.wi --prepare <id> --revision <revision> --format json
willow edit preview --source example/parallel_benefit.wi --transaction <transaction>
willow edit validate --source example/parallel_benefit.wi --transaction <transaction>
willow edit apply --source example/parallel_benefit.wi --transaction <transaction>

# Only when an interrupted transaction requires recovery:
willow edit recover --source example/parallel_benefit.wi --transaction <transaction>
```

Substitute the candidate, revision and transaction values returned by the preceding
commands. For projects, use `--project-dir DIR` in place of `--source FILE`;
manifest discovery selects the transaction workspace. The existing `--root DIR`
option remains supported, but cannot be combined with either selector.
Generated bindings use readable names such as `first_task`; numeric suffixes avoid
existing names, while the join retains the original binding, such as
`let first = first_task.join();`.

### Comparing verified results

`willow verify-edit --base BASE` compares edited function results when both
revisions are `@pure @verified` and their implementation proofs succeeded.
Text, `--explain` and JSON report proven equivalence, a concrete difference with
inputs and both results, or an explicit reason why the result was not checked.
The comparison uses the intersection of the old and new `requires` domains;
an empty intersection is vacuously equivalent. Checked arithmetic, including
possible overflow, must verify before a result claim is made.

The JSON behavior evidence uses `PROVEN`, `DIFFERENT`, `UNKNOWN` or `UNSUPPORTED`.
Counterexamples contain one SMT model's input values and `old_result` and
`new_result`; `input_symbols` maps solver input names to parameter names.
Pure concrete arithmetic, branches and immutable values use the existing
verifier encoding. Abstract calls and loops currently return `UNKNOWN`;
heap verification, changed signatures/data definitions and unverified functions
are not compared. Renames retain conservative impact reporting.

Proven equivalent body-only edits omit their impacted callers. Other effect,
contract, call-target and API changes retain their own impact evidence.
A result difference does not change the default exit policy. Add
`--fail-on result-change` to count a concrete result difference as a policy
violation (exit 1 for a complete report); existing incomplete/error codes remain.
Both the default schema and `--schema v4` carry this result evidence.

This compares only verified function results. It does not establish equivalence
of I/O, mutable state, retries or duplicate execution. See
[`verified_result_comparison.wi`](../example/verified_result_comparison.wi).
