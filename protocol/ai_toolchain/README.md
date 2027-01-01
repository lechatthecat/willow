# Willow toolchain protocol V0 (schema version 1)

## Direct semantic commands

For interactive work, use `willow refs order::Order::qty`, `willow symbol
order::Order::qty`, `willow type src/order.wi:18:12`, `willow effects
order::submit`, `willow impact order::submit`, or `willow rename book::min
smaller`. These commands resolve names through compiler semantics in one process;
no saved snapshot, request file, manual identity or byte offset is required.
`references` aliases `refs`. Project discovery searches for `project.toml`;
use `--project-dir DIR` or `--source FILE` to select an explicit analysis scope.

Selectors are qualified/unqualified semantic names or file:line:column (one-based
Unicode scalar columns). Ambiguity returns reusable candidate selectors without
choosing a candidate. `--kind`, `--module` and `--package` narrow selection.
Invalid positions fail rather than being clamped. Display paths are project-relative;
`--absolute-paths` requests absolute paths for read queries. Human output is the
default, with coverage and truncation visible. References show at most 50 entries;
`--all` removes the limit, `--show-id` exposes identities and `--explain` retains
detailed evidence. `--format json` returns one `{schema,kind,status,result}`
object; `--format ndjson` writes that same object on one line. Exit codes are
0 for success, 1 for resolution/analysis failures and 2 for invalid arguments.
This direct-command envelope is separate from the event-stream protocol below.

An inherited `Sub::member` selector returns `unknown` with the declaring
`Base::member` first in `suggestions`, for both fields and methods. Retry that
declaration selector with any direct command. Rename history also routes an old
field name through subclasses to its new declaration name. Private base fields
are not suggested through subclasses in other modules. Inherited suggestions
include `suggestion_candidates` with each declaration's `selector`, `kind` and
location; a field and method sharing a name remain distinct candidates. Use
`--kind field` or `--kind method` when retrying their common selector. See the
[runnable field example](../../example/inherited_field_selectors.wi).

Inherited method copies are not listed under implementing classes in `impact`
or `overview`, whether or not a class is instantiated. They use the source
method's selector instead; explicit overrides keep their own selectors. Default
interface bodies are marked `(default)` with an inherited-copy note. `effects`
and `overview` expose `is_default: true` for a selected/default declaration;
`impact` marks its canonical node with `kind: "default-method"`. Impact combines
reached copies into one source node, retaining the shortest caller distance and
the union of their effect states. Effects selected directly on the interface
method describe its default body, not the union of overrides.

Names and selectors in these listings can be reused with `symbol`, `effects`
and `refs`. JSON evidence continues to use opaque function IDs for graph links;
these IDs and unresolved operation descriptions are not symbol selectors.

Rename uses compiler-owned structured edits, checks its source/configuration
revision, validates a candidate, and applies under the existing workspace lock.
`--dry-run` only returns the prospective diff. Failed direct apply rolls back
files it actually published, preserving differing concurrent edits. An OS-level
rollback failure reports the recovery transaction. Ordinary filesystem readers
may observe intermediate files; cross-file isolation is for cooperating clients.
The transaction ID is hidden on success unless `--verbose` is set. Unsupported
coverage or ambiguous names fail without a text-replacement fallback.

The existing `query --requests`, `impact --function/--revision` and `edit`
protocols remain available for batch/external integrations.

## Event-stream protocol

`willow check main.wi --format ndjson`, `willow build main.wi -o app --format ndjson`
and `willow run main.wi --format ndjson` emit UTF-8 NDJSON on stdout. Each line
is an independent JSON object. These commands accept
project directories and existing compiler flags. `--format human` selects ordinary output.
`--protocol-version 1` optionally requires this protocol. Unsupported versions
fail before compilation, using the server version 1 envelope for the rejection.
V0 machine mode supports check/build/run. Debug and IR dumps require human mode;
package operations have their own machine envelopes.

