# Agent instruction interface

Run `willow agent instructions codex` or `willow agent instructions claude`
to print the instructions produced by the current binary. `--format json`
returns one JSON object, not the NDJSON event stream:

- `schema_version`: 1, the instruction-response envelope version.
- `agent`: `codex` or `claude`.
- `instruction_schema`: 1 for check/build instructions and 3 when direct semantic commands are available. This is independent of package,
  manifest, and toolchain protocol versions.
- `capabilities`: boolean fields `machine_check`, `machine_build`,
  `symbol_query`, `references`, `callers`, `impact`,
  `structured_edits`, `direct_refs`, `direct_symbol`, `direct_type`,
  `direct_effects`, `direct_impact`, `direct_rename`.
  Disabled capabilities omit their command examples.
- `markdown`: the generated managed section, including its markers.

The driver supplies command examples from the modules owning their CLI syntax.
Query examples serialize the compiler's public query request type. Codex and
Claude share the same core; only the agent wrapper differs.
`agent instructions` and managed `agent sync` use the current generator.

Schema 3 makes refs, symbol, type, effects, impact and rename the ordinary
workflow. It uses human output first and project-relative file:line:column
positions, leaving IDs, byte offsets and request JSON to advanced integrations.
Semantic identity comes from the compiler; text search remains useful for
navigation, comments and strings. Ambiguity is resolved using returned selectors.
Coverage and truncation must still be read. Rename may be previewed with
`--dry-run`, then run directly; there is no manual prepare/validate/apply sequence.
A disabled direct rename capability alone enables the legacy edit fallback.
After modifications run `willow check .`, and build when executable validation
is needed. Advanced query/edit integrations use current-source queries and reject
stale revisions.

Generated instructions explain default persistent-cache admission and the
`WILLOW_QUERY_CACHE=0` opt-out. Initial check/build population is calibrated;
unprofitable or changed inputs use clean analysis without recurring population.
Semantic queries only read snapshots. Explicit `WILLOW_QUERY_CACHE=1` preserves
incremental diagnostics and may incur more work than a clean check.

`willow agent sync` examines AGENTS.md and CLAUDE.md in the current directory.
It prints instruction-version transitions and asks `[Y/n]` before updating;
`--yes` accepts updates, while non-TTY use without it leaves files unchanged.
Only text between the standalone `<!-- BEGIN WILLOW MANAGED -->` and
`<!-- END WILLOW MANAGED -->` markers is replaced. Outside bytes are preserved.
Missing files and files without a managed block are untouched.
Malformed, duplicate or inline markers fail before updates begin.
Each changed file is checked again before atomic replacement; this is not
a multi-file crash transaction. Unchanged instructions report already current.

Golden files in tests/fixtures/agent cover check/build and direct-command instruction schemas and both
wrappers. The bootstrap integration test executes the direct references, type,
effects, impact and rename workflow, then checks the modified program. Sync tests
verify schema upgrades, preservation of user text and malformed-block rejection.

## Semantic edit loop

Choose the Git base before editing. Use `willow overview .`, refs, type, effects
and impact to answer the relevant structure and dependency questions. After the
edit, run `willow check . --format ndjson`, then
`willow verify-edit --base BASE --format json`. Fix problems, repeat verification,
run focused tests, and review the source diff. Verification complements tests.

`verify-edit` emits one `willow.semantic-diff.v3` JSON document, not NDJSON
protocol events. Exit codes: 0 complete without policy violations; 1 contract or
requested policy violation; 2 command failure; 3 incomplete evidence. Reject
incomplete evidence even when the change list is empty. Add
`--fail-on effect-growth` to reject new effects; use `--explain` for human output.

Within a verification invocation, the target analysis reuses the base compiler
revision. Changed bodies and affected reverse dependencies invalidate compiler
queries. Source and dependency captures and compiler configuration delimit reuse;
no verification cache survives a process/compiler replacement. Report comparison
skips equal semantic-index subtrees while retaining existing contract violations.
Input capture, fresh declaration discovery, snapshot construction and output
serialization still depend on total input/output size; query reuse does not make
these phases proportional to the edit alone.

The `direct_parallel` capability adds `willow parallel module::function --format
json --all --explain` to optional analysis. Read the strict proof policy, exact
group, prerequisites, coverage and budget before considering a spawn/join edit.
Unknown/blocked results do not authorize a rewrite; a proven rewrite does not
predict a performance benefit. The query never edits or executes source. Any edit
still needs its own authorization and focused behavioral validation. Re-query
after changing code, configuration or dependencies. The direct response schema
is [parallel-v1.schema.json](parallel-v1.schema.json).

