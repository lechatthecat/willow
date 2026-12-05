# Safe adjacent-call suggestions

`willow suggest parallel [SELECTOR]` reports compiler-proven opportunities to
overlap adjacent ordinary calls or immediately joined explicit tasks. An omitted
selector scans the selected source/project. `--source FILE` and `--project-dir DIR`
use the normal discovery rules. Name and file:line:column selectors use the same
resolver as `symbol` and `effects`; ambiguity is an error even with `--all`.

## Choosing a proof scope

`willow parallel SELECTOR` explains an entire function's dependency graph using
the conservative, scalar-oriented `strict-v1` proof policy. `willow suggest
parallel SELECTOR` checks adjacent call windows for exact, legal source rewrites.
They share checked bodies and analysis infrastructure, but suggestions also use
checked immutable/private-region identities, parameter summaries and loans.
These are different proof scopes; one result is not a verdict on the other.

| Result | Meaning | Permission to rewrite |
| --- | --- | --- |
| `unknown` / `UNKNOWN` | A required fact is unproven in this command's scope. It does not demonstrate a conflict. | None |
| `blocked` / `BLOCKED` | A dependency, hazard or policy prevents the proposed overlap or transformation. | None |
| `independence: proven` | No modeled dependency between the reported operations. | Insufficient by itself |
| `rewrite_safety: proven` | The reported transformation also satisfies the query's safety obligations and assumptions. | An analysis result; `parallel` does not prepare edits |
| `ELIGIBLE`, `edit_available=true` | The exact adjacent-call rewrite satisfies all suggestion obligations. | May explicitly prepare, preview and validate this revision-bound edit |

For example, [parallel_proof_scopes.wi](../../example/parallel_proof_scopes.wi)
creates two distinct `Label` objects and calls `normalize` on each before printing
their codes. Compare the same source and function:

```sh
willow parallel main --source example/parallel_proof_scopes.wi --all --explain
willow suggest parallel main --source example/parallel_proof_scopes.wi --all --include-unknown --explain
```

`parallel` reports `memory.alias-unknown` and `ownership.capture` with
`certainty=unknown` for the two calls: its scope does not prove their private
storage. `suggest parallel` proves their disjoint private regions and reports
that pair as `ELIGIBLE` with `edit_available=true`. This is a lack of proof in
the first command, not contradictory evidence. It does not make every statement
in `main` safe to overlap, override a blocked obligation, or allow an unknown
candidate to be prepared. If both calls use the same object, the suggestion must
also refuse the rewrite. Both commands remain fail closed.