Every event has `schema_version: 1`, an opaque `stream_id`, zero-based contiguous
`seq`, `event`, `code`, and object `data`. One request owns one stream.
`request.started` (WT0001) is first; `request.finished` is last, with `status`
(ok/error), `exit_code`, and display-only `message`. Compiler requests use
exit codes 0/1/2; a successfully compiled `run` preserves the application exit
code (128 + signal on Unix signal termination). Success uses WT0000;
invalid arguments WT1001 (exit 2), unsupported protocol WT1002 (exit 2), diagnosed
compilation failure WT2001 (exit 1), other compiler/project/IO failure WT2002
(exit 1). Application failures use WT2002 with their exit code. Diagnostic events use stable E/W codes, with severity, message, labels,
notes, helps, and fix suggestions. Labels/fixes contain spans and resolved file
paths (null if unavailable). Byte offsets are zero-based and end-exclusive;
line/column are compiler one-based coordinates (zero means unavailable).
Internal file IDs are local to the request, not cross-request identities.
Each diagnostic also carries `cascade` (bool) and `root_cause` (the `seq` of the
diagnostic it likely follows from, or null). A request's diagnostics are written
roots first, then cascades, so fixing the roots and re-checking is the intended
loop. Cascade marking is a heuristic: later errors in a file after its first
lexer/parser error (E005x/E010x) cascade from that error, and a type error
(E02xx) on the line of an earlier name-resolution error (E035x) cascades from it.
Warnings are never cascades.

Human messages are not machine discriminators. Consumers ignore unknown fields
and event/code values within a supported version. Existing names, field types
and meanings require a new version for incompatible changes. Clients reject
unsupported versions; no implicit major-version fallback. Missing terminal
events, invalid JSON, unexpected seq, mixed streams or mismatching process exits
are transport/incomplete-request failures, never success. Broken pipes and
abrupt termination cannot guarantee a terminal event.

Stderr is unstructured human/tool output, outside the protocol. Cargo/linker
stdout goes to stderr. `run --format ndjson` sends application stdout to stderr
to preserve the event stream and reports the application exit status in
`request.finished`. Ordinary run preserves application output and status.

## Boundary and scope

The willow user driver owns argument/protocol adapters and statically links
willow_compiler. CompilerSession check/run emitter
methods perform the real project-aware frontend once, then (build/run only) native
generation/linking. There is no subprocess compiler wire ABI in V0. Driver and
library versions are built together; NDJSON is the externally versioned boundary.
The driver does not parse Willow or reconstruct compiler graphs. Library callers
own their diagnostic writer; ordinary callers retain HumanEmitter. Runtime
auto-build remains. No AI analysis runs on ordinary builds and no compiler or
protocol dependencies enter distributed applications.

The archived prototype is not the public contract. V0 adds lifecycle/version
rejection, stable command failures, build diagnostics, project check, and a user
driver to the existing diagnostic/check foundation. Later protocol revisions
add impact, queries and structured edits; their contracts are
documented below and in the linked protocol documents.

CLI query and impact payloads store the workspace path once in `workspace` and
set `path_encoding: "workspace-placeholder-v1"`. Paths under that workspace use
`${workspace}/rest`. Opaque IDs are never rewritten. Rust callers can use
`willow_compiler::ai::expand_output_paths` to expand response paths. Position
queries and `impact --file` accept the returned `${workspace}` paths. Library
query results retain absolute paths. If a payload already contains a literal
`${workspace}` prefix, compaction is skipped to preserve unambiguous decoding.

The machine-readable envelope and known payloads are defined in [toolchain-v1.schema.json](toolchain-v1.schema.json). Unknown additive fields and events remain permitted.

Agent instruction generation, capability flags and managed sync are documented
in [AGENT_INSTRUCTIONS.md](AGENT_INSTRUCTIONS.md).

## Advanced integration

Structured editing is documented in [STRUCTURED_EDITS.md](STRUCTURED_EDITS.md),
including isolation and recovery boundaries. Each query invocation analyzes the
current source and returns its revision. Re-query after changing source or configuration.

There is no saved baseline file format. Use direct semantic commands for
current-source facts and `query --requests` for batched integrations.

