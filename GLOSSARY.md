# Magilingua

Glossary for the Magilingua language and toolchain: the terms agents and
humans use consistently when writing, checking, and auditing programs.
Definitions here are the single source of truth; `README.md`,
`docs/DESIGN.md`, and `docs/SECURITY.md` explain and apply them.

## Language

### Effect

One of exactly four capabilities a program can perform: `io` (`print`),
`fs` (`read_file`/`write_file`), `time` (`clock_ms`), `rand`
(`rand_int`). Effects are inferred transitively by the checker,
optionally declared with `effects(...)`, verified against inference
(`E0403`), and re-gated at runtime against the run policy (`E0401`).
_Avoid_: side effect (when naming the capability), permission.

**Capability policy**:
The host-granted set of effects for one run (`--allow`; `run` grants
`io` only, `test` grants all four), plus the filesystem root and the
step/depth budgets. Deny by default; a program cannot widen its own
policy.
_Avoid_: sandbox flag, permissions file.

**Contract**:
A `requires` precondition (checked before the body) or `ensures`
postcondition (checked after, with `result` bound to the return
value). Contracts execute on every call (`E0501`/`E0502`) and must be
pure (`E0402`).
_Avoid_: comment invariant, assertion (assertions are `assert`).

**Trap**:
A runtime failure with a stable code (`E05xx` contracts/asserts,
`E06xx` arithmetic/bounds/panic, `E07xx` budgets/sandbox), surfaced
exactly like a diagnostic. Traps replace exceptions and undefined
behaviour.
_Avoid_: exception, crash (a trap is controlled; a crash is a bug).

**Never**:
The type of a diverging expression (`return`, `panic`, `break`,
`continue`). `Never` is assignable to every type.
_Avoid_: void, bottom (in prose), `!`.

**Startup constant**:
A top-level `let` evaluated once before `main`. Constants may use
literals, constructors, and pure built-ins only — no calls, no
effects; they are immutable.
_Avoid_: global variable, static.

## Toolchain

**Diagnostic code**:
A stable identifier (`E0302`, `W0401`) for every error, warning, and
trap, with an exact byte span, a fix suggestion where one exists, and
offline semantics via `magilingua explain <CODE>`. Codes are defined
exactly once, as constants beside the explanation table in
`src/diag.rs`; emission sites reference the constants, so the emitted
set and the explained set are the same set by construction.
_Avoid_: error number (codes are namespaced, not sequential).

**Interface hash**:
`describe`'s FNV-1a hash over the canonical semantic-interface JSON
(functions, effects, enums, globals, aliases, tests). Stable across
comment/formatting edits; changes iff the interface changes. Drift
detection is a hash comparison.
_Avoid_: checksum (of source), fingerprint (unless qualified).

**Step budget**:
The deterministic bound on interpreter work per run (`--max-steps`,
default 5,000,000 ticks), trapping with `E0701` when spent. The
**call-depth cap** (`--max-depth`, default 256) bounds recursion the
same way (`E0702`), and the **allocation budget** (`--max-memory`,
default 268,435,456 cumulative charged bytes for strings and
containers) bounds allocation (`E0704`).
_Avoid_: timeout (wall-clock limits are a host concern, not the budget).
