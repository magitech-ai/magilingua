# Benchmarks

Measured 2026-12-14 on the development machine (release build,
`cargo build --release`). Three engines share the checker, policy,
and charges: the tree-walking interpreter (default), the bytecode
VM (`--engine vm`), and the native backend (`--engine native`,
subset only — see `docs/ROADMAP.md` v0.5). Medians of 9 interleaved
runs; absolute times vary with machine load, the ratio is the signal.

| Program | Work | Command | Tree | VM |
| --- | --- | --- | --- | --- |
| `fib.magilingua` | fib(25), ~150k calls | `magilingua run bench/fib.magilingua` | 0.14 s | 0.12 s |
| `sum.magilingua` | sum of range(0, 1_000_000) | `magilingua run bench/sum.magilingua --max-steps 100000000` | 0.29 s | 0.22 s |

Add `--engine vm` to either command for the VM numbers.

The native backend transpiles the checked program to Rust,
compiles it with `rustc -O`, and runs the binary. One-shot wall
time therefore includes compilation — currently ~0.35–0.45 s for
these tiny programs (the generated prelude — sandbox, display
and size helpers — has grown with the subset), which dominates:

| Program | Native total (compile + run) |
| --- | --- |
| `sum.magilingua` (1M iterations) | 0.37 s |
| `fib.magilingua` (fib(25)) | 0.39 s |

Measured on the preserved compiled binary, execution alone was
0.003–0.004 s for these programs (2026-12-14, earlier slice) —
the compiled binary is roughly two orders of magnitude faster
than the VM; the compile step dominates one-shot runs and
amortizes across repeated executions. Native execution requires
`rustc` on PATH at run time; the library stays zero-dependency.

Debug builds are roughly 5–7× slower (fib25: ~0.6 s).

Notes:

- The `range(a, b)` builtin materializes a `List<Int>` (and charges
  for it); `for i in range(a, b)` iterates lazily without
  materializing, which is what `sum.magilingua` now measures
  (0.51 s → 0.28 s after laziness landed).
- The step budget counts interpreter ticks (statements, expressions,
  calls), not source-level operations, so `--max-steps` needs headroom:
  one loop iteration costs roughly ten ticks.
- Step-budget trap *points* differ by engine (VM ticks per
  instruction, native per op/call/loop-head, tree walker per
  evaluation); very deep recursion under a raised `--max-depth`
  completes on the VM (heap frames) where the tree walker may
  overflow the host stack. Allocation charges and (outside step
  points) trap codes/messages/spans are otherwise identical by
  construction and by differential test.
