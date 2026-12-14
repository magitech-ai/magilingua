# Magilingua roadmap

v0.1 ships the front end + interpreter + agent protocol. The following
are ordered by *what must be true before the next claim is made*, not by
ease. Nothing here is implied to exist today.

## v0.2 — hardening

- [x] Fuzzing for the lexer/parser/checker: deterministic in-repo
      mutation harness (`tests/fuzz_harness.rs`) + corpus
      (`fuzz/corpus/`), run bounded in the gate/CI on every change
      (set `MAGILINGUA_FUZZ_ITERS` up to 1,000,000 and
      `MAGILINGUA_FUZZ_SEED` locally for deeper campaigns). Missing
      corpus seeds fail closed; each fuzz test has a deadline, and the
      mutation campaign has a thirty-minute maximum. Found and fixed
      unbounded-recursion stack overflows (deep parens/unary/binary and
      postfix chains (100-operation cap)/types/blocks/else-if/interpolation
      now produce `E0208`/`E0102` diagnostics);
      counterfactual: removing the guards makes the harness abort.
      libFuzzer/cargo-fuzz deferred — needs nightly + a sys crate,
      against the zero-dependency rule; revisit if a consumer named
      nightly toolchain coverage appears.
- [x] TOCTOU-safe path resolution (dirfd-relative opens on Linux):
      component-by-component walk anchored to open directory fds via
      `/proc/self/fd/<fd>/<name>` with `O_NOFOLLOW` on every component
      (pure `std`, no new dependencies); on Linux any symlink
      component — final, intermediate, or dangling write target — is
      denied (`E0703`). Non-Linux keeps canonicalize-then-open,
      including following in-root symlinks that land inside the root
      (documented residual risk in SECURITY.md). Counterfactual:
      removing `O_NOFOLLOW` fails all five symlink tests.
- [ ] Memory accounting: allocation budget alongside the step budget so
      `range`/concat bombs trap with a named code.
- [ ] Property tests: formatter idempotence over the example corpus;
      checker soundness spot-properties (no `Never` leaks into output).
- [ ] Add independent recursion guards and fuzz probes for public AST
      consumers (`check::check`, formatter, runtime), including caller-built
      ASTs. The load-pipeline fuzzing intentionally covers source input only;
      lexer diagnostics stop that input before parsing/checking. Acceptor:
      Magilingua maintainers; phase: v0.2 hardening.
- [ ] Depth-guard `Value::display`/`debug` rendering: self-referential
      values (a list pushed into itself) recurse unbounded today and
      can overflow the stack when printed or stringified. Needs
      runtime probes (load-pipeline fuzzing cannot reach it). Deferred
      from the diagnostic-catalogue deepening, where equality got the
      same treatment (`E0607` trap).
- [ ] Split catch-all `E0606` into granular runtime codes (loop
      control outside a loop, invalid assignment target, unknown name
      at runtime, ...). Deferred from the diagnostic-catalogue
      deepening, which reworded `E0606` honestly instead of
      renumbering in the same change.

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

- First-class principles govern all work (see `docs/DESIGN.md`):
  separation of concerns, single source of truth, DRY-as-knowledge,
  explicit over implicit, fail closed / least privilege, verifiability
  over assertion, reversibility, bounded by default, determinism,
  provenance/locality. Violations require an explicit, evidence-backed
  exception in the PR.
- Known SSOT debt to retire: effect names are stringly repeated across
  checker (`builtin_effect`), runtime gates, and CLI parsing — replace
  with one `Effect` enum defined once and referenced everywhere.
- No backwards-compatibility shims before 1.0.0: one current path,
  callers migrated directly.
- Every new diagnostic code ships with `magilingua explain` text and an
  end-to-end CLI test, including a counterfactual (break it, watch the
  test fail) where the property is a safety guarantee.
- Every new builtin ships an effect classification and a policy test.