Use `parallel` for the whole-function graph and `suggest parallel` to investigate
adjacent-call rewrites, including when a graph query lacks a private-region proof.
For an eligible candidate, continue with the [explicit edit workflow](#explicit-edits)
below, keeping the same source/project and revision. Eligibility is about safety;
profitability remains a separate estimate.

## Protocol

Human output is the default. JSON and NDJSON each emit one direct-command
envelope, with `schema: 1`, `kind: "suggest.parallel"`, `status`, `revision`,
`diagnostics.warnings`, and `result`. This is not the check/build event stream.
The result uses `willow.suggest.parallel.v1`; the versioned
[JSON schema](suggest-parallel-v1.schema.json) defines the fields.
Exit codes: 0 completed query (including zero candidates), 1 resolution/analysis
or preparation failure, 2 invalid arguments. Consumers must reject unknown schema
versions, never parse the human explanation to determine eligibility.
Both commands include `result.guidance` in JSON/NDJSON and the same explanation
in human reports and command help. This additive explanatory field describes
scope and next steps; machine consumers must still use structured proof,
certainty, eligibility and edit-availability fields for decisions. Older schema-1
reports may omit `guidance`.

Each candidate has a revision-bound opaque ID, resolved function identity,
selector, two full statement spans, eligibility, profitability, obligations and
edit availability. Each obligation carries a stable reason code, source witness,
optional transitive origin, and explanatory detail. Spans use UTF-8 byte offsets;
display columns count Unicode scalar values. Paths are relative to the source or
project root unless `--absolute-paths` is requested.

`ELIGIBLE` discharges every required safety obligation. `BLOCKED` identifies a
demonstrated dependency or incompatible policy; `UNKNOWN` lacks a required fact.
Both forbid automatic preparation. Effect MAY is a conservative possibility,
not a claim that every execution exhibits the effect. Profitability is separate;
`estimated_work` counts checked expression visits plus transitive callee work,
using saturating arithmetic. It is a static heuristic, not a time or speedup
measurement. Small straight-line pairs (at most 32 units) rank
`LIKELY_NOT_BENEFICIAL`; pairs with at least 256 units rank
`LIKELY_BENEFICIAL`; the middle range and unresolved costs remain `UNKNOWN`.
Unresolved costs rank above tiny pairs but below larger known costs. Stable source
order breaks ties. Allocation, worker availability, bandwidth, optimizer removal
and spawn/join overhead can dominate these estimates; benchmark explicitly before
claiming a speedup.

Default presentation retains eligible candidates, up to 50. `--include-unknown`
also exposes uncertainty; `--explain` includes blocked candidates and evidence.
`--all` removes the display limit. Totals and coverage describe the analyzed
scope, including filtered candidates; `truncated` means some candidates are not
shown. An incomplete body never supplies an eligible candidate. No candidates
does not prove optimality. Compiler/configuration identity and source revision
are included. IDs change with the checked revision, scope and compiler inputs.

## Safety and trust boundary

Positive candidates are adjacent unconditional call statements or result
bindings within a checked function's top-level basic block. Their arguments and
results must be scalar or compiler-proven immutable data, with no overlapping
data dependency. Arguments may also use proven private regions as described below. Bound and discarded results, including void calls, use the same
execution proof. Immediate joins retain their resolved child's effects and
progress evidence inside arguments, compound expressions and returned values,
including calls through finite wrappers. Only the intrinsic join's conservative
bound is replaced by that child evidence; hazardous or unknown children remain
blocked or unknown. Known pure finite callees can contain internal branches. Typed scalar argument
operators use the same panic classification as compiler body effects: floating
addition/negation are allowed, while guarded integer operations retain their
panic obligations. Resolved instance methods on immutable closed receivers are
supported, including finite chains through wrappers and self calls. Complete
dispatch target sets must prove every required property; missing targets and
recursive progress remain uncertain. Boolean `&&`/`||` inside an argument
retain their original short-circuit structure; both operands must still pass
the safety checks. This does not allow crossing an enclosing statement branch.
Inherited-contract uncertainty follows resolved override/conformance declaration
links and affected caller contexts. Unrelated hierarchies, other method names,
and compiled copies alone do not create an inherited obligation.
Successful unconditional `@verified` proofs can establish bounded-loop progress;
an annotation alone, or a proof conditional on a requires clause, is insufficient.
Ordinary `@effects(pure)` is supported but not required. Purity alone does not
establish absence of panic, termination, allocation or caller compatibility.

Unresolved mutable aliases, task handles from callers, unresolved function values or
dispatch, external native bodies, time, random/task identity, I/O, synchronization,
unknown recursion, failing arithmetic/contracts, unproven borrowed capture and cleanup
contexts fail closed. The analyzer does not turn Sync into immutability. It does
not cross branches, loops or lock/defer boundaries, rewrite loops, introduce
public wrappers, alter signatures, or restore removed async/await syntax. E0816/E0817
remain normal diagnostics. Known contracts on the selected body and callers are
checked against introduced task creation/join effects.

The equivalence model preserves values, source-order result bindings, output,
shared state, language panic, synchronization, cleanup and progress. It excludes
wall-clock timing, unobserved scheduling/GC bookkeeping, runtime exhaustion and
external faults. Both tasks and their argument expressions must be nonpanicking
and finite. All created tasks are joined in source order on ordinary completion.
If external cancellation interrupts the parent, finite children have no modeled observable detached completion outside their
private regions. Escaped mutable storage and cleanup-sensitive work are refused;
lexical reference loans remain subject to compiler lifetime checks. No runtime instrumentation is added.

## Explicit edits

1. Query and inspect the complete obligations and assumptions.
2. Prepare only selected eligible IDs with the same source/project scope:
   `willow suggest parallel --source main.wi --prepare ID --revision REV`.
   Repeat `--prepare ID` for disjoint candidates. Omit selectors and symbol
   filters during preparation: IDs already identify exact functions/locations.
3. Inspect `willow edit preview --root DIR --transaction TX`.
4. Run `willow edit validate --root DIR --transaction TX`; inspect its semantic
   signature/effect/caller comparison. New warnings and incompatible contracts
   are rejected. Introduced allocation/wait bounds are reported.
5. Explicitly run `willow edit apply --root DIR --transaction TX`, then check,
   re-query and exercise the program at relevant worker counts.

Queries never run the user's code or create edit transactions. Preparation leaves
sources unchanged and creates one compiler-owned replace-body operation per
affected function. It preserves argument expressions, result order and binding
syntax, starts both calls, then joins in source order. Generated names avoid all
source identifiers. Duplicate, overlapping, unknown and stale selections fail.
The exact original proof and transformation are regenerated during validation
and immediately before apply; a validated flag alone does not authorize a write.
Source/dependency/configuration/compiler changes invalidate the transaction.

The existing workspace lease, journal and explicit recovery rules still apply.
They protect cooperating clients, not atomic visibility to arbitrary filesystem
readers. Protected-contract approvals are not replaced by a successful build or
an eligibility result. There is no `suggest --fix`.

See [the runnable example](../../example/parallel_suggestions.wi).

Conditional arguments retain their complete expression during edits. Ternary
conditions, match scrutinees, guards and expression arms are checked on every
path, even when a runtime choice would skip a path. Exhaustiveness comes from the
checked compiler snapshot. Immutable comparisons (including String equality and
ordering) use checked operand types and the shared immutability facts. Mutable
reads, unknown targets, panic and I/O remain rejection reasons. Statement blocks
inside match arms and early exits still fail closed; no enclosing statement branch
is moved by this support.

Compiler-resolved immutable constants are read-only inputs. A bare qualified
constant or function reference is a value, not a call candidate; it can remain
inside a genuine call's arguments. Shareable function values can be arguments or
results. Their ownership proof does not imply that invoking them is safe: each
member of the complete resolved target set must independently satisfy the safety
and progress obligations. Unknown or truncated target sets and task-local
captured environments fail closed.

Creating a shareable lambda reads its compiler-resolved captured bindings without
executing its body. Those reads remain dependencies, so a call cannot overlap
another call that creates a value it captures. Lambda invocation bodies can also
provide typed, bounded expression/statement proofs. Query proofs do not relax
ordinary purity annotations or caller contracts.

Successful human reports print `revision`, `compiler`, and `configuration`,
including queries with no candidates. Use the reported revision with candidate
IDs when preparing an explicit edit.

## Private regions and parameter summaries

The query projects checked scalar-field reads/writes and scalar reference accesses
into parameter-relative regions, then instantiates them at every resolved call
site. Finite wrappers reuse the same summaries. Callee conditionals union the
accesses of their condition and every arm, including nested branches, while
retaining panic, effects and progress obligations. The caller's branches remain
rewrite barriers; no calls are moved across them. Recursive or missing region
summaries remain unknown. Field writes alone never prove object identity. Straight-line local assignment
updates only the target binding: a fresh RHS supplies a new allocation identity,
an alias RHS keeps that object's identity, and existing aliases still refer to
the old allocation. Unaffected bindings keep their proofs. Conditional assignment
joins and mutable captures cannot establish an unconditional replacement identity.
Calls which may replace an object through a mutable reference invalidate the old
pointee identity; that differs from the stable storage identity of an immutable
value slot.

Fresh class allocations with immutable contents (bound or directly
passed as arguments), local aliases of
those allocations, and local reference slots holding immutable values can establish independent
regions. Explicit initializers retain allocation identity when checked receiver isolation or
transitive nonretention proves that the receiver stays private. Completed parent
initialization does not contribute effects to later task operations. Initializers
inside call arguments retain their effects, panic/progress obligations, parameter
accesses and reference loans in the parent evaluation phase. Escaping or unknown
initializers never establish private identities. Instantiated generic classes use checked concrete field types and the same freshness
and loan proofs as nongeneric classes. References to fields holding checked immutable values, including String, retain their owning
allocation and field identity: sibling fields can be independent, aliases of one
field conflict, and whole-object loans overlap that object's fields. Forming a
reference evaluates its owner in the parent; it does not read the field value.

The compiler's structural Send/loan classification and resolved argument
retention facts govern object loans. Both tasks must have disjoint exclusive
object loans, even for read-only methods on a non-Sync object. A live object loan
also conflicts with later parent reads/writes of the owner or its fields;
`LOAN_CONFLICT` identifies that ownership boundary. Checked reference
modes independently establish slot loans even when the callee ignores or only
reads the argument. Exclusive loans conflict with exclusive/shared loans of the
same slot. Shared references to immutable slots can overlap. Actual slot writes also
conflict with ordinary argument reads or closure captures of the same slot.
Reference modes do not turn an unused argument into a memory write. Nonretaining
completed calls preserve ownership. Nested argument calls finish their loans in
the parent before that task starts; a later argument borrow still conflicts
with an earlier task's live exclusive loan. Reads and writes use the same
execution phases: completed first-argument accesses precede both tasks, while
second-argument accesses are checked against the first task's body. Argument
identities are captured after each argument evaluates, including the receiver
before explicit method arguments. A nested reference replacement invalidates
later binding reads; it cannot retroactively change an earlier copied value.
Without a checked replacement identity, later object uses remain unknown. Callee
summaries still include every access made inside the callee, including its own
nested argument calls. Result bindings become available at joins; using the
first result in the second call remains a dependency, including taking its
address or capturing it in a closure. Checked instantiated result types also
prove immutable results for generic calls; the unspecialized declaration alone
is not the result type at a call site. Captured, retained, externally borrowed,
or unknown storage cannot supply a private identity. Unsupported control/storage operations
invalidate prior freshness. Nested mutable containers, mutable return aliases and unresolved field aliases stay
unknown unless another supported compiler proof discharges the obligation.

Ordinary synchronous computation already has a private task entry when written
as `spawn call(...)`. Preparation uses that existing mechanism, with source-order
joins; inner recursion remains ordinary calls. No async signature migration is
needed in the colorless language. Public callable signatures remain unchanged,
and existing caller-contract and lock/cleanup impact restrictions still apply.

Adjacent statement windows are enumerated once, with no all-pairs subsets.
`work.candidate_pairs`, `work.footprint_instantiations` and
`work.region_access_visits` expose deterministic analysis counts. Summary storage
is bounded by reachable parameter roots; evidence keeps concrete representative
witnesses. Larger footprints cost more to instantiate, independently of the
number of adjacent candidates. Fresh-root invalidation releases table capacity;
repeated sparse refills do not rescan an earlier peak-sized table. Internal
regression counters include discarded table capacity as well as syntax work.
No analysis is added to normal execution.
