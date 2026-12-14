# Benchmarks

Measured 2026-12-13 on the development machine (release build,
`cargo build --release`), interpreter only — there is no native codegen yet.

| Program | Work | Command | Wall time |
| --- | --- | --- | --- |
| `fib.magilingua` | fib(25), ~150k calls | `magilingua run bench/fib.magilingua` | 0.09 s |
| `sum.magilingua` | sum of range(0, 1_000_000) | `magilingua run bench/sum.magilingua --max-steps 100000000` | 0.51 s |

Debug builds are roughly 5–7× slower (fib25: ~0.6 s).

Notes:

- `range(a, b)` materializes a `List<Int>`; the sum benchmark therefore
  includes building a million-element list. A lazy range is on the roadmap.
- The step budget counts interpreter ticks (statements, expressions,
  calls), not source-level operations, so `--max-steps` needs headroom:
  one loop iteration costs roughly ten ticks.
- These numbers exist to catch regressions, not to claim native speed.
  A bytecode VM or native backend is a post-v0.1 project (see
  `docs/ROADMAP.md`).
