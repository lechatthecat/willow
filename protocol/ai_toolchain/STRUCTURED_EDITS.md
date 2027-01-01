# Structured edits

The V1 NDJSON event envelope also carries `edit.*` analysis results.
Schema: `edit-v3.schema.json`.

## Editing

For ordinary renames use `willow rename SELECTOR NEW_NAME`. For advanced edits,
write `[ {"kind":"symbols","name":"value","symbol_kind":"function"} ]` to
`queries.json`, then run `willow query main.wi --requests queries.json`.
Copy the returned revision and callable `id` into an edit request, for example:

```json
{"revision":"<base revision>","operations":[
  {"kind":"rename","function":"<function id>","name":"answer"},
  {"kind":"replace-body","function":"<function id>","body":"{ return 42; }"}
]}
```

```sh
willow edit prepare --root . --entry main.wi --requests edits.json --changes diff
willow edit preview --root . --transaction <transaction> [--changes diff]
willow edit validate --root . --transaction <transaction>
willow edit apply --root . --transaction <transaction>
# After interruption or a write error:
willow edit recover --root . --transaction <transaction>
```

For a project query, use the same analysis mode when preparing edits:

```sh
willow query . --requests queries.json
willow edit prepare --root . --entry src/main.wi --project --requests edits.json --changes diff
```

`--entry` is relative to `--root`. `--project` is accepted only by `prepare`;
subsequent operations reuse the mode stored in the transaction. Omit it when
querying a source file. Revisions include the analysis mode,
so even unchanged sources can produce a revision mismatch if the modes differ.
For changed inputs, query the current source again and rebuild the request with its revision
and function ids; do not merely replace the revision in an old request.

`prepare` returns the transaction id and full before/after text for every changed
file. With `--changes diff` (accepted by `prepare` and `preview`) each change is
instead `{"path", "diff"}`: a unified diff with three context lines and
workspace-relative `a/`/`b/` headers, usually a small fraction of the file text.
The stored transaction is identical in both modes. It leaves workspace source files unchanged. `validate` performs cold,
complete frontend validation in the isolated candidate; its diagnostics name
workspace-relative source paths, never the `.willow-edits/<tx>/` copy. `apply` accepts only
that unchanged candidate and unchanged base inputs, journals undo bytes before
writing, and returns the resulting analysis revision. Repeated apply is rejected.
Recovery restores the original bytes only if current bytes equal either the
original or candidate content. A conflicting file is preserved and recovery
stops before modifying any file in its preflight pass. Restore/resolve the
reported conflicting file explicitly before retrying recovery; no automatic
conflict resolution is attempted.

## Semantic verification with a complete change manifest

`prepare` and `preview` return `verification_manifest`, a version-1 object
binding all prepared changes to their semantic baseline. Save it as JSON and run:

```sh
willow edit verify --root . --transaction <transaction> --manifest manifest.json
```

Submitting this manifest is a fresh caller guarantee that every unlisted original
and prepared input is unchanged. Verification requires exactly the prepared
changes and checks their original and candidate bytes before and after analysis.
It rejects missing, extra, malformed, or mismatched changes and baseline bindings.
Unreported tampering, including same-size/same-mtime changes, is outside this
contract. Omitting `--manifest` retains exhaustive transaction integrity checks.

Verification preserves source, cache and transaction bytes and does not validate
or apply the edit. `validate` and `apply` retain their exhaustive checks. The
independent semantic-difference report remains version 1.

## Visibility, concurrency, and recovery contract

`Workspace` holds the exclusive advisory OS lock at `.willow-edits/lock`
for its entire lifetime. Cooperating edit clients must acquire this lease before
reading or changing the workspace and retain it until their operation ends.
A second edit process fails to acquire it while the first holds it. Package and
Rust-bridge transactions share the lease. A lock alone does not resolve an
interrupted AI edit: subsequent edit operations reject the active marker until
explicit `edit recover`. Raw readers, ordinary editors, query commands, and
standalone builds do not universally participate in this lease; callers must
not infer snapshot consistency from a query/build command alone.

The observable states are:

| Durable boundary | Source files visible to raw readers | Next cooperating edit |
| --- | --- | --- |
| Prepared / validated | Original files; candidate lives separately | May preview, validate, or apply if inputs are unchanged |
| Active marker saved, before applying state | Original files | Refuses normal operations; recover restores originals |
| Applying, after any replacement prefix | Candidate bytes in replaced files, original bytes in the rest | Refuses normal operations; recover restores originals |
| Applied state saved, active marker still present | All candidate files | Recover clears the marker and keeps the committed candidate |
| Active marker removed | All candidate files | Normal operations resume; replay of this apply is rejected |
| Recovery interrupted | A mixture of original and candidate files | Recover may be retried; normal operations remain blocked |
| Recovery conflict | Conflicting external bytes and any existing prefix | Reports an error, preserves the conflict and active marker |

