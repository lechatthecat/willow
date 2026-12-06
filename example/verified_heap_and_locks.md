# Verified owned frames and lock invariants

These two extensions use Willow's existing verification-condition generator and
Z3 4.15.4 over SMT-LIB. They introduce no proof kernel, external verification
framework, runtime checks, or replacement locking implementation.

## Phase 1: owned heap frames

`@verified(heap)` selects stateful verification. Plain `@verified` retains its
existing implication of `@effects(pure)`; an explicit
`@effects(pure) @verified(heap)` still has to satisfy purity checking.
Existing `@effects(...)` declarations are checked independently. A heap proof
does not assert purity.

```willow
class Cell { pub value: i64; pub preserved: i64; }

@verified(heap)
fn reset(@sending cell: Cell) -> i64 ensures result == 3 {
    cell.value = 3;
    return cell.value;
}
```

The inferred write frame contains checked `@sending` mutable record parameters
and fresh local record allocations. The existing transfer/loan checker proves
the ownership boundary of `@sending` arguments; the verifier does not reinterpret
its alias-and-containment components as individual object identities. A local
direct alias names the same frame. Distinct allocations and transferred inputs
have distinct frames. Reports expose these roots in `inferred_frames`.

Supported records are closed, nonrecursive, nongeneric declarations with implicit
memberwise construction and no mutable descendants. Record snapshots use the
existing SMT datatypes. A field write uses Z3's datatype `update-field`, guarded
by the current path condition. All other selectors and all other object frames
remain unchanged. Arithmetic and contract evaluation retain checked-width safety
obligations. The verifier checks the complete body, including unreachable syntax,
before allowing a proof.

No explicit `modifies` annotation is needed for this ownership-derived subset.
An ordinary borrowed mutable parameter, uncertain identity, indirect mutable
call, mutable escape, reference replacement, mutable collection, inherited or
recursive mutable shape is rejected with UNKNOWN. A frame annotation cannot
override an ownership failure. Calls currently use only the existing pure value
summaries; stateful callees are rejected until their post-heap can be represented.
Direct aliases declared inside loops are also rejected rather than guessed at a
loop join. Local allocation within an iteration cannot escape the supported frame.

`requires` can inspect scalar fields of a transferred record. `ensures` describes
scalar results and immutable input snapshots; mutable inputs in `ensures` are
rejected because a modular post-heap summary is not represented. Return a scalar
observation when it is needed in the postcondition. Loop invariants can inspect
owned record fields. Written frame roots, including aliases, are havoced at loop
heads; the ordinary invariant/variant obligations must recover the needed facts.
Untouched fields remain framed across individual writes. A loop must state any
field property it needs after havoc, just as it must for scalar locals.

The trusted base is the parser/type checker, transfer analysis, datatype and VC
encoding, pinned solver, ordinary code generator and runtime ABI. Unverified
foreign code and uncertain retention are not trusted frame summaries.

## Phase 2: scalar lock invariants

The first verified acquisition attaches a closed predicate to a fresh local
`Mutex` or `RwLock` value. The predicate refers only to that target's protected
scalar binding. Initialization must establish it before any acquire assumption
is used. Later acquisitions can omit the predicate and reuse the attachment.
If repeated explicitly, the predicate and its binder must match.

```willow
@verified(heap)
fn nonnegative() -> i64 ensures result >= 0 {
    let counter = Mutex::new(0);
    lock counter as mut value invariant value >= 0 {
        value = 1;
        return value;
    }
}
```

Acquire forgets the stored value and admits an arbitrary valid scalar satisfying
the attached predicate. This deliberately retains only the invariant, even for
a local lock. The initialization VC is outside that assumption: `invariant false`
cannot turn a failing initialization into a vacuous proof. Predicate safety is
part of the predicate, including checked arithmetic and division.

Every fallthrough and early return has a release obligation. Loop exits have
release obligations too, including `break` and `continue`. Explicit panic has a
release obligation and the existing no-reachable-panic safety obligation;
reachable panic is not silently accepted as normal termination. Checked
arithmetic must also be safe. Because Willow commits the current protected value
on panic and cancellation, each protected assignment additionally checks the
invariant immediately. A temporary invariant violation followed by restoration
is rejected. Thus an exceptional cleanup cannot expose a transient invalid value.
Loop havoc of an active protected scalar retains its established lock invariant.

Group locks attach and check a predicate for each member:

```willow
lock left as mut a, right as mut b
    invariant a >= 0
    invariant b >= 0
{
    a = 1;
    b = 2;
}
```

Members must be distinct fresh handles. Cross-member relations, aliased or
escaping handles, shared input handles, mutable protected objects, lock walks,
shadowing an active protected binding, and `defer` bodies are rejected. Shared
input handles cannot acquire an unchecked invariant merely from an annotation:
their initialization and every writer would need the same verified attachment.
These restrictions keep the attachment sound without changing the lock ABI or
adding a runtime assertion. A lock first encountered inside a loop may need an
earlier verified acquisition to establish its attachment before loop havoc.

The predicate is compiled once into a shared SMT function. It adds no lowered
instructions. The ordinary compiler-managed cleanup continues to commit/release
locks on return, loop exit, panic and cancellation. Group acquisition's duplicate
handle rejection and lock ordering checks remain part of the trusted base.
`@effects(no_wait)`, `no_panic`, and other effects retain their ordinary meaning.
Proof-only invariant expressions do not add runtime effect edges.

## Diagnostics and examples

Failure reports retain the existing E2630 counterexamples, E2631 unsupported
cases and E2632 solver uncertainty. Lock obligations identify initialization,
assignment before exceptional release, and the relevant exit. Counterexamples
display source input names and `lock@line:column::binding` or loop observations;
they remain candidate models, not claims of concrete replay. Ownership failures
are reported by the existing transfer/loan diagnostics before proof admission.

Run `willow run example/verified_heap_frames.wi` and
`willow run example/verified_lock_invariants.wi`. Both phases have named positive,
negative, aliasing, loop, and exit-path proof perspectives. Full program checking
is required before using the low-level verification API, as for scalar proofs.
