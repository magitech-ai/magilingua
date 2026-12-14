# Benchmarks

Measured 2026-12-14 on the development machine (release build,
`cargo build --release`). Two engines share the checker, policy,
builtin execution, and charges: the tree-walking interpreter
(default) and the bytecode VM (`--engine vm`). Medians of 9
interleaved runs; absolute times vary with machine load, the ratio
is the signal.

| Program | Work | Command | Tree | VM |
| --- | --- | --- | --- | --- |
| `fib.magilingua` | fib(25), ~150k calls | `magilingua run bench/fib.magilingua` | 0.10 s | 0.08 s |
| `sum.magilingua` | sum of range(0, 1_000_000) | `magilingua run bench/sum.magilingua --max-steps 100000000` | 0.41 s | 0.29 s |

Add `--engine vm` to either command for the VM numbers.

The native backend (`--engine native`, subset only — see
`docs/ROADMAP.md` v0.5) transpiles the checked program to Rust,
compiles it with `rustc -O` (about 0.18 s for these tiny
programs), and runs the binary. One-shot wall time therefore
includes compilation:

| Program | Native total (compile + run) | Compiled binary alone |
| --- | --- | --- |
| `sum.magilingua` (1M iterations) | 0.22 s | 0.003 s |
| `fib.magilingua` (fib(25)) | 0.23 s | 0.004 s |

(Medians, 2026-12-14, same machine; binary-only measured on the
preserved temp binary.) The binary itself is roughly 20-70x
faster than the VM on these programs; the compile step dominates
one-shot runs and amortizes across repeated executions.

Debug builds are roughly 5–7× slower (fib25: ~0.6 s).

Notes:

- The `range(a, b)` builtin materializes a `List<Int>` (and charges
  for it); `for i in range(a, b)` iterates lazily without
  materializing, which is what `sum.magilingua` now measures
  (0.51 s → 0.28 s after laziness landed).
- The step budget counts interpreter ticks (statements, expressions,
  calls), not source-level operations, so `--max-steps` needs headroom:
  one loop iteration costs roughly ten ticks.
- These numbers exist to catch regressions, not to claim native speed.
  Native codegen remains a longer-term item (see `docs/ROADMAP.md`).
- Step-budget trap *points* differ by engine (VM ticks per
  instruction, tree walker per evaluation); very deep recursion
  under a raised `--max-depth` completes on the VM (heap frames)
  where the tree walker may overflow the host stack. Allocation
  charges and trap codes/messages/spans are otherwise identical
  by construction and by differential test.
