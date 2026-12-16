# Magilingua design decisions

Each decision below was made for the primary programmer — an AI agent with
tools — and checked against the human-programmer alternative.

## First-class principles

These govern every layer of the ecosystem, not just this repo. A change
that violates one must argue its exception explicitly, in the PR, with
evidence — silence is not an exception.

- **Separation of concerns.** Partition by reason to change, with
  explicit boundaries between parts: checker vs. runtime policy,
  language vs. host kernel, constitution (policy/contracts) vs. code.
  Boundaries are interfaces an agent can read (`describe`, declared
  effects), not conventions in someone's head.
- **Single source of truth.** Every fact has exactly one authoritative
  home — the diagnostic catalogue, the effect list, the interface hash
  inputs — and everything else *references* it. Derived copies drift;
  references cannot. The checker and interpreter read each builtin’s
  capability requirement from the catalogue in `src/builtins.rs`.
  The `Effect` type carries that capability through inference and policy.
- **Don't repeat yourself — knowledge, not keystrokes.** Restating the
  same *decision* in two places is the defect; coincidentally similar
  code is not. DRY is constrained by the no-dead-code law: an
  abstraction earns its existence only with a named consumer and an
  executable probe. Until then, explicit repetition beats a speculative
  abstraction (rule of three).
- **Explicit over implicit.** No implicit conversions, no ambient
  authority, no magic defaults that change behaviour. If a program
  needs a power, it declares it; if a reader needs to know a fact, it
  is written down where the decision is made.
- **Fail closed, least privilege.** Deny by default; grant the minimum
  effect, path, and budget a program demonstrably needs. Uncertainty
  resolves to refusal with a named diagnostic, never to silent
  permission.
- **Verifiability over assertion.** Claims carry evidence: counterfactual
  tests for safety properties, hashes for interfaces, spans for errors.
  "Trust me" is not a test result — break the guard and watch the test
  fail, or the claim doesn't ship.
- **Reversibility.** Changes — code, effects, configuration — should
  unwind cleanly: LIFO cleanup (Animas effects), rollback-able merges,
  no one-way doors without an explicit decision record.
- **Bounded by default.** Steps, depth, memory, time: every loop this
  ecosystem runs unattended has a budget and a named trap when the
  budget is spent. Unbounded is a bug report, not a feature.
- **Determinism where it counts.** Same source + policy + seed ⇒ same
  output, diagnostics, formatting, and hashes. Nondeterminism is
  isolated behind a declared effect (`time`, `rand`) so replay is
  always possible.
- **Provenance and locality.** Decisions stay attached to their
  evidence: spans on diagnostics, hashes on interfaces, attribution on
  commits, sources cited at their authority. An agent (or human) should
  never have to excavate to learn *why* something is true.

The first three are the load-bearing trio: separation gives parts
boundaries, single-source gives facts one home, and DRY keeps decisions
from being restated — together they are what make an agent-authored
codebase *navigable* by the next agent instead of a pile of plausible
fragments. The rest are the ecosystem's safety posture stated as
principles rather than patches.

## The reader is an agent

- **Diagnostics are the API.** Stable codes, byte spans, human rendering
  *and* JSON, plus a suggested fix on most errors. An agent fixes errors
  it can locate and classify; prose-only compiler output wastes turns.
- **`magilingua describe` + `interface_hash`.** Agents plan against the
  semantic interface, not by re-reading files. The hash gives drift
  detection for free: regenerate, compare, re-plan only on change.
- **`magilingua explain`.** Error semantics are offline and deterministic, so
  an agent never has to guess a code or fetch docs mid-task.
- **Deterministic everything.** Same source + policy + seed ⇒ same
  output, same diagnostics, same formatting. `fmt` is idempotent by
  construction and tested that way.

## Language choices

- **Static types, inference where unambiguous.** Parameters and returns
  are declared (agents plan signatures first); locals are inferred.
  Empty collections (`[]`, `[:]`, `Option.None`) need an annotation
  (`E0311`) rather than a guess.
- **No null.** `Option<T>` everywhere a value can be absent; indexing a
  map with a missing key traps, `get` returns `Option`.
- **No tuples.** Records (`type P = { x: Int, y: Int }`) name their
  fields; destructuring a tuple by position is exactly the kind of
  implicit coupling agents misread. (FizzBuzz via nested match on a
  computed label is the canonical workaround, see the example.)