Replacement is per file; a multi-file edit has **no atomic filesystem visibility**.
An individual successful replacement exposes complete old or new file bytes.
Cooperating clients exclude live concurrent edits and reject interrupted states;
that is different from a cross-process snapshot for arbitrary tools. Recovery
preflights all changed files before its first replacement. It accepts only original
or candidate bytes, rechecks each file, restores original bytes for uncommitted
plans, and marks the plan aborted. A durable applied/aborted state needs only
marker cleanup. Thus a crash after commit preserves the candidate rather than
undoing a completed transaction. Direct `willow rename` additionally attempts
immediate rollback on errors; advanced `edit apply` leaves recovery explicit.

Changes from another cooperating process cannot interleave under the lease.
Non-cooperating changes are checked against all captured inputs before applying,
before each file replacement, after analysis, and during recovery. Observed
conflicts cause failure instead of silent overwrite. A source moved or deleted
since preparation invalidates the plan; apply does not recreate its old path.
A move, deletion, or modification encountered in recovery is a conflict and is
preserved. Symbol rename changes text at existing paths; it does not itself move
or delete source files. Re-query and prepare a new request after external path
changes; restoring/resolving a recovery conflict requires explicit user action.

These are advisory guarantees: an uncooperative writer racing between the last
check and replacement (or writing identical candidate bytes) cannot be distinguished
or protected by this protocol. Such writers must cooperate with the same lease
for guaranteed exclusion. Stronger arbitrary-reader visibility would require a
separate versioned snapshot layer with a single pointer switch and readers that
use that pointer; it is not implemented by this journal.

Power-loss durability requires filesystem support for file and directory
synchronization. Undo data and active intent are persisted before source writes.
Unix synchronizes the workspace root when acquiring the shared lease, so the
metadata directory entry is durable before journal or source publication, even
if a previous opener created it without completing initialization. It also
synchronizes parent directories after replacement and marker removal.
Windows synchronizes file contents before replacement, but does not synchronize
directory entries, so power-loss durability is not promised there. Process-kill
recovery uses the same journal on both platforms. Deterministic process-kill tests
cover journal boundaries, every prefix of a multi-file apply, commit, and repeated
recovery on Linux; these simulate interruption, not physical power loss. The tool
never runs Git.

The initial edit surface uses debug/default compiler options and workspace-local,
regular, non-symlink source files. `--project` selects project mode. External
source dependencies are rejected rather than validated against a different tree.
Rename covers proven declarations, resolved direct/qualified calls, item imports
(`import m::{f}`, `import m::f as g`; the alias and its uses are kept), local
bindings and parameters, fields, enum variants, and captured interface/class
dispatch families. Selecting a contract or implementation method renames its
connected dispatch family while preserving unrelated same-name symbols. It
rejects destination collisions, ambiguous or uncovered occurrences, unsupported
targets, and overlapping edits. Body replacement must
be exactly one block and uses the compiler's source range. Unsupported cases
fail without changing source files. A rejection tied to one occurrence adds
`location` (`path` workspace-relative, zero-based byte `start`/`end`, one-based
`line`/`column`) to the `request.finished` event. Local candidates and journals remain under
`.willow-edits/`; retain interrupted journals until recovery. Completed candidate
history may be removed manually while no edit operation is active.

## Git revision verification

Run `willow verify-edit --base HEAD --root . --format json` to compare a local
Git revision with the working tree, including uncommitted source edits. Use
`--entry path/to/main.wi` to select an entry. A root containing `project.toml`
uses project analysis and discovers its modules; otherwise the default entry
is `main.wi`. `--explain` adds witness paths to the text presentation.
Analysis mode is determined from each captured tree. Adding or deleting the root
manifest returns `incomplete`, retaining known baseline diagnostics. Evidence
paths remain relative to `--root`, including when the entry is in a subdirectory.
Default entries are resolved independently from the captured manifests. A change
in the effective entry also returns `incomplete`; an explicit `--entry` selects
the same entry in both trees, subject to configuration compatibility checks.

