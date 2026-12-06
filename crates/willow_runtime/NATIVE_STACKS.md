# Native recursion depth

Willow native calls consume native stack space. Inferred waiting calls use
compiler continuation frames instead, and ordinary waits do not retain a native
stack. There is no fixed Result/enum recursion-depth limit. Stack
exhaustion is fatal: it is not a recoverable language panic and does not run
`recover` or `defer` on the exhausted stack.

## Stack budgets

Willow `main` runs as the first task, including plain `fn main`. Native call
chains that need stackful preemption or foreign suspension run on runtime-owned
native stacks lent to the task for that region. The default requested size is
**8 MiB** per stack on Linux, macOS and Windows.

Set **`WILLOW_TASK_STACK_BYTES`** before launching the executable to change this
budget without rebuilding or relinking the program or runtime. It applies to
main, spawned tasks and cancellation cleanup stacks, including recycled stacks.
For example, after `willow build example/task_stack_size.wi -o task_stack_size`:

```sh
# Linux / macOS: 64 MiB per native task stack
WILLOW_TASK_STACK_BYTES=67108864 ./task_stack_size
```

```powershell
# Windows PowerShell
$env:WILLOW_TASK_STACK_BYTES="67108864"
./task_stack_size.exe
```

The value is an ASCII decimal byte count from **1048576 (1 MiB)** through
**1073741824 (1 GiB)**, inclusive. Only digits are accepted, with no whitespace,
sign or suffix. Empty, nonnumeric, non-Unicode and out-of-range values terminate
with a configuration diagnostic and exit status 1 before user code runs. Unset
selects 8388608 bytes. The setting is sampled once per process during runtime
initialization; changes made by running application code have no effect. There
is no project key or CLI flag. The compiler does not bake this environment value
into the executable.

The minimum leaves room for runtime operations and overflow handling; it is not
a promise that every program fits. The maximum bounds each reservation and leaves
room for platform rounding and overhead. Corosensei still provides the guard
pages and platform entry/overflow overhead; requested bytes may be rounded up.
Overflow remains fatal with the synchronous-helper diagnostic (exit 101), and
does not run `recover` or `defer` on the exhausted stack.

Larger sizes increase virtual address reservations per active lent stack and
potential resident memory as recursion touches pages. A worker also caches up
to 256 idle native stacks, whose touched pages can remain resident until reuse
or worker exit. Ordinary suspended tasks retain compiler frames rather than a
whole native stack. Allocation can still fail within the allowed range; use
iteration for unbounded native input nesting.

`RUST_MIN_STACK` and `ulimit -s` do not resize task stacks. Native host code
outside the task driver uses OS thread stacks, whose limits remain controlled
by the host and executable configuration.

## Compare source depth with physical frames

The release optimizer expands eligible small, pure scalar self-recursion by up
to three extra levels. In the simple `return dive(n - 1) + 1` fixture, one native
frame handles **four source levels**. GC-owning locals and Result/enum returns
are ineligible. Debug checked arithmetic also prevents this expansion.

The x86-64 frame cost includes the return address and saved frame pointer, not
just the `sub rsp` immediate. Root registrations return before the recursive
call; they do not each retain an additional native call frame. Root slots are
already included in the generated native frame, while their addresses are
stored separately in a growable thread-local heap vector (8 bytes per address
on x86-64, plus vector spare capacity). Runtime calls, allocations and GC require
some transient stack headroom.

Historical measurements (before main became a task) on Linux x86-64 at commit
`810bdc1`, using the fixtures in
`tests/fixtures/native_stack_depth/` (depth intervals are 128 source levels):

| Shape | Build | Native bytes/frame | Source levels/frame | Descent root registrations/frame | Successful depth, 1 MiB process stack | Successful depth, 8 MiB task stack |
|---|---|---:|---:|---:|---:|---:|
| i64 | release | 32 | 4 | 0 | 130,048 | 1,048,448 |
| live String local | release | 80 | 1 | 2 | 13,056 | 104,832 |
| Result<i64, String> with `?` | release | 144 | 1 | 8 | 7,168 | 58,240 |
| enum with Array payload | release | 144 | 1 | 8 | 7,168 | 58,240 |
| i64 | debug | 64 | 1 | 0 | 16,128 | 130,944 |
| live String local | debug | 96 | 1 | 2 | 10,752 | 87,296 |
| Result<i64, String> with `?` | debug | 160 | 1 | 8 | 6,400 | 52,352 |
| enum with Array payload | debug | 160 | 1 | 8 | 6,400 | 52,352 |

These are fixture-specific measurements, not guaranteed limits. Argument size,
ASLR, compiler version, call shape, GC and platform change the boundary. Consult
the generated code when comparing different programs.

For release Result recursion, 1/2/4 MiB process stacks reach approximately
7,200/14,500/29,100 levels: native stack use scales with the 144-byte frame.
The effective release scalar cost is 32/4 = 8 bytes per source level; the
Result/scalar depth ratio is therefore about 144/8 = **18**, not 144/32 = 4.5.
A coarse doubling probe beginning at 1,000 reports last-success values of
1,024,000 and 32,000 on an 8 MiB budget even though their true limits are about
1,048,000 and 58,000. The apparent 32x gap follows from expansion and sampling;
it is not evidence of a separate root-stack cap.

The focused regression tests
`native_stack_overflow::depth_regression::result_maximum_depth_follows_task_stack_`
measure successful/overflowing depth intervals in debug and release on Linux,
verify returned values, reject unrelated failures, and check that process stack
limits do not change the main task budget. The fixed-depth
`task_stack_size::task_stack_size_fixed_depth_main_spawn_debug_release` test runs
the same executable with unset, explicit 8 MiB, 1 MiB and 128 MiB budgets: depth
4096 of a wide native frame overflows the smaller budgets and succeeds at 128
MiB, for main and spawned tasks, with one and two workers. The existing overflow
matrix covers ten other call/frame shapes in both build modes on supported hosts.
