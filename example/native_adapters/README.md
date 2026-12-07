# Explicit C and C++ adapters

These examples need Python 3, Rust/Cargo and a native compiler driver plus an
archiver. On Windows use a developer command prompt; `CC`, `CXX`, and `AR` can
select tools. Preparation copies source files and records tool identities; Willow
performs native compilation during `build` or `run`.

```sh
python3 example/native_adapters/prepare.py c target/c-adapter-example
cargo run --bin willow -- run target/c-adapter-example
cargo run --bin willow -- run target/c-adapter-example --frozen
python3 example/native_adapters/prepare.py cpp target/cpp-adapter-example
cargo run --bin willow -- run target/cpp-adapter-example
```

The C example prints `42`, a Unicode string, a byte length, six checked errors,
and `true` for balanced foreign allocation/free counts. The C++ example prints
`42`, `C++ exception contained`, and a zero live-object count. Its handwritten
`extern "C"` wrappers catch all exceptions, including construction errors.
C++ object layout stays private. Rust `Counter` values use the existing typed,
generation-checked bridge handles and explicit close/`use` cleanup.

A target's native artifact may supply a `build` table instead of prebuilt link
inputs. It requires a local source tree, static linkage and an empty `inputs`
array. Do not add a second entry for native code already built by Cargo. Existing
prebuilt/static/shared/system entries keep their previous behavior.

The generated manifest demonstrates these fields:

- `compiler`, `archiver`, `linker`: absolute tool paths, descriptive versions and
  verified SHA-256 fingerprints. `linker` is the compiler driver used for the
  final link; use the C++ driver when its standard library is required.
- `target`, `family`: explicit target triple and `gnu`, `clang` or `msvc` command
  syntax. Clang receives `--target`; fixed-target GNU/MSVC tools must match their
  declared target. Compiled object architecture and object format are checked.
- `language`, `dialect`: `c` with `c11`/`c17`, or `cpp` with `c++17`/`c++20`.
- `sources`, `headers`, `adapter`: source-relative files. The adapter is compiled
  once alongside the other source units. `header-roots` supplies include folders.
  The entire declared source tree, including headers, is fingerprinted and
  copied once into the build's private input snapshot.
- Optional `sysroot = { path = "/absolute/sdk", sha256 = "..." }`: an explicit
  tree digest verified before use, passed as `--sysroot` for GNU/Clang. Like native
  source trees, this input must not contain symbolic links.
- `flags`, `link-flags`, `defines`, `environment`: recorded build inputs. Allowed
  compiler flags cover optimization, debug information, PIC, threads and warnings;
  link flags support `-pthread` and `-g`. Use the structured path fields rather
  than response files, injected includes or unrecorded link dependencies. The
  native tool environment is cleared before the declared environment is applied.

Source builds currently require `reproducible = false`: platform compiler drivers
can read SDK/support files outside the declared input trees. Their diagnostic
explicitly reports this limitation. Declared sources, sysroots, tool executables,
versions, environment and options participate in identities; this is not a claim
of a hermetic host SDK. Re-run preparation after intentionally changing native
sources/tools; frozen resolution rejects stale manifests or lock identities.
No build artifact cache is introduced, and Cargo continues to own Rust builds.

Resolution runs no native subprocesses. Build invokes only the selected host
compiler and archiver, and final linking invokes the selected driver. There is
no configure-command or target-probe execution facility. `--sandbox-rust` fails
closed for source builds with `SandboxUnavailable`; it never falls back to an
unsandboxed native compiler.

`crates/willow_abi/include/willow_native.h` defines fixed-width wire types and the
layout descriptor. `crate::bridge::c` exposes matching types inside native Rust
modules. Verify the descriptor before using a foreign entry point.
`crate::bridge::native::OwnedBuffer` adopts a response immediately, checks sizes,
encoding and ownership, copies into Rust storage and invokes the supplied owner
release hook exactly once, including errors and early drop. Its unsafe constructor
requires valid memory and a non-unwinding matching release hook; arbitrary native
code is not made memory-safe. The hook owns a separate context so malformed
lengths are never used to reconstruct or free the allocation. Freeing occurs in
the allocator's own module, including across Windows CRT boundaries.

Blocking calls reuse the bridge's owned `Send` transfer and panic boundaries.
Foreign buffers stay on the worker until copied; raw foreign pointers are not
implicitly made `Send`. Retained callbacks use the existing runtime token queue;
the header declares opaque owned handles, clone/close/release, request, cancel
and shutdown. `tests/fixtures/native_adapters/callbacks.c` demonstrates C callback
ownership. Native adapters must release tokens and join their producer threads
before teardown. Source-built code is statically linked and stays loaded for the
process lifetime; the existing shared-library registry also pins loaded code.
C++ exceptions must be caught in every wrapper. Longjmp across the bridge,
cross-language unwinding, native crash recovery and arbitrary C++ header binding
are not provided; process isolation is needed to contain native crashes.
