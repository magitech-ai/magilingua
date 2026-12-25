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
      Cumulative interpolation depth (2026-12-25): interpolation
      sub-parsers previously reset `Parser.depth` to 0, so composed
      inputs (5 nested `f"..."` × 90 parenthesised expressions)
      overflowed the stack before the post-parse AST-depth gate.
      Sub-parsers now inherit the parent's depth via `Parser::with_depth`,
      making the `guarded` cap cumulative across interpolation
      boundaries; regression seed `interp-depth-compose.magilingua`
      pins `E0208` (pre-fix: stack overflow, exit 134).
      libFuzzer harness (2026-12-15, opt-in): feasibility
      probe found only the stable toolchain installed and
      `cargo fuzz` absent, with `libfuzzer-sys` an external
      crate — so the harness lives in a detached `fuzz/`
      crate (own `[workspace]`, never built by stable
      gates/CI; the shipped crate stays zero-dependency).
      One target (`magilingua_fuzz`) drives load/check,
      formatter idempotence, describe, and small-budget
      tree/VM runs (native excluded — covered by the
      differential harness). Campaigns are local, nightly
      only: `RUSTUP_TOOLCHAIN=nightly cargo fuzz run
      magilingua_fuzz` from `fuzz/` after seeding the corpus
      from `fuzz/corpus/` + `examples/`. First campaigns
      clean (85k+ coverage-guided runs, no crashes;
      injected-panic counterfactual detected as a crash
      artifact). The deterministic harness above remains the
      CI coverage mechanism; libFuzzer is the deeper,
      on-demand sweep.
      Post-0.3.0 campaign (2026-12-18): the mutation corpus was
      extended with 21 Json/sort/sort_by tokens and three
      check-clean seeds (PR #80) so the new surface is actually
      reached. All campaigns clean, explicit exit 0: 3 × 200,000
      deterministic mutations (seeds 20261218, 48879, 314159;
      600,000 cases), 2 × 2,000 differential tree/vm/native runs
      (seeds 20261218, 48879; 4,000 programs), and 85,000
      libFuzzer runs (55k seed 20261218 + 30k seed 8675309),
      zero artifacts, zero panics or engine divergences.
- [x] TOCTOU-safe path resolution (dirfd-relative opens on Linux):
      component-by-component walk anchored to open directory fds via
      `/proc/self/fd/<fd>/<name>` with `O_NOFOLLOW` on every component
      (pure `std`, no new dependencies); on Linux any symlink
      component — final, intermediate, or dangling write target — is
      denied (`E0703`). Non-Linux keeps canonicalize-then-open,
      including following in-root symlinks that land inside the root
      (documented residual risk in SECURITY.md). Counterfactual:
      removing `O_NOFOLLOW` fails all five symlink tests.
- [x] Memory accounting: cumulative allocation budget alongside the
      step budget (`--max-memory`, default 268,435,456 charged bytes;
      strings/containers charged at creation, builtin results charged
      at result size, `range`/concat bombs trap `E0704`). Charging is
      cumulative and conservative (shared values re-charged per
      result), documented in SECURITY.md guarantee 5.
- [x] Property tests (`tests/property_tests.rs`): formatter
      idempotence + reparse + diagnostic-code preservation over the
      example/bench corpus; checker soundness spots (no `Never`
      leaks into the checked interface, declared ⊇ inferred effects,
      startup ⊆ main effects) over corpus + edge snippets; seeded
      generated-expression soundness (400 cases: checker accepts or
      rejects with catalogued codes; accepted programs run or trap
      with catalogued codes, never panic). Differential engine
      fuzzing (`differential_engines_agree` in the same harness):
      corpus + mutated programs run on tree/vm/native under
      per-engine temp fs roots, comparing output, trap shape, and
      resulting filesystem snapshots (documented step-tick and
      native-subset boundaries excepted); 2,000-mutant local
      campaigns clean at introduction.
      Formatter comment placement (2026-12-15): trailing
      comments stay trailing their statement/item and own-line
      body comments keep block indentation (lexer-annotated
      line position + a cursor threaded through item/block
      formatting); comments in unmodeled positions (inside
      expressions, match arms, enum declarations, signature
      lines) relocate to the following boundary — never lost,
      idempotent. Removes the documented v0.1 trailing-comment
      limitation; pinned by exact-output CLI tests with
      counterfactuals (disabling trailing attachment or
      pre-statement emission relocates comments and fails them).
- [x] Add independent recursion guards and fuzz probes for public AST
      consumers (`check::check`, formatter, runtime), including caller-built
      ASTs. `ast::depth_excess_span` validates tree depth iteratively
      (limit 1024 — above every parser-legal tree, below stack-risk
      depth on 2 MiB threads) at all three entry points: checker
      rejects with `E0208`, formatter emits a comment-only marker,
      runtime traps `E0208`. Pinned by `tests/ast_guards.rs`
      (host-built 5,000-deep expr/type/pattern trees through all
      three entry points; parser-legal deep program still passes).
      Dropping a rejected ultra-deep tree can still overflow in
      `Drop` — same residual class as deep-value teardown below.
- [x] Depth-guard `Value::display`/`debug` rendering: one bounded
      traversal owns depth (512, mirroring `E0607`), ancestor-cycle
      elision, and a 10,000-node budget; past any bound a subtree
      renders as `…`. Pinned by unit tests (cyclic/deep/shallow) and
      a CLI deep-print test. Deferred from the diagnostic-catalogue
      deepening, where equality got the same treatment (`E0607` trap).
- [x] Flatten deep-value teardown: `Value`'s `Drop` impl shells out
      container contents to the iterative `teardown_owned_values`
      worklist (unique `Rc`s unwrapped shallowly, shared refs
      decremented, cycles leak bounded by the allocation budget), so
      *every* drop — scope pops, binding replacement, temporaries,
      interpreter shutdown — is flat. Pinned by unit tests (deep Rc
      chain, cyclic value) and CLI tests (100k-deep enum held in a
      binding; deep temporaries discarded via statement/scrutinee/
      container replacement).
      Caller-built AST drop remains caller-owned (documented in
      `ast::depth_excess_span`).
- [x] Split catch-all `E0606` into granular runtime codes: `E0608`
      loop-control/return escape, `E0609` `?` on a non-Result/Option,
      `E0610` match with no arm at runtime, `E0611` wrong runtime
      operand/index/iteration/comparison type, `E0612` unknown
      name/function/path/field at runtime. `E0606` remains for
      genuine internal invariants (invalid assignment target,
      non-callable expression, constructor arity). Pinned per-code
      by unit tests through `run_main` with hand-built ASTs.

## v0.3 — performance

- [x] Bytecode VM behind the same checker/policy, benchmarked
      against the interpreter numbers in `bench/README.md`; the
      interpreter remains as the reference oracle. `--engine vm`
      compiles the checked AST to bytecode (explicit frames, no
      Rust recursion for calls/loops) sharing builtin execution
      and every charge/trap shape; verified by 86 differential
      probes vs the tree walker (identical output/traps/budgets,
      only step-trap *points* may differ) plus permanent
      `vm_engine_*` tests. Release bench (2026-12-14, medians):
      sum 0.41 s → 0.29 s, fib 0.10 s → 0.08 s (VM).
- [x] Lazy `range` in `for` (no materialization): `for i in
      range(a, b)` evaluates bounds once and iterates directly
      (one tick per iteration, no allocation charge), while the
      `range()` builtin still materializes. `bench/sum` re-measured:
      0.51 s → 0.28 s release (2026-12-14).

## v0.4 — expressiveness, only with named consumers

- [x] Modules (first slice): top-level `import "path"` expanded by
      the loader — items splice at the import position into one
      merged program under the same checker/effects discipline;
      imports resolve relative to the importing file, must stay
      under the entry file's directory tree (E0319), may not cycle
      (E0317), unreadable targets are E0318, diamonds included
      once. Diagnostics are file-attributed (human render +
      `file` field in JSON) via a segment map over the virtual
      concatenated layout; spans in the merged program are
      virtual offsets (`Loaded::locate` resolves them). The
      formatter formats the entry file only.
      Namespace slice (2026-12-15): `import "path" as alias`
      loads the file under a namespace instead of splicing:
      its declarations become `alias.Name` (dotted names
      cannot collide with source identifiers), qualified
      references (`alias.fn()`, `alias.Enum.Variant`,
      `alias.Type` in type position — dotted type names now
      parse) resolve to them, and two files may declare
      same-named helpers. Implementation is a scope-aware
      loader rewrite (locals/params/binders shadow alias and
      declaration heads; spans untouched so diagnostics stay
      file-attributed); the checker/VM need no changes
      (dotted names are opaque keys), the native backend
      encodes them injectively at Rust identifier emission
      (`rust_ident`), and describe shows qualified names.
      Segment identity is (canonical path, alias): same-file
      dual aliases and plain+namespaced copies coexist as
      separate segments. Consumer: multi-file programs whose
      modules reuse common helper names (previously a
      duplicate-declaration error, E0204). Probes: colliding
      names + qualified enum/type/global/record across all
      engines, nested and diamond `as` imports, dual-alias
      and plain+namespaced coexistence, alias/parameter
      shadowing, unqualified-reference rejection (E0301),
      describe + formatter round-trip; counterfactuals
      (rewrite disabled, scope-blind rewrite) fail them.
- [x] Closures *or* documented rejection — decided 2026-12-14:
      documented rejection. Measured current behavior first:
      named-fn-as-value already rejected cleanly (E0304), but
      builtin-as-value, calling a typed value, and anonymous/nested
      `fn` syntax produced misleading or generic errors. All are
      now total, early, and explicit (E0304 with the value's type,
      E0203 naming the supported form), pinned by rejection tests;
      rationale, supported pattern (named helpers + loops, see
      `examples/wordcount.magilingua`), and the revisit trigger
      (a consumer needing library/host callbacks) are recorded in
      DESIGN.md. Implementing closures waits for that consumer —
      it needs fn types with effect sets and capture semantics
      designed against the name-based describe/hash surface.
      Closures implemented (2026-12-15), superseding the
      rejection: the named consumer is higher-order helpers
      written in Magilingua (map/fold/sort comparators/retry
      handlers as values). Lambda literals capture enclosing
      locals by value at creation (globals resolve by name at
      call time); `fn` types carry effect sets (declared, or
      the body's recorded snapshot) — literal-callee calls
      propagate exactly through the effect fixed-point,
      variable callees record their type set, declared lambda
      effects verify post-inference (E0403), and the runtime
      gate backstops the documented snapshot approximation
      for variable-mediated transitive effects. Named
      functions/builtins remain non-values (E0304); lambdas
      have no contracts. Semantics identical on all three
      engines (differential-tested), including capture
      snapshots, nested lambdas, closures in containers,
      site+value equality, and E0401 runtime denial.
      Counterfactuals: empty captures and effect-blind
      lambda types each fail the new suites.
      Native closure codegen (2026-12-15): `fn` types compile
      to per-signature dispatch enums (`Rc<MgFn_<sig>>`) over
      per-site capture structs with a generated body function
      per site (shared `gen_fn_core` with named functions);
      calls gate by the type's effect set and dispatch by
      site; equality is site+capture-values; display is the
      bare `fn` keyword through the budgeted walker. Sites
      are pre-collected before body generation so walker/eq
      arms enumerate the final registry. `fn`-typed globals
      take registered dummy-site defaults in the startup
      State literal (panic-bodied sites, unreachable before
      initializers overwrite them) — no residual boundary.
- [x] Host effects seam (filesystem slice): library hosts supply
      `Policy::host_effects` (`HostEffects` trait: `read_file` /
      `write_file`) with in-memory/audited implementations; every
      `fs` operation still passes the runtime effect gate before
      the host is consulted, and host errors surface as
      `Result.Err` values. `None` keeps the `fs_root` sandbox
      bit-for-bit. Consumer: embedded agent runtimes hosting
      Magilingua via the library API; probe: recording in-memory
      host unit tests (round-trip + denial-never-reaches-host)
      under both engines. `time`/`rand` remain core builtins
      (determinism); extending the seam is per-effect with a
      named consumer. The native engine rejects a configured
      host (`Policy::host_effects`) fail-closed E0705 — its
      generated binary cannot consult a library host, and
      silently bypassing the seam would be a security bug.
      Time/rand slice (2026-12-15): defaulted trait methods
      `clock_ms() -> Option<i64>` and `next_u64() -> Option<u64>`
      extend the seam per-effect behind the same `time`/`rand`
      gates (denial never reaches the host, pinned per effect).
      Abstention (`None`, the default) keeps the core system
      clock and seeded xorshift64* stream bit-for-bit, so
      per-seed determinism holds for filesystem-only hosts; a
      host supplying values opts the run out of per-seed
      determinism for that effect — the host's explicit choice.
      Probe: scripted fake-clock/entropy host unit tests on
      tree+VM, an abstention-equals-host-less seeded-stream
      pin, and the native E0705 guard on a time/rand-only host
      (presence-triggered, never consulted). Consumer: library
      hosts embedding Magilingua that need a virtual clock or
      an audited entropy stream (the fs slice's consumer).
  - [x] `sort` builtin (2026-12-16): `sort(xs)` returns a new
      ascending `List<T>` for T in {Int, Float, Str}; the input
      list is not mutated. Pure (no effect), charged per
      element (step tick) plus the result allocation. Float
      NaN traps E0611, matching `<`. Consumer: the pilot-soak
      agents, four of whom hand-rolled bubble/selection sorts
      after grepping to confirm no sort existed (magirunes
      `docs/magilingua-pilot-2026-12-16.md`). Probe:
      `sort_builtin_all_engines` + `sort_checker_and_nan_errors`
      in `tests/cli.rs` (tree/VM/native identical output,
      checker E0302 for unorderable element types). A
      closure-comparator `sort_by` remains a later slice if a
      consumer needs key-based ordering.
  - [x] JSON builtins (2026-12-16): a first-class `Json` dynamic
      tree type with `parse_json`/`to_json` and accessors
      (`json_type`, `json_get`, `json_index`, `json_str`,
      `json_int`, `json_float`, `json_bool`, `json_len`,
      `json_keys`). Pure (no effects); parse bounded at depth
      512 / 100,000 values with per-value step ticks; failures
      are `Result.Err` values with byte-offset messages,
      identical across engines (hand-ported parser/emitter in
      the native prelude); display renders canonical JSON under
      the usual elision budgets; equality structural; not a map
      key, not ordered, not iterable. Consumer: the pilot-soak
      json-names agent, which hand-parsed with `split` on
      `"name": "` (magirunes `docs/magilingua-pilot-2026-12-16.md`
      follow-up #1), and every agent consuming JSON tool output.
      Probe: `json_builtins_all_engines`,
      `json_parse_errors_all_engines`,
      `json_equality_and_containers`,
      `json_string_escapes_round_trip`, `json_checker_errors`
      in `tests/cli.rs`; depth-cap and escape counterfactuals
      verified failing; parse+`to_json` memory minimum measured
      identical across engines (550).
  - [x] `Json` constructors (2026-12-16): `json_null`,
      `json_from_bool/int/float/str`, `json_array`, `json_object`
      build `Json` trees without parsing. Construction enforces
      the parser's bounds: nesting deeper than 512 traps E0607
      (built trees stay drop-safe and within render/equality
      budgets), non-finite floats trap E0611. Pure, tick-charged
      per element/entry; result charged once per engine (memory
      parity measured exact: 5054 minimum on all engines for the
      pin program). Consumer: pilot round-2 csv-to-json agent,
      which hand-built its JSON output string because no builder
      existed (magirunes `docs/magilingua-pilot2-2026-12-16.md`
      follow-up #1). Probe: `json_constructors_all_engines`,
      `json_constructor_limits`, `json_constructor_checker_errors`;
      depth-check counterfactual verified failing.
  - [x] `sort_by` builtin (2026-12-16): stable sort of any
      `List<T>` by a `fn(T, T) -> Bool` comparator (lambda or
      `fn`-typed variable; named functions stay non-values,
      E0304). Checker validates comparator signature and
      propagates its effects exactly like a closure call
      (E0403 on under-declaration, E0402 in contracts); runtime
      invokes the comparator through the host — in-process on
      tree, child-VM with merged steps/alloc/output/RNG/globals
      on the VM, dispatch-enum calls with error capture on
      native. Memory parity measured exact (5680 minimum on all
      engines for the pin program); comparator traps propagate
      with identical spans. Consumer: pilot round-2
      unicode-words agent hand-rolling a composite-key
      insertion sort, and round-1's four hand-rolled sorts
      (magirunes pilot reports follow-ups #2). Probe:
      `sort_by_all_engines`, `sort_by_comparator_trap`,
      `sort_by_checker_effects_and_errors`; ordering-swap
      counterfactual verified failing.
  - [x] Native mixed-effect `fn` sigs (2026-12-16, bugfix):
      two closure sigs differing only in effects double-emitted
      `MgFn_<sig>` (rustc E0428, fail-closed E0705) and failed
      to unify for equality. `STy::Fn` no longer carries
      effects — native identity is params+ret (effects remain a
      checker-level contract; generated gating is per-body
      builtin) — so dispatch enums, walker converters, and
      size/display helpers dedup by shape. Found in the PR #73
      review (mixed-effect `sort_by` comparators expose it;
      reproduces with plain closure calls on the pre-fix base).
      Probe: `native_mixed_effect_fn_sigs` (mixed calls,
      mixed-effect comparators, display/globals/equality);
      pre-fix `native.rs` verified failing.
  - [x] Native container equality generation (2026-12-16,
      bugfix): equality of containers holding `fn` values
      matched `&*x` scrutinees (wrong level for iterator
      `&Rc<..>` places, E0308), and walker/Json element
      equality embedded `?` inside `.all()` bool closures
      (E0277) — so `[f] == [f]`, `[json] == [json]`, and
      `[recursive-enum] == [..]` all failed native compilation
      (fail-closed E0705) while tree/vm ran them. Fn arms now
      normalize with `.as_ref()` (as Enum already did) and
      List/Map arms loop instead of `.all()`, preserving
      left-to-right trap/false precedence. Found in the PR #74
      review. Probe: `native_container_equality`; pre-fix
      `native.rs` verified failing.

## v0.5 — native backend

- [x] Native backend, bounded subset: `--engine native` transpiles
      the checked program to a self-contained Rust binary (via
      `rustc`, subprocess; the library stays zero-dependency),
      covering Int/Bool/Nil, user calls, while/for-range loops,
      if/match on scalars, `print`/`str`/`assert`/`assert_eq`,
      and contracts. Everything else fails closed with E0705.
      Str slice (2026-12-14): `Str` bindings/params/returns,
      concatenation, equality/ordering, `len` (chars),
      `type_of`, and interpolation, with byte-exact charge
      parity (clone-on-read for owned generated strings).
      Float slice (2026-12-14): `Float` bindings/params/returns,
      arithmetic/comparisons (NaN ordering traps E0611),
      `float()`/`int()` conversions, format_float-exact
      rendering in `str()`/interp/`assert_eq`, float match
      patterns.
      List slice (2026-12-14): scalar-element lists
      (`List<Int>`/`List<Str>`/`List<Float>`/`List<Bool>`,
      `Rc<RefCell<Vec<_>>>` aliasing, snapshot `for`,
      index/assign, `push`/`pop` (Option of scalars with
      Some/None match), `range()` as a value, concat,
      equality, display/`type_of` — with byte-exact charge
      parity. Nested lists remain E0705.
      Map slice (2026-12-14): `Map<K, V>` with scalar
      keys/values (`Rc<RefCell<BTreeMap<MgKey, V>>>` mirroring
      aliasing and Bool<Int<Str key order), literals, index/
      assign, `get`/`has`/`set`/`keys`, `len`, display
      (`[]` when empty), `ptr_eq`-shortcut equality, plus
      `split`/`join` — with byte-exact charge parity
      (wordcount example runs natively). Map/List values and
      nested lists remain E0705.
      Record slice (2026-12-14): `type` records with scalar
      fields as generated structs behind `Rc` (structural
      shapes, `{ x: 1, y: 2 }` display, ctor charges,
      fieldwise equality with the `ptr_eq` shortcut,
      `type_of` = "Record"). Records are immutable in the
      language (no field assignment), so the struct
      representation is observationally exact. List/Map/
      nested-record fields remain E0705 at this slice;
      container fields follow below.
      Enum/Result slice (2026-12-14): enums with scalar payloads
      as generated enums behind `Rc` (`Shape.Circle(3)` display,
      `type_of` = enum name, ctor charges `16+len(ns)+len(var)
      +8*argc`, equality with the payload-`ptr_eq` shortcut so
      NaN payloads self-equal), `Result`/`Option` constructors
      (bare and qualified spellings, charge 16) with scalar or
      `Never` payload sides, `Ok`/`Err`/`Some`/`None` match
      patterns, and `?` propagation — body `?` escapes become
      the function's return value with its `ensures` still
      running; contract `?` escapes bypass the contract's
      function and are consumed at the first caller boundary.
      `?` follows the checker's Err-side compatibility (Ok
      payloads may convert; escape values are rebuilt at the
      enclosing function's return type, and `Never`-unwrapped
      values are coerced to the return Ok type; using such a
      value at a different concrete type fails closed E0705).
      A contract escape
      that would be consumed by a caller returning a different
      type (the tree walker type-puns it) fails closed E0705
      statically — the check is syntactic and conservative, so
      it may also reject dynamically safe programs — as does
      one reaching `main`'s `ensures`. Variant names are
      prefix-mangled in generated Rust (`Self`/`crate`/`move`
      variants are safe). Non-scalar enum payloads and
      non-scalar `Result` sides remain E0705.
      String-pattern slice (2026-12-14): string-literal match
      patterns at any depth (scrutinee, `Option`/`Result`/enum
      payloads) compile to synthetic bindings plus composed
      guards; user guards run after them. Nil patterns (`nil`
      on Nil scrutinees) likewise compile to the unit pattern,
      and Nil equality/`assert_eq` compile like other scalars.
      Record-container-fields slice (2026-12-14): record fields
      may be any subset type — scalar lists/maps, nested
      records, enums, `Option`/`Result` — with recursive shape
      registration, per-field-type display via the existing
      helpers, and recursive fieldwise equality mirroring
      `values_equal_at` (shared containers shortcut on
      `ptr_eq`). Ctor charges unchanged (`16+32*fields`).
      Containers *inside* containers (nested lists, records in
      lists/maps, non-scalar enum payloads) remain E0705 at
      this slice; lists of containers follow below.
      List-containers slice (2026-12-14): list elements (and
      `Option` inners) may be scalars, scalar lists/options,
      records, or enums. Display helpers for container
      elements are generated on demand per element type;
      `pop`/`get`/concat charges use generated recursive
      charged-size functions mirroring `charged_size`
      (including `Rc`-identity dedup for shared children);
      list equality is zipwise with per-element `ptr_eq`
      shortcuts; `type_of` labels recurse on first elements.
      Maps/results inside containers, triple-nested lists,
      and non-scalar enum payloads remain E0705 at this slice.
      Map-values slice (2026-12-14): map values may be scalar
      lists, records, enums, or options (incl. pop results;
      `Option` inners now recurse through the same element
      predicate, admitting `Option<Record>` signatures).
      Display helpers for container values are generated on
      demand; map equality is entrywise zipwise with
      per-value `ptr_eq` shortcuts. Maps inside containers
      and non-scalar keys remain E0705 at this slice.
      Nested-maps slice (2026-12-14): maps nest as list
      elements, map values, and `Option` inners (scalar keys
      only); list contents extend to records/enums/maps of
      admitted types, keeping list-nesting depth bounded at
      2. All display/size/equality machinery is recursive,
      so admission is predicate-only. Triple-nested lists
      remain E0705.
      Result-containers slice (2026-12-14): `Result` sides may
      be any nested_elem_ok type (scalar lists/maps, records,
      enums, options) or `Never`; display helpers for
      container sides generate on demand, and equality
      recurses per payload (shared NaN payloads self-equal).
      `Result` values inside lists/maps remain E0705 at this
      slice. Mixing a variable that carries an inferred
      Never-sided literal type with concrete-sided counterparts
      at Eq/`assert_eq`/`if`/match sites first failed closed
      E0705 (guidance cannot retype already-bound values);
      widening conversions (below) now handle them.
      Result-contents slice (2026-12-14): `Result` values nest
      as list elements, map values, record fields, and
      `Option`/nested-`Result` sides via the same predicate
      recursion. Deep list sides remain E0705.
      Enum-payloads slice (2026-12-14): enum payloads may be
      any nested_elem_ok type (lists/maps/records/enums/
      options/results); display rendering recurses via the
      on-demand helpers, equality recurses per payload with
      `ptr_eq` shortcuts, and charged sizes recurse with
      payload dedup. Deep-list payloads remain E0705 at this
      slice.
      Deep-lists slice (2026-12-14): list nesting is fully
      recursive and `[None]` singleton literals are admitted,
      bounded by a container depth cap of 16 (rustc's
      drop-check overflows E0320 on generated type nesting
      around depth 31–33; deeper types fail closed E0705).
      The parser's own depth limit (100) keeps host recursion
      over admitted types terminating.
      Depth-cap raise (2026-12-15): the cap is now 100 (the
      parser bound). Probes measured the ceiling precisely:
      the current representation compiles to depth 32 and
      overflows at 34; boxed-element and boxed-alias
      representations are worse (overflow at 28); the
      generated crate's `#![recursion_limit = "1024"]`
      attribute lifts compilation to depth 100+ (depth 200
      needs 4096). Beyond the parser bound, programs fail
      cleanly (E0208) and host-built deep types fail closed
      E0705 at the cap — never a rustc dump. Pinned by
      depth-64 native success (counterfactual: removing the
      attribute restores the E0320 dump and fails the test)
      and depth-150 clean-failure tests. Cost note (review
      finding): rustc compile time on deep *literal* programs
      grows superlinearly with nesting depth (~12 s at depth
      64 with equality, ~54 s at depth 90, vs ~0.4 s at
      depth 16; signature-only deep types stay ~0.6 s). The
      parser bound caps the worst case and compilation
      always terminates; programs nesting beyond ~64 deep
      literals pay minutes-scale one-shot native compile
      time as the accepted trade-off.
      Float-keys slice (2026-12-14): `Map<Float, …>` types are
      admitted (empty maps from signatures run; every key
      operation traps E0312 at runtime after the key charge,
      exactly like tree — generated `MgKey::F` carries float
      bits no entry can ever use).
      Widening slice (2026-12-14): variable-carried
      Never-sided values widen by generated conversion
      functions at read-only Eq/`assert_eq` sites and at
      value-escaping sites (`if`/match/list/map literals)
      only when the conversion rebuilds no List/Map Rc
      (Result/Option-level differences with preserved
      payloads); List/Map-level widening at escaping sites
      severs aliasing and fails closed E0705 instead.
      Identity-preserving for unchanged subtrees, so
      shared-payload equalities keep their `ptr_eq`
      shortcuts. Ununifiable mixes still fail closed E0705.
      Fs slice (2026-12-14): `read_file`/`write_file` run in
      the generated binary via a port of the tree walker's
      dirfd-anchored sandbox (same E0703 escapes, io-error
      `Err` strings, parent creation, and charges). A
      configured library host still rejects fail-closed
      (previous slice) — the binary cannot consult it. The
      remaining pure builtins (`trim`, `contains`, `starts_/
      ends_with`, `chars`, `parse_int`/`parse_float`, `abs`,
      `min`/`max`, `panic`) and the deterministic core
      (`clock_ms`, seeded `rand_int` xorshift64*) are also
      implemented, completing the builtin surface on all
      three engines (gate smoke runs every example on
      tree/vm/native).
      Recursive-enum slice (2026-12-15): self- and
      mutually-recursive enum types (directly or through
      containers/records) run natively. Types on or reaching a
      payload cycle route charged-size, display, and equality
      through generated iterative walkers over a node universe
      (`MgNode`), mirroring the tree walker's traversals
      exactly: Rc-identity dedup for sizes (byte-exact charge
      boundary pinned vs tree), depth-512/node-10,000/ancestor
      elision for display, and left-to-right depth-first
      equality with ptr_eq shortcuts and the E0607 trap past
      depth 512 (identical code/message/span), including
      trap-vs-false precedence for maps. Host codegen
      recursion over payload types is visited-set guarded
      (`need_size`, `need_widening`, `default_expr`). The
      generated binary runs its program on a 512 MiB-stack
      worker thread so dropping value chains deeper than a
      default stack survives (900k-deep build/drop pinned;
      8 MiB counterfactual dies by signal).
      Display-budget unification (2026-12-15): every
      container type now displays through `mgh_disp_walk`
      via per-type wrappers (`mgh_dispw_*`, registered at
      the `str_helper_for` funnel), so render budgets are
      engine-identical for non-recursive values too — a
      20,000-reference shared DAG and a 20,000-element
      scalar list render byte-identically (elision at
      10,000 nodes) on tree/vm/native, and empty
      float-keyed maps display `[]` natively (previously
      no helper existed). Legacy display helpers remain
      generated but unreachable through the funnel.
      Consumer:
      recursive-data programs (see `examples/exprtree.magilingua`,
      gate-smoked on all engines); probes: exact-output
      shape matrix (self/mutual/container/record/map),
      600-deep elision byte-equality, 100k/900k build-pop-drop,
      E0607 and false-before-trap precedence, cyclic-value
      elision, assert_eq message identity.
      Budgets are baked into the generated code (checked
      arithmetic, step ticks per op/call/loop-head, call-depth
      counter, io gate); trap codes/messages/spans match the
      tree walker (step-trap points are the documented
      divergence class, as for the VM). Bench (2026-12-14):
      compiled-binary execution is ~0.003 s (sum) / ~0.004 s
      (fib) vs VM 0.22 s / 0.08 s; one-shot totals include
      ~0.18 s of rustc time. Differential probes vs tree/VM
      plus `native_engine_*` tests and a differential fuzz
      harness (`differential_engines_agree`). The subset is
      complete for the current grammar modulo the documented
      boundaries above (container depth beyond the parser
      bound, variable-carried widening that would rebuild
      List/Map containers at escaping sites, configured
      library hosts);
      each expansion slice above landed with its own runtime
      value model in generated code.

## Standing rules

- First-class principles govern all work (see `docs/DESIGN.md`):
  separation of concerns, single source of truth, DRY-as-knowledge,
  explicit over implicit, fail closed / least privilege, verifiability
  over assertion, reversibility, bounded by default, determinism,
  provenance/locality. Violations require an explicit, evidence-backed
  exception in the PR.
- No backwards-compatibility shims before 1.0.0: one current path,
  callers migrated directly.
- Every new diagnostic code ships with `magilingua explain` text and an
  end-to-end CLI test, including a counterfactual (break it, watch the
  test fail) where the property is a safety guarantee.
- Every new builtin ships an effect classification and a policy test.
