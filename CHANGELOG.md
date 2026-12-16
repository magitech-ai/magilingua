# Changelog

All notable changes to Magilingua are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to semantic versioning with pre-1.0 terms: minor versions may break
APIs until 1.0.0.

## [0.3.0] - 2026-12-16

Pilot round-2 follow-ups, published to crates.io. No breaking
changes for language/CLI users since 0.2.0.

### Added

- `Json` constructors: `json_null`, `json_from_bool`, `json_from_int`,
  `json_from_float`, `json_from_str`, `json_array`, `json_object`.
  Construction enforces the parser bounds (depth 512 traps E0607,
  non-finite floats trap E0611), so agents can build JSON values
  instead of hand-concatenating strings.
- `sort_by(xs, less)` builtin: stable sort of any `List<T>` by a
  `fn(T, T) -> Bool` comparator (lambda or fn-typed variable),
  with checker-validated signature and closure-call-identical
  effect propagation.

### Fixed

- Native: `fn` signatures differing only in effects share one
  dispatch enum (previously duplicate emission, E0428 → E0705).
- Native: container equality for `fn`/`Json`/recursive-enum
  elements (previously generated-code failures E0308/E0277,
  fail-closed E0705). All three engines byte-identical.

## [0.2.0] - 2026-12-16

Pilot-driven surface additions (agent soak findings), published to
crates.io. No breaking changes for language/CLI users since 0.1.0
(library `Type`/`Value` gain the `Json` variant, permitted under
pre-1.0 minor-version terms).

### Added

- `sort` builtin for homogeneous `List<Int|Float|Str>`: returns a new
  ascending list, input unchanged; Float NaN traps E0611.
- JSON as a first-class `Json` dynamic type: `parse_json`/`to_json`
  plus accessors (`json_type`, `json_get`, `json_index`, `json_str`,
  `json_int`, `json_float`, `json_bool`, `json_len`, `json_keys`).
  Bounded parsing (depth 512, 100,000 values) with identical
  `Result.Err` messages on all engines; pure (no effects).
- `docs/builtins.md`: complete signature reference for all 44 builtins.

### Changed

- Crate metadata completed for crates.io publication
  (`cargo install magilingua`); CLI `--version` now derives from the
  package version.

## [0.1.0] - 2026-12-16

First release: a complete agent-native language with three engines over one
front end, built by AI agents under gate + independent-review discipline.

### Language

- Lexer, parser, formatter (comment-preserving, idempotent), and checker
  with a catalogued diagnostic system (`magilingua explain <CODE>`).
- Types: scalars, strings, lists/maps (deep nesting to the parser bound),
  structural records, enums (incl. recursive), `Option`/`Result` with `?`
  propagation, and `fn` types with lambda literals capturing locals by value.
- Contracts as executable code: `requires`/`ensures` on named functions,
  verified pure; checked arithmetic and exhaustive match everywhere.
- Modules by textual splice (`import "..."`) plus namespaced imports
  (`import "..." as alias`) with qualified references.

### Safety & security

- Capability effects (`io`, `fs`, `time`, `rand`) inferred transitively,
  verified against declarations (`E0403`), and re-gated at runtime (`E0401`)
  — including through closure calls.
- Budgets by default: step limit, call-depth cap, cumulative charged-byte
  memory accounting (`E0701`/`E0702`/`E0704`).
- Linux `fs` sandbox is dirfd-anchored and TOCTOU-safe (`O_NOFOLLOW` per
  component); loader imports are confined to the entry tree lexically and
  canonically (E0317–E0319).
- Public-AST depth guards at checker/formatter/runtime entries; deep-value
  teardown is iterative at every drop site.

### Engines

- Tree-walking interpreter (reference oracle).
- Bytecode VM (`--engine vm`) sharing builtin execution and charge sites.
- Native AOT backend (`--engine native`): transpiles the checked program to
  a self-contained Rust binary behind the same checker/policy, covering the
  full grammar except the documented residuals below; iterative walkers
  mirror interpreter size/display/equality semantics exactly.

### Interoperability

- CLI: `check`, `run`, `test`, `describe`, `explain`, `fmt`, with `--json`
  machine-readable protocols and catalogued exit codes.
- Library API: `load`/`describe_json`/`interface_hash`, `run_main`/`run_test`
  under a `Policy` (engines, effects, budgets, seed).
- Host effects seam: embedders supply `Policy::host_effects`
  (filesystem, plus defaulted `clock_ms`/`next_u64` time/rand methods);
  abstention keeps the core sandbox/clock/PRNG bit-for-bit.
- Ecosystem consumers: magirunes `magilingua_check` (released) and
  `magilingua_run` (released in 0.4.7) with a live Magimoire probe.

### Verification

- Deterministic in-repo fuzzers (mutation + three-engine differential
  harness comparing output/traps/filesystem snapshots) and property tests
  (formatter idempotence, checker soundness, generated-expression
  soundness), all bounded in the gate/CI.
- Opt-in coverage-guided libFuzzer harness in the detached `fuzz/` crate
  (nightly only; the shipped crate remains zero-dependency).
- Every change lands behind the full gate (fmt/clippy/tests/formatter
  checks/example smoke on all engines) with counterfactual test proofs.

### Known residuals

- Native backend: `fn`-typed globals take dummy-site defaults; deep
  *literal* programs pay superlinear one-shot `rustc` compile time
  (parser-bounded); variable-carried widening that would rebuild List/Map
  containers at escaping sites fails closed E0705.
- Non-Linux `fs` confinement is canonicalize-then-open (documented TOCTOU
  residual in `docs/SECURITY.md`); Linux is race-free.
- Effect snapshots for lambdas called through variables are approximate
  in the checker; the runtime gate remains authoritative.
