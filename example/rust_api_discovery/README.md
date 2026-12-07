# Optional Rust API discovery

Run the explicit adapter with the normal stable toolchain:

```sh
willow run example/rust_api_discovery --offline
```

It prints `42`. No rustdoc JSON provider is needed for a build or for
`willow query rust-bridge --project-dir example/rust_api_discovery`.

To inspect the dependency API, select an already installed Rust toolchain whose
rustdoc emits JSON format 61:

```sh
willow rust discover example/rust_api_discovery --package discovery_math \
  --provider-toolchain /path/to/installed/toolchain --offline --format json
```

The directory must contain `bin/cargo`, `bin/rustc` and `bin/rustdoc` (with `.exe`
on Windows). Discovery does not install toolchains. Use `willow rust metadata`
to resolve and save a lock explicitly before adding `--frozen` to discovery.
`--target TRIPLE` selects the target; dependency features come from
`project.toml`. Package selection accepts a resolved direct Cargo alias or an
exact Cargo package ID, including its version.

Discovery may run build scripts and procedural macros with the current user's
privileges. `--sandbox-rust` fails with `DiscoveryPolicyDenied` before starting
any tools: the discovery provider is not integrated into the strict build
sandbox. Normal sandboxed adapter builds retain their existing support.

The schema-1 document uses stable item identities and shared named-type paths.
Functions, modules and reexports are inspected; other item kinds are retained
with unsupported type facts explicitly unknown. Each item records its Rust
namespace, so same-named type and value reexports keep distinct identities.
Stripped modules can lack a canonical path: these items use `path_known: false`
and an empty `path`, with a source definition anchor for their identity. Facts
that cannot be resolved stay unknown and make the document partial. The never
type is represented as `{"kind":"never"}`.

Glob and anonymous imports have declaration identities, so equal display names
do not collapse their edges. `publicly_reachable: true` records a proved public
route. `reachability_known: false` means unresolved reachability, including
competing globs or shadowing that cannot be resolved from the provider's partial
graph. Simple forwarding chains remain supported. External types without a
resolved Cargo package/version are `unknown`, not shared named-type references.
Their reexport targets are distinct unresolved reference vertices with empty,
unknown paths; those IDs do not assert equality or inequality between the
underlying Rust types. Omitting the unproven external path also avoids copying
long paths for every alias.

`cfg_complete: false` means the recorded target cfg facts cannot enumerate all
configuration supplied by Cargo/build scripts. Such
results are partial and do not certify automatic binding or ABI/lifetime safety.
Rust compilation of the explicit adapter remains authoritative.

Imports are limited to 32 MiB, one million JSON nodes and depth 96 by default.
Provider objects other than the indexed item/path tables have a 64-field limit.
The library request can select tighter byte/node/depth limits. Source inventory has matching
byte/node limits, and canonical path expansion is also bounded. Unsupported
provider schemas and missing tools report `DiscoveryUnavailable`; invalid input,
Cargo failures and policy denials have distinct diagnostics. Raw tool errors and
provider documentation are not copied to the result.

Validated documents are published atomically in a discovery subdirectory of the
external cache. Its generated Cargo root never replaces normal adapter metadata
or warm build artifacts.
Each explicit discovery request regenerates provider output; it never trusts an
old cache entry to bypass Cargo or rustdoc. The identity includes source, lock,
tools, target, features, cfg, policy and provider content. This conservatively
trades repeated generation for freshness when builds have opaque inputs.
