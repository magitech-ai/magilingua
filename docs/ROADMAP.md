# Magilingua roadmap

v0.1 ships the front end + interpreter + agent protocol. The following
are ordered by *what must be true before the next claim is made*, not by
ease. Nothing here is implied to exist today.

## v0.2 — hardening

- [ ] Fuzz targets for lexer/parser/checker (libFuzzer via cargo-fuzz);
      the parser must never panic on adversarial input.
- [ ] TOCTOU-safe path resolution (dirfd-relative opens on Linux).
- [ ] Memory accounting: allocation budget alongside the step budget so
      `range`/concat bombs trap with a named code.
- [ ] Property tests: formatter idempotence over the example corpus;
      checker soundness spot-properties (no `Never` leaks into output).

## v0.3 — performance

- [ ] Bytecode VM behind the same checker/policy, benchmarked against
      the interpreter numbers in `bench/README.md`; the interpreter
      remains as the reference oracle for differential tests.
- [ ] Lazy `range` in `for` (no materialization), then re-measure
      `bench/sum.magilingua`.

## v0.4 — expressiveness, only with named consumers

- [ ] Modules (`import` with the same effects discipline across files).
- [ ] Closures *or* a documented rejection, decided by whichever a real
      agent workload needs first.
- [ ] Host effects seam: hosts (e.g. an Animas-based runtime) expose
      services as declared effects; Magilingua code still cannot name an
      ungranted capability.

## Standing rules

- No backwards-compatibility shims before 1.0.0: one current path,
  callers migrated directly.
- Every new diagnostic code ships with `magilingua explain` text and an
  end-to-end CLI test, including a counterfactual (break it, watch the
  test fail) where the property is a safety guarantee.
- Every new builtin ships an effect classification and a policy test.