The command reads local Git objects and captured source/configuration bytes.
It does not check out a revision, fetch dependencies, compile executable code,
run tests, or modify the working tree or index. Analysis uses temporary input
files, offline dependency resolution, and an existing lockfile when present.
Dependencies outside the captured root, non-regular source inputs, missing
sources, ambiguous declarations, and input-limit failures produce an incomplete
result. Inputs are limited to 64 MiB per tree. Working input digests are checked
again after analysis. A cold baseline is analyzed first; the target reuses its
compiler revision and rechecks affected bodies. There is no persistent cache
publication by this command.

Body edits are reported as `body changed` and `Result change: not checked`,
including functions annotated `@verified`. Verification checks the new program's
contracts; it does not determine whether old and new computation results agree
or whether a computed result is correct. Comparison of results for `@verified`
functions is planned separately. Whitespace and comments do not count as edits.
In v3 changes (and v4 effect changes), additive `body_changed` and, when true,
`result_change: "not checked"` fields expose this evidence. Consumers must not
interpret a nonempty `changes` list as a violation: use status and violation
counts. A matched function with no added effects does not itself trigger
`--fail-on effect-growth`. An edited nested lambda can instead produce structurally
unmatched removed/added records; added records can trigger that policy without
new capabilities in the enclosing function.
Default text groups callers under each contributing source edit without an
eight-caller limit. `--explain` and JSON retain all per-record caller evidence.
Constants and constant static arrays use declaration-signature change reporting.
Other static initializer expressions are not covered by function body fingerprints;
reports explicitly list this limitation in `summary.unchecked` (v4: the semantic
summary) and text.
Instance fields are initialized in constructor bodies. Default parameter values
are not supported syntax. This is token-level reporting, not an equivalence
proof: even an equivalent rewrite or an identifier rename can change a body.
See `example/verify_edit_body.wi` for a runnable example.

JSON uses `schema: "willow.semantic-diff.v3"` with `status`, `base`, `target`,
`changes`, and `summary`. Each change identifies its symbol and match result,
added/removed effects, witness causes and certainty, impacted callers, contracts,
public API changes, and call-target changes. For allocation, blocking,
suspension, panic and I/O, the effects and cause `certainty` (`compiler-proven`,
`conservative-bound` or `unknown`) come from the compiler summary that
`willow check` uses for `@effects` contracts. Other labels, such as
`missing-source`, can also appear. Symbol matching uses module-relative
declaration names and kinds, then pairs unique unmatched declarations within the
same scope by signature and identifier-independent body structure. Such changes
use `match: "renamed"` and `renamed_to`; exported renames use `public_api: "renamed"`.
`impacted_callers` omits compiler forwarding nodes and the changed declaration
(including its renamed identity), except when it directly calls itself on either
revision. That self-caller appears once using `symbol`, with `recursive: true`
and a `(recursive)` marker in explanatory text. Other changes have
`recursive: false`; mutual recursion alone does not include the changed
declaration itself. Direct self-calls can pass through class/interface dispatch
and injected default-method forwarding, but not through another source body.
Forwarding change records retain their effects and call-target evidence with
`forwarding: true` and a `(forwarding summary)` heading in `--explain`. Their callers
exclude the source bodies they represent, so a method cannot reappear as its
own caller through a forwarding representation. Source-body changes have
`forwarding: false`. Traversal still reaches callers through dispatch and cycles.
Ambiguous declaration candidates remain additions/removals. Lambda correspondence
ignores byte displacement and follows the owning declaration's correspondence;
equal byte ranges across revisions do not establish lambda identity. Equal-shaped
occurrences within one owner retain source order when their counts agree. Local-only spelling edits do not create API changes.
Call-target comparison follows the correspondence while retaining the original
`targets.base` and `targets.target` identities; `targets.change` indicates whether
the target set actually changed. Text output presents source names for dispatch,
lambda and function-value summaries. Paths use workspace-relative `/` separators.
The legacy `edit verify` envelope remains unchanged. Effects use
`willow.effects.v4`; this report uses v3 (v4 with contract approval policy).
`summary.assumptions.base/target` locates reviewed dependencies of declared
contracts, including unchanged contracts. Clients must reject unknown versions.

Exit codes are 0 for a complete result without violations, 1 for a contract
violation or explicitly selected policy violation, 2 for invalid arguments or
a revision that cannot be resolved, and 3 for incomplete analysis or inconsistent
inputs. Existing baseline contract violations remain visible and return 1.
Effect growth alone is informational; opt into rejecting it with
`--fail-on effect-growth`. Incomplete evidence takes precedence over violations.