V2 query batches use [query-v2.schema.json](query-v2.schema.json). `symbols`
lists compiler-resolved declarations. It accepts optional AND-combined filters
`name` (exact), `prefix`, `module` (logical module path) and `symbol_kind`, plus
`limit`; the result adds `total` (matches before `limit`) and `truncated`. Prefer
filtered requests: an unfiltered list grows with every binding and parameter.
`symbol-at` takes a file and byte offset.

Typed results keep the exact compiler tree in `ty` (a flat node array rooted at
index 0; child indices are traversal order, not parameter order) and add
`type_display`, a source-like spelling such as `fn(shipping::Parcel) -> i64`.
Its names are canonical across modules: the root package's types are
`module::Name`, a dependency's are `package::module::Name`, and a bare name
declared or item-imported as a type in the declaring module is replaced by the
target's canonical name. Builtins and type parameters keep their spelling.
`type_display` appears on declarations in `symbols`, `symbol-at`, `symbol-info`
and on `type-at` results. Use it for reading; compare types by `ty`.
`symbol-info` and `references` accept either a callable ID or a declaration ID
in the `function` field. Source declarations and references include
bindings, parameters, types, type parameters, fields, enum variants, imports,
modules, methods and constructors. Builtins have no source declaration location.
Reference results include value/import uses and possible virtual dispatch;
signature-compatible indirect calls remain unresolved candidates, not resolved
references. `type-at` includes checked declaration types and expression types.
Successful query envelopes carry `revision` and `result`; an invalid revision
returns top-level `status: stale` before lookup. Unknown positions/identities,
ambiguous source positions and incomplete evidence remain distinct.

Effect responses and impact objects carry `schema: "willow.effects.v4"`.
Effect responses have `effects`; each impact node has the same `effects` array.
Every array contains all seven runtime capability bits, including absent effects:

```json
{"effect":32,"state":"may","evidence_kind":"compiler-proven","assumption":null,"witness":{"function":"...","location":{"path":"main.wi","start":12,"end":17},"operation":"division"},"unknown_reasons":[{"code":"indirect-call","location":null}]}
```

`may` means an operation witness exists, not that execution is inevitable.
`unknown` means only an uncertain bound is available. `none` means neither a
witness nor uncertainty remains in the analyzed graph. Evidence wins over
uncertainty for `state`, but `unknown_reasons` remains populated. Indirect-call
candidate bodies alone cannot establish `may` for the indirect caller.

For allocation, blocking, suspension, panic and I/O, the state comes from the
compiler's summary of the function, the same one `willow check` uses for
`@effects` contracts and lock checks. That summary follows the function values
each caller actually passes. `bounds.judged` holds it as three bit masks:
`proven` bits are `may` with `evidence_kind: "compiler-proven"`, `bound` bits
are `may` with `evidence_kind: "conservative-bound"` (no witness reaches the
bit, but a function value the compiler could not narrow might reach it), and
`unknown` bits are `unknown`. A bit in none of the masks is `none`. When no bit
is `unknown`, every callee is resolved and `proven` bits carry no
`unknown_reasons`.
Reasons include `indirect-call`, `unresolved-callee`, `incomplete-flow`,
`missing-body`, `external-interop`, `missing-witness` and `missing-source`.
One representative location per reason category is retained; null means no
source location is available. This bounded summary does not enumerate every
transitive cause or every possible execution path.

Effect response bit masks are reported in `bounds.runtime` and
`bounds.compiler`. Bounds are conservative inputs to safety decisions;
**unknown must be treated as possibly present**. `status`
describes query/evidence availability, not any individual effect's state.
Detailed `effect_evidence`, local `compiler_witnesses` (`--explain`), and
`unknown_causes` supplement the summary with operation and task relationships.
Impact's outer `unknown`/`truncated` describe graph discovery coverage, not the
per-effect states, which use the full analyzed graph even when output is limited.
Snapshot storage and toolchain event envelope versions are unchanged. These
capability facts do not prove external business writes or predicate feasibility.

