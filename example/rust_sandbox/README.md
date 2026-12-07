# Isolated Rust build

Run `willow run example/rust_sandbox --sandbox-rust`. Expected output: `42`.
Use `willow doctor example/rust_sandbox --format json` to inspect backend support.
Linux needs bubblewrap with user namespaces, Landlock and a systemd user manager
with delegated memory and process controllers. The installed Rust toolchain must
match the Rust release used to build Willow and its runtime. Other hosts fail closed.

The flag isolates compilation only. After compilation, `run` executes the linked
application with the caller's privileges. Native code in that application is not
contained by this option.

Dependency downloads are a separate, explicit trusted preparation step. The
sandbox always resolves offline; it does not mount Cargo credentials or config.
The source tree and installed dependencies are read-only. Temporary compilation
state is discarded, including after failure. Successful archives use a private
lease until linking finishes and never enter the trusted Cargo cache.

`--sandbox-rust-policy FILE` accepts a JSON serialization of the public `Policy`
type. Version 1 supports deny-only networking and the executable classes
`system`, `toolchain`, and `generated`. Environment additions are limited to
`LANG`, `LC_ALL`, `TZ`, and `SOURCE_DATE_EPOCH`. Additional `read_roots` authorize
source directories, not home or operating-system roots. Unknown fields and
unsupported relaxations are errors. The defaults limit memory to 4 GiB, build
storage to 2 GiB, exported archives to 512 MiB,
the process tree to 256 tasks and each contained build/link phase to 300 seconds
at two CPU cores. The final linker runs under the same containment policy.

Policy files are limited to 64 KiB, worker request/response metadata to 8 MiB,
and diagnostics to 64 KiB. Interrupted host processes leave only private staging;
the next use of that staging parent reclaims abandoned build leases. Output
publication retains recovery backups if the host is interrupted or rollback
cannot finish because of a filesystem error.

Runtime auto-build and strict `doctor` tool probes use the same isolated worker
and sanitized toolchain environment. The executable, native distribution and
source map are prepared privately before publication. Publication errors restore
previous outputs and both project locks; if the filesystem prevents restoration,
the error identifies the retained recovery backups.