- **Closures admitted, named functions still not values
  (supersedes the 2026-12-14 rejection).** The revisit trigger
  named in that decision — a consumer needing callbacks — is
  now the design center: higher-order helpers (`map_int`,
  `fold`, sort comparators, retry handlers) written in
  Magilingua itself. Lambda literals `fn(x: Int) -> Int { ... }`
  capture enclosing locals by value at creation (globals
  resolve by name at call time) and carry an `fn` type whose
  effect set travels with the type: declared when written,
  otherwise the body's recorded snapshot; calls through
  literal callees propagate exactly through the call graph,
  calls through variables record the type's set, and declared
  lambda effects verify post-inference (E0403) — with the
  runtime effect gate remaining the enforcement authority
  (the documented snapshot approximation for
  variable-mediated transitive effects is backstopped there).
  Named top-level functions and builtins are still not values
  (E0304), calling a non-`fn` value stays E0304, nested named
  `fn` declarations stay E0202, and lambdas carry no
  contracts. The native backend represents closures as
  per-signature dispatch enums over per-site capture structs
  with generated body functions per site (effects gated at
  call sites from the `fn` type); `fn`-typed globals take
  registered dummy-site defaults in the startup State
  literal (panic-bodied, unreachable before initializers
  overwrite them).
- **JSON is a dynamic type, not a library convention (2026-12-16).**
  Agent workloads consume JSON (tool outputs, files, APIs), and
  the pilot showed agents hand-parsing it with `split` — correct
  on the fixture, fragile everywhere else. `Json` is therefore a
  first-class immutable tree type (`parse_json`/`to_json` plus
  `json_*` accessors), not mapped onto `Map<Str, T>`/`List<T>`
  (whose homogeneous element types cannot represent a JSON
  document). It is deliberately inert as a value: not a map key
  (E0312 at insertion), not ordered (equality only, structural),
  not iterable — extraction goes through the typed accessors,
  which return `Option` on kind mismatch instead of trapping.
  Parsing is bounded (depth 512, 100,000 values, one step tick
  per value) and failures are `Result.Err` values with byte
  offsets, identical on all three engines; numbers keep their
  lexeme kind (in-range integers `Int`, everything else finite
  `Float`). No new effects: the builtins are pure. Builders
  (`json_null`, `json_from_*`, `json_array`, `json_object`) make
  trees without a parse round-trip; construction enforces the
  same depth bound (E0607) and float finiteness (E0611) so built
  values are exactly the values the parser could produce.
- **Newlines terminate statements.** One statement per line, no
  semicolons, no ASI. The formatter owns layout; indentation is 4 spaces.
- **Effects are four nouns.** `io`, `fs`, `time`, `rand`. Declared lists
  are *verified*, not trusted: inference must match declaration
  (`E0403`), and unused declarations warn (`W0401`).
- **Contracts are code, not comments.** `requires`/`ensures` run on
  every call and must be pure. They document invariants in the one form
  that cannot lie.
- **Checked arithmetic everywhere.** Overflow is a trap with a help
  string, never a wrap. No implicit numeric conversion anywhere.
- **Map literals in brackets.** `["a": 1]` and `[:]` — chosen over
  braces because bare `{...}` already means a block, and over a
  constructor because an empty map must carry its element types via
  annotation, exactly like `[]`.
- **Reference semantics for containers.** Lists/maps/records alias on
  assignment (Python-like); rebinding a variable never mutates another
  variable's scalar. Mutation goes through `let mut` bindings, enforced
  by the checker (`E0307`) for `push`/`pop`/`set` as well as assignment.
- **`Never` for diverging expressions.** `return`/`panic`/`break` type
  as `Never`, assignable anywhere — control flow stays readable without
  termination proofs (Magilingua does not claim totality; the step budget
  bounds non-termination instead).

## Implementation choices

- **Zero dependencies.** Hand-written lexer/parser/checker/interpreter
  in Rust, `std` only. The supply chain of a tool that executes
  agent-generated code should be empty.
- **Three engines, one semantics.** The tree-walking interpreter is
  the reference oracle (correctness and auditability first); the
  bytecode VM and the native AOT backend (`--engine native`, a
  bounded fail-closed subset transpiling to self-contained Rust
  via a `rustc` subprocess) must match it observably — identical
  traps/messages/charges except documented step-trap points —
  enforced by differential tests and a differential fuzz harness.
  The native backend's subset boundaries (deep
  container nesting, a configured library host) are enumerated in
  `docs/ROADMAP.md` v0.5 and `docs/SECURITY.md`.
- **Not built on Animas.** See the README's "Relationship to Animas":
  the trusted base must stay small, and a Python async kernel is the
  wrong shape for a sandboxed language runtime. The future seam is
  host-provided effects, not code sharing.
- **Formatter preserves comments** in place: own-line comments
  keep their line at the following item/statement's indentation,
  and trailing comments stay trailing their statement or item
  (the lexer annotates line position; the formatter threads a
  comment cursor through items and blocks). Comments in
  unmodeled positions — inside expressions, match arms, enum
  declarations, on a signature line — relocate to the following
  statement/block/item boundary. No comment is ever dropped,
  and formatting stays idempotent.

## Deliberate non-goals (v0.1)

Generics beyond the built-in containers, methods, classes,
exceptions (traps + `Result` instead), concurrency, FFI.
(Modules landed in v0.4; closures landed on tree/VM — see above.)
Each needs a named consumer and a probe before it earns its place —
the same "no dead code" discipline the workspace applies to libraries.