Package-aware analysis adds `identity: {package, module, symbol}` to callable,
source-symbol, reference and impact-node results. `package` contains `name`,
`version`, `revision` (null for live path packages), and `source`. Logical module
paths and package identities do not include consumer dependency aliases. Existing
opaque IDs and source locations remain revision-scoped. Non-callable members use
owner-qualified symbols (for example `Box::field:value` and
`Choice::type-parameter:T`). Parameters and bindings additionally carry their
declaration token's byte offset (`first::parameter:x@42`); this distinguishes
shadowing, sibling scopes and lambda bindings within a named owner. These local
identities are revision-scoped and can change when source offsets change.
References carry the same identity as their target declaration. Single-file/legacy
analysis without a PackageGraph reports null identities. Impact includes
`external_dependencies` with `from`, `target`, and `relation: "callee"` for
cross-package calls from discovered nodes (including outgoing boundary edges).

Use package commands as the planning interface:

1. Run `willow update --dry-run --format json` (or `willow add ... --format json`).
2. Put its complete report object into a V2 request's `delta` field:
   `{"kind":"affected","delta":<report>,"tests":["<test FunctionId>"]}`.
3. Run `willow query --requests requests.json` in the project. As with other
   query batches, requests.json is an array; omitted revision binds to this
   invocation.
4. Use the returned modules/symbols/tests to select checks. Review the plan before
   applying the package mutation; the query itself never edits manifests or locks.

`affected` matches full before/after package identities from direct and transitive
changes, ignoring alias-only changes. It returns a conservative reverse import
closure and all declarations within that closure, including type-only consumers.
The indexed graph is limited to modules loaded from the selected entry point.
`tests` is an explicit caller-supplied list of test FunctionIds: no naming
convention or unloaded test discovery is assumed. Unknown test IDs produce
`incomplete`; unmatched package identities are returned explicitly (a planned
new revision will normally be unmatched in a pre-update analysis revision). Empty change
sets return empty results. Invalid report schema/kind/success state returns
`invalid-delta`; stale revisions retain the existing top-level `stale` response.
`module_visits` and `edge_visits` expose closure work per request, excluding the
one-time session index construction and JSON output serialization.

## Rust bridge queries and repair

See [Rust bridge query, update impact, and repair](RUST_BRIDGE.md) for standalone
and batch queries, external dependency boundaries, read-only update previews,
and the combined Cargo/declaration/caller diagnostic workflow.

## Parallel opportunity reports

`willow parallel SELECTOR` inspects one checked function or method. It accepts
`--source FILE` or project discovery/`--project-dir DIR`, the ordinary selector
filters, `--format human|json|ndjson`, `--explain`, `--all`, `--absolute-paths`
and `--show-id`. It uses the direct schema-1 envelope and exits 0 for a report,
1 for unavailable analysis or selection, and 2 for invalid arguments. There is
no apply mode. The command does not build or run the selected program.

[parallel-v1.schema.json](parallel-v1.schema.json) describes the response.
Source-ordered segments contain indivisible statements or conservative barriers.
Call-result bindings additionally expose `execution`: parent `arguments`, child
`start` and completion `join` event IDs, plus exact call/join locations. Its
`model` is `call_result` for a proposed task version of an ordinary call, or
`immediate_join` for `(spawn f(args)).join()`, or `scalar_expression` for a
pure scalar binding. The immediate join is the current
colorless language's immediate task wait. Recognition uses the checked Task
receiver and join intrinsic, never a user method's spelling alone.
Region `event_dependencies` expand the statement graph into these phases.
`task.arguments` orders evaluation before start, `task.completion` orders start
before join, and `evaluation.order` preserves parent argument source order
within each execution level (the levels used for proven candidate groups).
For a proven finite/pure group, its inputs may be evaluated before intervening
dependent statements. For example, `a=f(x); b=f(a); c=f(y)` can evaluate the
inputs of `a,c`, start both children, join them, then evaluate `b`'s input.
Evaluation order inside each expression/call stays unchanged. There is no
unconditional source-order chain from `b`'s input to `c`'s input: that would
incorrectly prevent their proven group's overlap. Evaluations that may fail,
diverge or lack complete evidence also have source-ordered completion-to-input
edges; these ordering prerequisites contribute to downstream candidate levels.
Pure operations remain subject to their data edges. Unknown/blocked groups may
show memory independence without permitting overlap or reordered execution.
Data edges leave the producing join and enter the consuming argument event;
unsplit statements retain their operation IDs. These edges describe a proposed
schedule and authorize overlap only for a group with proven rewrite safety.
They never authorize moving work across a barrier or dropping statement edges.
Operation ranges include the entire statement; operand and dependency locations
identify the compiler's exact expression/access sites. `cfg_flow` and `cfg_node`
refer to captured compiler flow facts; null means unavailable. Memory identities
are revision-scoped resolved declarations, including distinct shadowed bindings.
Missing memory facts have `footprint.complete: false`, never an empty proof.
For a complete scalar footprint, `escape` and `retention` being `proven` mean
no reachable storage escapes or is retained by the operation.