For `execution.model: immediate_join`, inspect the separate argument/start/join
events and the region's `event_dependencies`. This represents
`(spawn f(args)).join()` in the colorless language. A normal call-result binding
uses `call_result` for the proposed task form. Keep argument expressions in the
parent and in source order within the selected group; copy their values before
starting children. A proven finite/pure group can evaluate its inputs before
intervening dependent statements. Preserve evaluation order inside every call
and expression. Preserve source execution order for operations with possible
failure, unknown progress or incomplete evidence; their completion-to-input
edges are required even when their scalar memory is independent. For
`a=f(x); b=f(a); c=f(y)`, the `a,c` group can start together; `b` still waits
for `a`'s join. See `example/parallel_dependency_levels.wi`.
Keep every completion-to-use dependency, then start the proven independent group
and join all its results before their uses. Do not delay a producer's join past
a consumer's argument evaluation. Do not infer safety for existing handles or
arbitrary waits. Finite progress requires supported straight-line bodies and
acyclic callees; `no_wait` and `@verified` alone do not suffice.

After an authorized edit, re-query the new revision, use the existing
edit prepare/preview/validate/apply workflow, and run compiler checks plus focused
behavioral comparisons at multiple worker counts. Preserve signatures and caller
contracts. See `example/parallel_overlap.wi` for ordinary, immediate-wait and
explicit-overlap forms; a proven result is not a patch or review approval.

Groups include independent scalar expressions and local assignments. A proven
`snapshot_spawn_join` group snapshots scalar inputs in the parent, then computes
pure expressions in child closures over those immutable copies. Never capture
the original mutable bindings. See `example/parallel_scalar.wi`. A group with
`transformation: none` and `rewrite.unsupported` proves only independence; keep
its execution sequential. A mixed level may also contain a supported binding
subgroup. These are overlapping views, not two rewrites to apply together.

`unordered_pairs: proven` applies only to two distinct operations in the same
region when neither reaches the other through dependency edges. It covers
cross-level independence without listing every pair. A direct-edge-only check
is insufficient. An ordering path, a barrier or `unordered_pairs: unknown`
prevents this proof; the relation never establishes rewrite safety.

A `rewrite.contract` reason can originate in an enclosing declaration or a
transitive caller. Inspect its declaration origin and detail, along with any
unknown inherited obligations; data independence alone does not discharge it.
Human reports disclose proof assumptions, cancellation policy and evidence limits.

Treat `cleanup.unwind` as a limit on the proposed spawn/join rewrite even when
independence is proven: a deferred caller can execute during panic unwinding.
Inspect its origin and certainty. A visible recovery call does not establish a
safe suspension proof in this query; retain sequential code when safety is unknown.


## Adjacent-call suggestions

The `suggest_parallel` capability exposes `willow suggest parallel [SELECTOR]` and explicit revision-bound preparation. Use `--format json --all --explain` to inspect eligibility, benefit, coverage and witnesses. Only ELIGIBLE may be prepared; UNKNOWN/BLOCKED is never edit authorization. Preparation requires `--prepare ID --revision REV` with matching source/project scope and no selector. Preview, cold validate, explicit apply and requery remain separate steps. See [the suggestion protocol](PARALLEL_SUGGESTIONS.md) and [schema](suggest-parallel-v1.schema.json). Compilation is necessary but does not establish behavioral equivalence.

Private-region suggestions instantiate parameter reads/writes at each call. Distinct names never prove disjointness; inspect alias, retention and loan witnesses. Generic objects use checked instantiated fields. Explicit constructors preserve freshness only with checked isolation or nonretention; initializers inside arguments still contribute their effects and loans. Reference-slot proofs include immutable values such as String. Straight-line local reassignment updates only the target identity; conditional rebindings and mutable captures remain conservative. Field references preserve owner identity: sibling fields may be disjoint, but aliases and whole-object overlaps still conflict. Declared exclusive references conflict even for unused/read-only arguments. Callee branches union accesses and hazards; caller branches remain rewrite barriers. Argument evaluation stays in source order in the parent. Snapshot each value after its own evaluation: a nested reference replacement invalidates later binding reads, but preserves earlier copied values. A non-Sync object loan also forbids later parent reads of that object or its fields. Check later argument accesses against the earlier live task, and preserve result dependencies through joins. Static estimated_work and profitability are heuristics, not measured speedups. Explicit spawn/join preserves public signatures and leaves inner synchronous calls unchanged.

`willow parallel SELECTOR --extended` opts into `extended-v1`; see [the proof contract](PARALLEL_EXTENDED.md). Inspect each opportunity and scope separately. Only `rewrite_safety=proven` plus `edit_available` permits preparing its ID through `suggest parallel`; cold edit validation and review remain required. `--profile FILE` only changes benefit estimates.
