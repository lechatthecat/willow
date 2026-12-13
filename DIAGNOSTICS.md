# Diagnostic codes

Each active code identifies one general rule. The message, source labels, notes,
help and fixes identify the particular violation; merging codes does not relax
language checks. Errors use `E`, advisory warnings use `W`. Infrastructure and
compiler-invariant failures are listed explicitly rather than treated as language
rules. The compiler exposes the same rule through `ErrorCode::rule()`. Diagnostic numbers
are not compiler phases: for example, E0052 can report lexical overflow or a
contextual type-checking range failure. Compiler phase and causal provenance are
retained independently when reporting parse status and diagnostic cascades.

There are 72 active codes (63 errors and 9 warnings), reduced from 191. Consumers
of structured diagnostics should use the canonical codes below. Retired numbers
are never reassigned or emitted; old serialized `ErrorCode` values are rejected rather than
silently guessing a rule for a code that previously covered several violations.
The `undetermined` field, witnesses and explanation still distinguish unknown
effect evidence from a known violating operation under E2610.

## Active codes

| Code | General rule |
| --- | --- |
| E0001 | Unclassified infrastructure failures retain their caller-provided explanation. |
| E0050 | Every source token must have valid spelling, delimiters and scalar or byte contents. |
| E0052 | A numeric literal must fit its lexical and contextual numeric domain. |
| E0056 | Source bytes must be valid UTF-8 before tokenization. |
| E0102 | Syntax must match the grammar of its expression, statement or declaration role. |
| E0109 | Constants require an initializer in the supported literal evaluation domain. |
| E0201 | Supplied types, signatures and arities must satisfy the required value contract. |
| E0202 | An operator must be defined for its operands and their statically known values. |
| E0205 | Every completing path of a value-returning function must provide its result. |
| E0301 | Writing or lending mutable access requires a writable place or value. |
| E0350 | A referenced name must resolve in its lexical, member or module scope. |
| E0351 | A declaration must have a unique identity within its scope. |
| E0401 | An imported module must load with one unambiguous source identity. |
| E0402 | A resolved declaration must be visible from the accessing context. |
| E0403 | Module dependencies must be acyclic. |
| E0415 | A conforming class must supply every required public interface method. |
| E0421 | Interfaces describe methods, not instance storage. |
| E0423 | Type inheritance must be acyclic. |
| E0425 | Inherited default implementations must resolve unambiguously. |
| E0427 | Interface inheritance must use the supported non-instantiated superinterface representation. |
| E0550 | Receiver and Self expressions require the corresponding instance or type context. |
| E0700 | Compilation, linking and artifact operations must complete successfully. |
| E0701 | Extending a class or overriding a method requires an open declaration. |
| E0702 | An override declaration must identify an inherited method. |
| E0705 | Source declarations must not claim reserved runtime ABI symbols. |
| E0706 | Distinct source declarations must map to distinct linker symbols. |
| E0800 | Compiler phases must preserve their internal invariants and required semantic facts. |
| E0810 | Task execution requires provable preemptibility at otherwise unmodeled calls. |
| E0835 | Member access must use the appropriate namespace, type or instance receiver kind. |
| E0836 | Interface members must use the supported instance dispatch model. |
| E0838 | Static initialization dependencies must have a supported acyclic evaluation order. |
| E0842 | Storage must be definitely initialized before it is read or exposed. |
| E0848 | A subclass constructor must initialize its base exactly once in the required order. |
| E0904 | Control transfer requires an available enclosing target. |
| E0905 | Deferred cleanup must use supported operations without transferring enclosing control flow. |
| E0906 | A consumed native resource must not be used again. |
| E1001 | Context must determine concrete type arguments and callable signatures. |
| E1202 | A match must cover every possible value of its scrutinee domain. |
| E1212 | A let-else failure branch must diverge before successful bindings are used. |
| E1213 | A plain let pattern must be irrefutable. |
| E1301 | An executable entry point must satisfy the supported entry ABI signature. |
| E1303 | An executable must declare its required entry point. |
| E1401 | A format specification must be a supported literal with matching placeholders. |
| E1402 | A value used for display must support the requested display conversion. |
| E1702 | An argument must use the value or reference mode required by its parameter. |
| E1704 | Assignment and reference operands must denote addressable places. |
| E1706 | Live mutable borrows must not overlap conflicting access to the same storage. |
| E1707 | A task borrow must have a supported backing-place and retained-reference representation. |
| E1708 | Borrowed task storage must remain live through completion in its originating block. |
| E2005 | User namespaces must respect the reserved standard-library root and import boundary. |
| E2011 | A module declaration must match the identity under which it is loaded. |
| E2012 | A project manifest must satisfy the supported configuration schema. |
| E2401 | Only the compiler may establish structural Send and Sync marker implementations. |
| E2402 | Types crossing a task or sharing boundary must satisfy its structural Send and Sync requirements. |
| E2408 | Exclusive ownership, restricted provenance and lexical handles must not escape or be reused illegally. |
| E2604 | An operation executed while holding a lock must satisfy the implicit no-wait obligation. |
| E2605 | Held locks must have provably distinct identities and an acyclic acquisition order. |
| E2607 | A supported task or channel wait graph must not contain a proven permanent wait. |
| E2610 | A callable must establish every declared effect or purity obligation. |
| E2611 | An overriding implementation must not weaken inherited effect guarantees. |
| E2630 | Verification obligations must hold and their preconditions must be satisfiable. |
| E2631 | Verification requires supported expressions, declarations and proof prerequisites. |
| E2632 | A verification attempt must obtain conclusive solver evidence within a valid budget. |
| W0206 | Unconditional self-recursion is reported as a control-flow advisory. |
| W0801 | Large task continuation frames are reported as a memory-cost advisory. |
| W0802 | Unobserved task results are reported unless explicitly detached. |
| W0906 | Owned native resources should be closed or escaped before leaving their scope. |
| W1201 | Unreachable or redundant match patterns are reported as a coverage advisory. |
| W2002 | Repeated imports resolving to the same binding are redundant. |
| W2003 | Imported bindings should be used. |
| W2407 | Mutable static storage restricts task execution to a single worker. |
| W2613 | Effect evidence relying on reviewed foreign assumptions must remain visible. |

