# Concurrent young relocation research

Status: isolated experiment, feature `gc-concurrent-young`. The production allocator,
collector, compiler reference loads, runtime C ABI and default features do not call
this module. `example/concurrent_young.rs` is an explicitly selected Rust example.
No production mode switch, environment toggle or beta is provided.

## Experimental object model

`Heap` owns a fixed set of identities. All identities are conservative roots until
heap destruction; this experiment measures physical evacuation, not logical-object
liveness selection. A reference is an arena-local integer identity, and an interior
reference is `(identity, field)`. Stack and suspended-frame slots retain these
identities. Every dereference resolves through `Heap`; a raw production Willow
pointer cannot be used here. A numerical identity from another arena is not a
transfer protocol. Arrays, strings, dispatch records and specialized payloads can
be represented as Value fields, or accessed through a scoped native pin. Arbitrary
native layouts and production compiler integration are not implemented; this is
one reason the experiment is not eligible for adoption.

Two implementations share one mutation/reclamation protocol:

| Option | Forwarding storage | Resolution | Per-object forwarding bytes |
|---|---|---|---:|
| Brooks-style stable header | Word beside the object gate | Header, acquire slot load, payload | `size_of::<usize>()` |
| Side table | Contiguous separate word array | Directory index, acquire slot load, payload | `size_of::<usize>()` |

The Brooks prototype keeps the header stable and copies the payload, rather than
copying the header and leaving unbounded forwarding chains. Both have exactly one
forwarding load per dereference, in addition to the object mutex, instrumentation
and payload access. The side table separates the forwarding and gate cache lines.
The experiment intentionally uses object exclusion to establish correctness before
any attempt at a lock-free write barrier. It makes no wait-free or lock-free claim.
The direct control uses the same value layout, object mutex, graph and CAS loop,
but has no forwarding, instrumentation, mark barrier or collector. Stable variants
retain each candidate's barriers with relocation disabled. These comparisons
measure the whole prototype overhead, not a single isolated acquire instruction.

Memory consists of the Heap, one gate/two payload slots/epoch metadata per object,
one forwarding word, three atomic flags per object and the Value payloads. Actual
requested bytes are available in `statistics()`. The hard reservation includes this
fixed metadata and both copies of every in-flight payload. Native allocator
bookkeeping and benchmark/thread stacks are outside this requested-byte accounting;
process peak RSS is reported independently. At most two copies exist per object.

## State and ordering

The conceptual states are current -> copying -> forwarded/retired -> current.
The object mutex hides copying from readers and writers. A move takes a shared
phase lease and tries the object gate once. It reserves the destination using one
CAS, clones the payload, transfers generation/mark/card metadata, initializes the
inactive slot, advances the object epoch and release-publishes the new slot.
Reservation contention, a held gate, a phase transition, an unreclaimed source or
an exhausted budget returns immediately with a distinct result/counter. Failure
leaves the current payload and generation unchanged. There is no global recovery
collection and no retry loop inside evacuation. Native allocation failure retains
Rust's process-abort policy; the explicit reservation cap is checked beforehand.

Loads acquire the object gate and acquire-load forwarding before reading. Stores
and strong CAS take a shared phase lease before the object gate. A successful CAS
compares and writes in that one critical section; failure returns the current value
and does not run a write barrier. All three operations are linearizable per object,
including when evacuation changes the physical address. The logical scalar/ref
value is compared, not a native address. Ordinary value ABA is permitted, as with
ordinary strong CAS; a versioned application value is needed if ABA matters to an
application. The acquire/release word is also protected by the gate: removing that
gate without another read/write protocol would be incorrect.

The source stays retired until `reclaim` successfully acquires the same object
gate. That acquisition is the per-object quiescent boundary: all earlier accesses
and native loans have ended. Freeing the inactive slot cannot race a payload access.
A second move is rejected until the retired slot is reclaimed. Stable handles need
no self-healing and never accumulate forwarding chains. A native address survives
only its lease; retired-copy residence can be unbounded if the caller never
reclaims, but its storage remains charged and prevents further copying of that
object. Maximum observed retirement residence is diagnostic, not a lifetime bound.

## Young/old cooperation

Phase lock order is phase -> object; reclamation and loads take only object.
Beginning/finishing a mark takes the phase write lock. These transitions can stall
mutations and pins: they are global coordination in this experiment. The two young
evacuators run concurrently with mutators between transitions.

Promotion owns the destination generation transition under the object gate. During
an active mark it marks the promoted identity and scans/marks its outgoing targets
before publishing forwarding. Writes and successful CAS retain the overwritten
reference in the active mark bitmap (SATB). Native writes use the same barrier.
Old-reference writes conservatively dirty the owner's card. An O(objects) finish pass
consumes cards only while stores/promotions are excluded. Every identity is a root,
so all are conservatively marked; this intentionally does not model precision or
reclaim unreachable logical objects. It does exercise SATB and promotion transfer
separately before the conservative final pass.

