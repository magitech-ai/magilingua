# Magilingua design decisions

Each decision below was made for the primary programmer — an AI agent with
tools — and checked against the human-programmer alternative.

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
- **No first-class functions (v0.1).** Functions are top-level names,
  called directly. This keeps the call graph — and therefore effect
  inference — trivially auditable. Closures are a roadmap question, not
  an assumption.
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
- **Tree-walking interpreter (v0.1).** Correctness and auditability
  first; fib(25) in 0.09 s release shows it is not a toy, but native
  speed claims wait for a bytecode/native backend (roadmap).
- **Not built on Animas.** See the README's "Relationship to Animas":
  the trusted base must stay small, and a Python async kernel is the
  wrong shape for a sandboxed language runtime. The future seam is
  host-provided effects, not code sharing.
- **Formatter preserves comments** but may move trailing same-line
  comments to their own line above the next item (v0.1 limitation).
  No comment is ever dropped.

## Deliberate non-goals (v0.1)

Generics beyond the built-in containers, methods, closures, modules,
classes, exceptions (traps + `Result` instead), concurrency, FFI.
Each needs a named consumer and a probe before it earns its place —
the same "no dead code" discipline the workspace applies to libraries.