The current `strict-v1` policy proves only finite scalar computations with
complete resolved call summaries and no observable failure, synchronization,
retention or cleanup. Arguments execute in the parent; their reads and effects
are part of the operation. A call summary's parameter reads substitute the
caller's actual argument reads. Reference arguments and unmodeled heap paths
remain conservative. Recursive summaries reach a bounded monotone fixed point;
recursion does not establish termination. Native/unknown dispatch cannot supply
an absent effect or footprint by omission.
Termination requires supported straight-line operations and acyclic resolved
calls for every child. Neither `no_wait` nor `@verified` alone is a termination
proof. Verified loop variants are not consumed by this policy. The intrinsic
failure/suspension bound of an immediate join is discharged only by the same
finite, nonpanicking child proof; argument and child failure evidence stays
binding. Existing task handles, multi-task joins and opaque waits retain their
lifetime boundaries. Ordinary check/build and generated program code are unchanged.

`independence`, `rewrite_safety` and `benefit` answer different questions.
A candidate identifies an exact group of at least two operations, result bindings,
and prerequisite operations. Topological levels include plain scalar expressions
and local assignments and preserve dependent chains; they are not a claim of
maximum parallelism. A mixed level also retains its supported result-binding subgroup when
that subgroup has at least two members. There are at most two groups per level,
without enumerating pairs or subsets. Groups containing assignments or unsupported
operations have `transformation: none` and `rewrite.unsupported` evidence.
Only `rewrite_safety: proven` supports considering the indicated `spawn_join` or
`snapshot_spawn_join` transformation. The latter snapshots scalar reads in the
parent and evaluates pure expressions in child closures that capture only those
immutable copies; never capture the original mutable bindings. Call arguments
also remain in the parent. See `example/parallel_scalar.wi`. Other operations
must retain their dependency order and region boundaries. A blocked capture or
unknown progress property never authorizes an alternative execution mode.
Benefit currently remains `unknown`; no speedup or cost estimate is implied.

Within one region, `unordered_pairs: proven` certifies data independence for
any two distinct operations with **no dependency path in either direction**.
This compact relation also covers pairs in different topological levels; it
does not certify every pair in the region. An ordering path remains binding,
even without a direct edge. `unknown` supplies no pair proof. Never apply this
rule across a barrier, and never infer rewrite safety from it. Consumers can
check reachability on demand without the producer materializing all pairs or
a transitive-closure matrix. Display limits retain whole regions; analysis
budget exhaustion downgrades the relation to unknown.

Proofs exclude resource exhaustion and unobservable scheduler/GC bookkeeping.
A proven group's children cannot expose task identity, retained storage, external
effects or cleanup after cancellation of their parent. Additional cancellation
observation is accepted only for these finite, unobservable scalar computations;
other cancellation-sensitive work is not proven. The report states this policy.

