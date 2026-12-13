# Extended parallel proof policy

`willow parallel SELECTOR` uses the shared `checked-v1` proof engine.
`--extended` retains the `extended-v1` label for compatibility; both forms include
checked opportunities, lexical scopes and protocol evidence in `extended`.
Analysis is query-only; normal check/build does no additional work.

The top-level binding graph uses the same checked summaries. Owner/field accesses
and loans form graph boundaries: their exact call-pair verdicts are reported in
`extended.opportunities`, including pairs that cross those boundaries. The graph
never treats distinct binding names as proof of disjoint storage. `extended.scopes` contains
independent lexical graphs for branch arms and loop bodies. Each loop-body graph
refers to one execution of that body, never different iterations. Scope IDs and
locations distinguish arms; a scope graph cannot authorize motion past its entry,
exit, lock, cleanup, return, break or continue. Nested callable bodies are separate
callables. Unsupported control and exhausted budgets remain explicit boundaries.

`extended.opportunities` uses the existing checked adjacent-call and bounded-map
proof engine. Each opportunity states independence and rewrite safety separately.
A proven rewrite is exactly its indicated two-call ordered-join schedule or ordered
bounded map, not a license to reorder the enclosing graph. All original argument
order, panic, progress, capture, contract and cancellation checks still apply.
Compiler-established private allocation identities, direct immutable-valued fields,
exclusive/shared loans and nonretaining summaries can discharge memory obligations.
Unknown pointees, escaped storage, unresolved targets and shared mutable parameters
cannot. Indexed storage uses checked scalar element locations; dynamic indices
conservatively overlap. Bounds safety remains a separate obligation.

Synchronization evidence describes immediate task start/completion protocols and
conservative lock/channel/atomic/wait boundaries with exact witnesses. It is not a
general deadlock proof. The positive protocol requires finite nonpanicking children,
legal captures and source-order joins; unknown peers or observable waits do not pass.

Opportunity IDs bind the complete source/configuration revision. The existing
`willow suggest parallel --prepare ID --revision REV` and edit preview/validate/apply
pipeline reprove candidates and validate compiler-generated replacements. Queries
never create transactions or apply changes. Profile evidence uses the existing
revision/ compiler/ configuration-bound suggestion profile API; only profitability
changes, never either proof. Native measurements must record the same execution
settings for both versions.

`Inputs::report_batch` accepts 1–256 resolved callable IDs against the same immutable
snapshot, shares summaries and cached reports, preserves request order and rejects
stale revisions before returning any result. No implicit selector ambiguity rule
changes. Missing bodies are returned as `None`, never as empty proofs. Resolve selectors once using the existing semantic API; the batch does indexed lookup without repeated declaration scans.

The checked `suggest parallel` engine also enumerates supported nested scopes, so its preparation/reproof path uses exactly the same candidate IDs. Dynamic indexed regions overlap all scalar indices of their owner. Known literal lengths are used only while their private root remains valid; calls or control that lose storage facts invalidate bounds evidence.

Named task handles are correlated with direct compiler-resolved joins only before alias use or a lexical barrier. `protocol.handle-completion` is a known source-order relation with start/join witnesses; it does not prove a new schedule. Its safety stays unknown without a transformation-specific proof. Immediate finite-child protocols can be proven only when an actual checked opportunity establishes the ordered overlap.

Scoped loan proofs conservatively exclude mutable-captured storage, including captures inside opaque descendant control. Lexical traversal alone does not establish that an escaped callback has completed. Reasons identify the missing private-storage fact; immutable value snapshots are unaffected.

Lexical entry facts preserve private allocation identities and literal lengths
through side-effect-free branch conditions. Each arm receives its own persistent
snapshot. Loop entry excludes bindings reassigned by a backedge, including inner
loops, and invalidates retained storage or array lengths when repeated effects
can escape or resize them. An opaque condition cannot establish private facts.

Data independence is reported independently from transformation eligibility:
panic order, unproven termination and caller contracts can leave independence
proven while rewrite safety is blocked or unknown. Both commands obtain these
verdicts and their witnesses from the same pair analysis; neither upgrades the
other's result using a different proof policy. Handle overwrites and alias reads
invalidate completion identities, and opaque conditional summaries carry no
single join identity or immediate-execution metadata.