An old-to-young edge stores an identity, so forwarding its target needs no raw
address repair during mark or sweep. Reclaiming a retired physical region takes
its owner gate, which excludes evacuation, mutation and pinning of that region.
Different object regions can be copied/reclaimed concurrently. No region is owned
by both reclaim and evacuation, no retired buffer escapes the cap, and neither
mark buffers nor card logs grow with mutations (fixed bitmaps). Collection CPU and
mutator CPU are measured on their actual threads, independently from wall time.

## Native loan ABI

`PinLease` is a thread-confined Rust adapter. It owns the phase lease and object
gate and records the caller thread, object epoch, mark epoch and reason. `values()`
provides a read-only C-layout Value slice; its address is valid only while the lease
exists. Native code must not retain the address, mutate through it, call managed
operations reentrantly, or cross a mark transition while holding the loan. Native
writes go through `PinLease::store`, preserving SATB/cards. `Drop` releases the
lease even on unwind. Pin count, bytes, peak bytes and longest observed duration
are reported. Native retention requires keeping the lease on its owner thread;
there is no retained-pointer export. The production FFI ABI remains unchanged.

No pointer bits, virtual-address conventions or alignment bits are repurposed.
Rust allocations provide Value alignment. Linux x86_64, Windows x86_64 MSVC and
macOS arm64 compile from the same code. No pointer-authentication manipulation is
used. macOS x86_64 is an unexecuted legacy target, not a supported production CI
platform. Cross-compilation is not evidence of native execution.

## Verification and dashboards

Run `cargo test -p willow_runtime --features gc-concurrent-young --lib
concurrent_young::tests::`. The randomized histories record invocation/completion
sequence points and exhaustively search a sequential specification respecting
real-time precedence. Negative histories verify the checker rejects lost writes
and impossible CAS. Every seeded history and the longer CAS stress must enclose
successful forwarding and physical source reclamation inside live mutator calls.
Thread-local one-shot checkpoints are placed inside the APIs; their sequence points
share the history clock. `cfg(test)` removes every checkpoint from non-test builds.
The tests retain randomized operations and additional contended move attempts,
asserting successful overlap and bounded move/reclaim counts.

Reference store, CAS and native writes race both promotion orderings and begin/end
mark transitions. Tests inspect SATB and card bits while the writer still holds its
phase lease, before a pending finalizer can mark all roots or clear cards. Cards
start clean to distinguish each write barrier from promotion's card transfer.
A separate native-loan case checks rejected reclaim while pinned, successful
reclaim after release, and ordering against mark completion. An untouched identity
stays unmarked before active-epoch finalization. Pin, cyclic graph, stale-frame and
budget cases use joins/channels/barriers, never sleeps; receive timeouts are hang
guards only.

The dedicated `concurrent-young.yml` workflow compiles/tests the feature on the
three supported platforms and has independent ASan and performance jobs. It does
not modify production CI. Performance dashboards report each candidate separately,
plus its stable control, against the no-relocation direct control. The measurements
are not production R2 speedup ratios. Production end-to-end GC evidence is evaluated
separately. The measurement launcher records and validates kernel permissions
before and after without changing them. The CI job configures its ephemeral runner
to value 1 before measurement. Generated evidence stays local and is not published.

## Complexity and limitations

With N objects, F fields per object and M successful moves, construction is O(NF), mark
initialization/finalization is O(N), each move O(F), and total copy work O(MF). Logical lookup,
load, store, CAS, card/SATB updates and reclamation bookkeeping are O(1), excluding
lock waiting, allocator free cost and OS scheduling. Storage is O(NF + N), bounded
by the reservation cap. Mark and card metadata is O(N), regardless of mutation
history. There is no repeated ancestor walk, forwarding-chain traversal, heap scan
per access or unbounded mutation log. The scaling test varies N and F independently
and verifies exact copied/traced Value and root-visit counts, including repeated epochs and
fragmented retirement. Copying arbitrary fields requires Omega(F) data work and a
pass updating every root/card bit requires Omega(N); this does not prove the smallest
constant factors or optimal production design.

Neither prototype is advertised as pauseless normal GC. They have blocking object
gates and stop mutations for mark transitions. Production retains its existing
R2 stop-the-world young collector (`gc/minor.rs` enters `with_stw_in`) and
concurrent normal old marking/closure/sweep (`gc.rs`). Legacy trace callbacks and
worker failures do not enable unrestricted stopped native tracing: concurrent old
collection requires bounded slice callbacks, as specified in
[native tracing](../../NATIVE_TRACING.md). Task-local minor collection is not deployed. A successful
race test or absence of crashes does not justify a default change. The current
research decision is **do not adopt R3; retain R2**, with local end-to-end evidence
and limitations recorded locally.
