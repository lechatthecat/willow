# Rust API proposals

Run the reviewed adapters in this example with `willow run . --offline`.
The dependency is local. The sample exercises scalar values, strings, bytes,
call-duration borrows and a public reexport. The adapter module also includes
nested Option/Result and unit returns.

To inspect new proposals, first collect metadata with an installed rustdoc
format-61 toolchain. Collection may execute Cargo build scripts and macros.

```sh
willow rust discover . --package proposal_api --provider-toolchain /path/to/toolchain --offline --format json > discovery.json
willow rust propose . --metadata discovery.json --alias proposal_api --select proposal_api::scalar=scalar_candidate --check-only --offline
willow rust propose . --metadata discovery.json --alias proposal_api --select proposal_api::scalar=scalar_candidate --destination ../proposal-review --offline
```

`--check-only` reads metadata and reports decisions without writing files or
invoking Cargo. `--destination` compiles the candidate through the native bridge
and creates a new review directory only on success. It does not apply changes
to the original project. The destination's parent must already exist. Existing
destinations, including empty directories, are rejected. Review the generated
Rust module, Willow imports and `proposal.json` before using them.

Repeat `--select PACKAGE::PATH=NAME` to select more APIs. Names occupied by
explicit adapters remain reserved. Different paths with the same leaf name
need different adapter names. `--alias` is the Cargo-resolved library name from
discovery; it may differ from the package name.

Discovery schema 2 records canonical standard types, alias targets and free
function evidence. Proposal schema 1 reports `supported`, `unsupported` or
`ambiguous`, with stable reason codes and locations when available. A supported
check-only result is a candidate, not a compiled adapter. Generated calls retain
ordinary conservative foreign effects, including panic, allocation, I/O and
suspension. No scheduler or purity assumptions are inferred.

Limits appear in each proposal. Each flag accepts a positive integer:

| Flag | Default | Hard ceiling |
| --- | ---: | ---: |
| `--max-source-bytes` | 8388608 | 33554432 |
| `--max-nodes` | 100000 | 1000000 |
| `--max-depth` | 16 | 32 |
| `--max-arity` | 32 | 128 |
| `--max-items` | 1024 | 4096 |
| `--max-output-bytes` | 4194304 | 16777216 |

Unsupported or unresolved signatures require a handwritten adapter. Generation
never guesses a type from its leaf name or executes the selected function.