## Removed codes

A replacement lists the rule(s) now used at the original emission sites. Where
multiple replacements appear, select by the actual violation, not the old number.
"Retired" means the rule has no production emitter; supported syntax and behavior
remain supported. This table is migration documentation, not an alias registry.

| Removed code | Replacement | Former diagnostic / migration |
| --- | --- | --- |
| E0051 | E0050 | String literal reaches its permitted end without a closing quote. |
| E0053 | E0050 | unterminated block comment |
| E0054 | E0050 | malformed numeric literal (bad digit, prefix, `_` or exponent) |
| E0055 | E0052 | float literal out of range for f64 |
| E0101 | E0102 | Missing statement semicolon, or a value-producing block-bodied match arm (parser and defensive checker). |
| E0103 | E0102 | Missing closing brace; unsupported select wait/binding or shadowed sleep timeout; invalid loop/lock invariant/variant syntax. |
| E0104 | E0102 | Missing closing parenthesis. |
| E0105 | E0102 | Expected declaration/fn/interface method, misplaced imports, invalid open modifier, effect annotation on a non-callable, @sending on unsupported declaration kinds, or initializer on an instance field. |
| E0106 | E1704 | Assignment or compound-assignment target is not a supported variable, field, index or static property. |
| E0107 | E0102 | Expected a type, removed closure(...) type spelling, or invalid/nonconstant/negative fixed-array length. |
| E0108 | Retired | Defined without a documented current trigger. |
| E0110 | E0052, E0201, E0109 | Unsupported const type, literal outside the declared integer range, or declared type/literal mismatch. |
| E0203 | E0201 | A statement condition or match guard is not bool; also module-function argument-count mismatch in resolve.rs. |
| E0204 | E0202, E2631 | Negative literal exponent in integer exponentiation; also malformed/invalid contract expressions (contracts.rs). |
| E0302 | E0301 | Rebinding an immutable parameter. |
| E0410 | E0350 | Unknown implemented interface or unknown super-interface. |
| E0411 | E0201 | A class is used where an interface is required in implements or interface extends. |
| E0412 | E0201 | class extends an interface |
| E0413 | E0201 | cannot instantiate an interface |
| E0414 | E0351 | duplicate implemented interface |
| E0416 | E0201 | Interface implementation has incompatible parameter types/modes/count, or uses a static method for an instance requirement. |
| E0417 | E0201 | interface method return type mismatch |
| E0418 | E0350 | unknown method on an interface-typed value |
| E0419 | E0402 | Cross-module access to a private class/enum/interface type or private static property. |
| E0420 | E0550 | Default interface method has a body but lacks self. Bodies with self are supported. |
| E0422 | E0201 | wrong number of generic type arguments for an interface |
| E0424 | Retired | Reserved former multiple interface inheritance rejection; no current emitter. |
| E0426 | E0423 | cyclic class inheritance (`extends` cycle) |
| E0501 | E0402 | Access to a private instance field or method, including construction/member resolution. |
| E0502 | E0350, E0351, E0835 | Unknown field/method/static member, an interface Self field access, or duplicate interface method declaration. |
| E0503 | E0402 | Protected field/method/static-property access from a context that cannot access it. |
| E0551 | Retired | Defined without a documented current trigger. |
| E0552 | E0301 | Assignment to self or another receiver spelling. |
| E0703 | E0701, E0201 | Overriding a non-open inherited method or using an incompatible override signature. |
| E0704 | E0201 | Class-to-class type mismatch selected by type_mismatch_error_code, including incompatible annotated local initialization. |
| E0801 | Retired | Legacy async code; no current emitter. |
| E0802 | E0201 | Sending a value of the wrong type to Channel<T>. |
| E0803 | Retired | Legacy async code; no current emitter. |
| E0804 | Retired | Legacy async code; no current emitter. |
| E0805 | E0201 | A select join case has a non-Task receiver. |
| E0806 | E0350, E0201 | Unknown lock/atomic method or a channel operation on a non-Channel receiver. |
| E0807 | E0102, E0201 | Multiple default select cases, or a select channel operation with a non-Channel target. |
| E0808 | Retired | Reserved former async-loop-backedge rejection; loop backedges are preemptible. |
| E0809 | Retired | Former async function returning a task handle instead of its awaited value; async syntax now fails with E0102. |
| E0811 | Retired | Former non-preemptible synchronous looping helper rejection; no current emitter. |
| E0816 | E0102 | removed `async` syntax (function modifier or call-site prefix) |
| E0817 | E0102 | removed `await` syntax |
| E0818 | E0102 | spawn operand is not a call, or a call has repeated spawn prefixes. |
| E0830 | E0842 | static property requires an initializer |
| E0831 | E0550 | `self` not available in static method (or explicit self on static) |
| E0832 | E0301 | cannot assign to immutable static property |
| E0833 | Retired | Former mutating method on immutable static property rejection; no current emitter under this code. |
| E0834 | E0835 | Static method invoked through an instance using dot syntax. |
| E0837 | E0550 | `self` not available in static property initializer |
| E0839 | E0351 | static member hides inherited static member |
| E0840 | E0102 | constructor `init` must not declare a return type |
| E0841 | E0102 | constructor `init` cannot return a value |
| E0843 | E0102 | constructor cannot be called directly (use `new`) |
| E0844 | E0350 | unknown class in `new` |
| E0845 | E0201 | constructor argument count mismatch |
| E0846 | E0402 | Constructor visibility failure, including base-constructor access and attempted user construction of runtime-only PanicInfo. |
| E0847 | E0102 | object literal is deprecated/rejected — use `new` |
| E0849 | E0550 | Constructor lacks a first bare self parameter (typed/reference receiver is rejected). |
| E0850 | E0102 | constructor `init` cannot use `static`/`fn` method syntax |
| E0851 | E0550 | invalid `super` use: no receiver, no base class, or not `super.method(...)` |
| E0852 | E0842 | constructor reads a field before it is definitely assigned |
| E0853 | E0842 | Use/escape of partially initialized self, or required subclass fields not initialized before a base constructor that may use self. |
| E0890 | E0800 | required checked semantic fact missing at lowering |
| E0901 | E0201 | Ternary/if-expression condition is not bool. |
| E0902 | E0201 | Ternary branches have incompatible types. |
| E0903 | E0102 | Ternary expression lacks its colon. |
| E1002 | Retired | Former outer lambda capture rejection; capturing lambdas are now supported. Remaining occurrences are comments/tests. |
| E1009 | E0301 | Lambda assigns an immutable outer capture; mutable outer captures use shared cells and are allowed. |
| E1011 | Retired | Former capturing lambda where a plain function pointer was required; callable representation now supports captures. Remaining occurrences are comments/tests. |
| E1012 | E1001 | An inline builtin/module builtin has no standalone function address, or polymorphic print/println lacks a concrete callback signature; a typed lambda is required. |
| E1201 | E0201 | Match arms yield incompatible result types. |
| E1205 | E0201, E0350, E0102 | Pattern/scrutinee mismatch; constant used as a binding pattern; enum shorthand without an enum context; invalid class/interface or module-qualified class pattern. |
| E1206 | E1202 | Open integer/String match lacks exhaustive coverage (normally a wildcard). |
| E1207 | E1202 | Bool match does not cover both true and false. |
| E1208 | E0350 | Enum variant name does not exist, in a pattern or construction. |
| E1209 | E0201 | Variant payload/binding arity mismatch, including payload syntax on a fieldless variant. |
| E1210 | E0351 | Same name bound more than once in a destructuring pattern. |
| E1211 | E1001, E0350 | Bare enum variant cannot be uniquely/nameably resolved in this import context. |
| E1302 | E0351 | More than one entry-point main declaration. |
| E1701 | E0301, E2408 | Mutable borrowing of an immutable variable/runtime panic metadata, or writing/escaping a read-only array parameter/alias. |
| E1703 | E1702 | Reference-marked argument passed to a by-value parameter/builtin/select operation. |
| E1705 | E0201 | Reference argument place type does not match parameter type. |
| E1801 | E1001, E0350, E0201 | Cannot infer Option::None or empty/nested array element types; attempts to use, capture, store, discard or fill an unresolved/void-element array; also an unknown Option/Result shorthand variant in resolve.rs. |
| E1802 | Retired | Legacy Option/Result exhaustiveness slot; current coverage uses E1202. |
| E1803 | E1001 | Cannot infer Result::Ok error type or Result::Err success type. |
| E1804 | Retired | Legacy Option/Result exhaustiveness slot; current coverage uses E1202. |
| E1805 | E0201 | Result ? propagates an error type incompatible with the enclosing Result return type. |
| E1806 | E0201 | ? operand is neither Option nor Result. |
| E1807 | E0201 | Option/Result ? used outside a function returning the corresponding family. |
| E2001 | E0350 | cannot find type (needs import from std) |
| E2002 | E0350 | cannot find type (needs import from std) — Map variant |
| E2003 | E0351 | name defined multiple times (import vs local declaration) |
| E2004 | E0351 | import alias defined multiple times |
| E2006 | E0350, E0402 | Unknown item in a known std module; also missing/private item in a user module import. |
| E2007 | E0350, E0102 | Unknown std module or malformed std import path depth. |
| E2008 | E0102 | module declaration must appear before imports and items |
| E2009 | E0351 | duplicate module declaration |
| E2010 | E2005 | `std` cannot be a user module namespace |
| E2013 | E2012 | invalid dependency alias |
| E2014 | E2012 | unsupported manifest version |
| E2015 | E2012 | Invalid Rust dependency manifest entry/configuration. Manifest bridge-path syntax has been retired; see ManifestError::RustDependencyInvalid and its construction sites. |
| E2403 | E2402 | channel item type must be Send (it crosses task/worker boundaries) |
| E2404 | E2402 | interface value crossing a task boundary is not Send |
| E2405 | E2402 | interface value crossing a task boundary is not Sync |
| E2406 | E2402 | implementing class violates an inherited Send/Sync interface contract |
| E2501 | Retired | Reserved former exponentiation backend staging rejection; exponentiation is implemented. |
| E2502 | Retired | Former lock backend staging rejection; locks have HIR/backend lowering. Remaining occurrences are comments/tests. |
| E2601 | E0102 | malformed `lock` statement (e.g. a `mut` binding on `lock read`) |
| E2602 | E0201 | `lock` target is not the lock type the statement's mode requires |
| E2603 | Retired | Reserved former lock-context rejection; locks may park in ordinary functions. |
| E2606 | Retired | Former lock-inside-match resume-shape rejection; current tests accept supported lock match forms. |
| E2612 | E2610 | effect contract cannot be proven |
| E2620 | E2610 | Purity violation or unprovable purity, including unsupported effects under plain @verified. |
| W0803 | W0802 | spawned task bound to a local that is never used |
| E2016 | Retired | Manifest bridge paths were removed. |

## Retained codes with narrower meanings

Some surviving codes previously mixed different rules. Numeric range failures now
use E0052; missing type information uses E1001; unknown members use E0350;
visibility failures use E0402; and invalid namespace or receiver kinds use E0835.
E0201 consistently describes a supplied type, signature or arity mismatch. Unsupported operations use E0202 instead.

E0301 covers write permission, while E2408 covers ownership or restricted-provenance
escape. E2402 describes structural Send/Sync requirements, including channels and
interface promises; loan failures and LocalTask escape use E2408. Missing returns,
including recovery paths, use E0205. Formatting values requires E1402, independently
of format-spec validity (E1401). Source identity collisions use E0351; E0706 remains
for distinct declarations colliding only after linker-name generation.

Purity and other declared effects share E2610. Their detailed obligations, certainty
and witnesses remain distinct. Proof comparison retains internal obligation metadata
through cached analysis; public consumers should inspect the message and evidence,
including `undetermined`, instead of assuming a particular effect from the code.
