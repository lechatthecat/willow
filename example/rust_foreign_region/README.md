# Synchronous foreign safe regions

Run `willow run example/rust_foreign_region --offline`.

Both unreviewed functions use the same conservative synchronous bridge. `main`
runs as a Task, so each call runs on the bounded Rust pool and the scheduler
worker stays free. The native body blocks until a spawned Willow Task has run
minor and major collections, printed `42` and called back `progressed`. Borrowed
strings, native stack addresses and same-thread native callbacks survive the
wait. The 30-second timeout is a failure guard, not synchronization.

Expected output:

```text
42
unknown input survives
42
blocking input survives
```

See [`rust_blocking_pool`](../rust_blocking_pool) for two pool calls that
meet each other.
