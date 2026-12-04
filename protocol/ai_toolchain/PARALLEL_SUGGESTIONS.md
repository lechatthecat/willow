# Safe adjacent-call suggestions

`willow suggest parallel [SELECTOR]` reports compiler-proven opportunities to
overlap adjacent ordinary calls or immediately joined explicit tasks. An omitted
selector scans the selected source/project. `--source FILE` and `--project-dir DIR`
use the normal discovery rules. Name and file:line:column selectors use the same
resolver as `symbol` and `effects`; ambiguity is an error even with `--all`.

This differs from `willow parallel SELECTOR`, which explains an entire function's
dependency graph. Both use the compiler's checked bodies and shared parallel
analysis. Suggestions additionally require exact, legal source transformations.

## Protocol

Human output is the default. JSON and NDJSON each emit one direct-command
envelope, with `schema: 1`, `kind: "suggest.parallel"`, `status`, `revision`,
`diagnostics.warnings`, and `result`. This is not the check/build event stream.
The result uses `willow.suggest.parallel.v1`; the versioned
[JSON schema](suggest-parallel-v1.schema.json) defines the fields.
Exit codes: 0 completed query (including zero candidates), 1 resolution/analysis
or preparation failure, 2 invalid arguments. Consumers must reject unknown schema
versions, never parse the human explanation to determine eligibility.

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
this version reports `UNKNOWN` rather than inventing a speedup estimate.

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
data dependency. Bound and discarded results, including void calls, use the same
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

Mutable aliases, task handles from callers, unresolved function values or
dispatch, external native bodies, time, random/task identity, I/O, synchronization,
unknown recursion, failing arithmetic/contracts, borrowed capture and cleanup
contexts fail closed. The analyzer does not turn Sync into immutability. It does
not cross branches, loops or lock/defer boundaries, rewrite loops, introduce
wrappers, alter signatures, or restore removed async/await syntax. E0816/E0817
remain normal diagnostics. Known contracts on the selected body and callers are
checked against introduced task creation/join effects.

The equivalence model preserves values, source-order result bindings, output,
shared state, language panic, synchronization, cleanup and progress. It excludes
wall-clock timing, unobserved scheduling/GC bookkeeping, runtime exhaustion and
external faults. Both tasks and their argument expressions must be nonpanicking
and finite. All created tasks are joined in source order on ordinary completion.
If external cancellation interrupts the parent, finite pure children have no
modeled observable detached completion; retained mutable/borrowed resources and
cleanup-sensitive work are refused. No runtime instrumentation is added.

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