Presentation keeps complete segments within a 50-operation default limit;
`--all` removes that cap. `coverage.total/shown/truncated` describe presentation,
while `coverage.complete` and `budget.exhausted` describe available analysis.
A large indivisible segment can therefore be omitted entirely; request `--all`
to inspect it. Analysis is limited to 2,048 statements and 16,384 expressions
per body. `budget.total_statements/analyzed_statements` count the selected body's
source statements, independently of synthetic budget markers. Exhaustion in a
required callee summary also sets `budget.exhausted`. Summary witnesses retain
one origin per reason category;
`evidence_truncated` discloses shortened or coalesced evidence. Counts in
`budget.work` cover query capture, summary propagation and dependence construction,
not frontend parsing/type checking or JSON serialization.

Reports are cached only within their immutable compiler revision. Each new
invocation recomputes from checked current source/configuration, including imported
bodies and native assumptions. Re-query after any edit. Normal check/build and
other semantic queries do not request parallel facts. Applying a transformation
is a distinct, explicitly authorized edit, followed by compiler checks, focused
behavioral tests and measurement when performance matters.

The rewrite proof also checks enclosing and transitive caller contracts against
introduced task allocation, join suspension and retained failure checks.
`rewrite.contract` preserves data independence while blocking an incompatible
rewrite; its `detail` and declaration `origin` identify the restriction. These
obligations are propagated once per effect over the existing compiler call graph,
including dispatch routes and the suspension mask on spawn-only edges. Effective
inherited method obligations that are unavailable to this query stay explicitly
unknown. When the checked workspace contains inheritance or conformance, method
bodies (including base implementations reused by a derived class) conservatively
carry that uncertainty. The query does not reconstruct inheritance or accept
missing contracts.
`budget.work.contract_nodes/contract_edges` include this bounded graph work.

Human reports include the assumptions and cancellation policy. Reason entries
show certainty, declaration/callee origins and `evidence_truncated`, including
coalesced evidence. `--explain` also prints each operation's reasons; operations
without a candidate still expose their reasons in the default report.

The rewrite check also follows calls made while a Willow lock is held. It uses
resolved compiler call sites and the shared AST walker, including nested callable
bodies, and propagates the no-wait restriction through ordinary calls. Starting a
child task masks its suspension as in the compiler effect model. The originating
locked call is retained as proof evidence. `budget.work.contract_scope_events`
counts this query-only traversal; nested locks do not cause repeated body scans.

Deferred cleanup is another caller-context restriction. A helper reached from a
`defer` body can run while a panic is unwinding, when an introduced join may abort
instead of suspending. `cleanup.unwind` keeps data independence separate and marks
rewrite safety unknown when safe suspension has not been established. It carries
the originating deferred call and propagates through ordinary transitive calls;
a child task does not inherit the parent's unwind context. The query currently
keeps this uncertainty even after a visible `recover()` or for normal-return
cleanup because recovery and execution-order facts are not available in its
snapshot. The compiler and runtime still permit supported recovered cleanup;
the query does not infer that permission from missing context facts.


## Adjacent-call suggestions

The `suggest_parallel` capability exposes `willow suggest parallel [SELECTOR]` and explicit revision-bound preparation. Use `--format json --all --explain` to inspect eligibility, benefit, coverage and witnesses. Only ELIGIBLE may be prepared; UNKNOWN/BLOCKED is never edit authorization. Preparation requires `--prepare ID --revision REV` with matching source/project scope and no selector. Preview, cold validate, explicit apply and requery remain separate steps. See [the suggestion protocol](PARALLEL_SUGGESTIONS.md) and [schema](suggest-parallel-v1.schema.json). Compilation is necessary but does not establish behavioral equivalence.

The explicit [extended policy](PARALLEL_EXTENDED.md) adds `parallel --extended`, lexical scope reports, checked opportunities, synchronization evidence, `--profile FILE`, and the revision-bound compiler batch API. Strict-v1 remains the default.

### Comparing verified results

`willow verify-edit --base BASE` compares edited function results when both
revisions are `@pure @verified` and their implementation proofs succeeded.
Default text reports proven equivalence, a concrete difference with inputs and
results, or `not checked`. `--explain` and JSON also retain the explicit reason
why a result was not checked.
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
[`verified_result_comparison.wi`](../../example/verified_result_comparison.wi).
