<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/magitech-ai/.github/main/brand/collateral/readme-banner-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/magitech-ai/.github/main/brand/collateral/readme-banner-light.svg">
    <img alt="Magitech" src="https://raw.githubusercontent.com/magitech-ai/.github/main/brand/collateral/readme-banner-light.svg" width="100%">
  </picture>
</p>

# Magilingua

A programming language designed from the ground up for AI agents: written by
an agent, read by agents, and executed under a safety policy an agent must
respect. Humans are welcome — the source is small enough to read in an
afternoon — but every design decision optimizes for the reader that actually
writes most code today: a model with tools.

Magilingua aims for the speed and safety guarantees of Rust with the readability
of Python, rebuilt around three ideas no human-first language needed:

1. **Safety is semantics, not convention.** Checked arithmetic, no null, no
   undefined behaviour, exhaustive `match`, immutable-by-default bindings.
2. **Security is a capability policy.** Programs declare the effects they
   perform (`effects(fs)`); the runtime denies anything the policy does not
   grant and confines the filesystem to a root directory. Generated code
   cannot silently acquire new powers.
3. **The compiler talks to agents.** Every diagnostic is a stable code
   (`E0401`) with an exact byte span and a fix suggestion, available as
   JSON. `magilingua describe` emits the program's semantic interface — types,
   effects, contracts, docs — plus a hash that changes iff the interface
   changes. `magilingua explain E0401` explains any code without a network.

## Why Magilingua exists: the self-governing software ecosystem

Nobody writes most production code by hand anymore — agents do. Yet every
language agents write in was designed for human hands: memory-unsafe
defaults, ambient authority, prose compilers, and safety enforced by
convention and code review. Magilingua exists to close that gap at the deepest
level: the medium itself.

The overarching goal it serves is a **self-governing software ecosystem** —
software written, run, verified, and evolved entirely by AI agents, inside
a constitution of capabilities and contracts that makes whole classes of
failure impossible. Humans move up permanently: from writing code to
writing the *laws* code must obey — effect policies, contracts, invariants
— while agents generate and evolve everything inside those laws.

That goal demands four things that have never existed, and Magilingua is the
wedge for the first of them:

1. **Code safer than human code has ever been** — not fewer bugs, but
   bug *classes* made unrepresentable: no memory corruption, no
   unauthorized capability, no silent overflow. Safety lives in the
   semantics and is re-checked at runtime, so carelessness by the author
   (human or model) cannot become someone else's incident.
2. **Radical auditability.** No human can read a million lines of
   agent-written code, but a human *can* read a constitution: declared
   effects, contracts, interface hashes. Trust shifts from "I reviewed
   this code" to "this system is incapable of doing X — here is the
   machine-checkable evidence."
3. **Reversible evolution.** Agents may change software — even their own
   toolchain — under gates: contracts checked before and after, effects
   that unwind, every change attributable and rollback-able.
4. **Meta-circularity.** The endgame proof: Magilingua's compiler written in
   Magilingua, verified by this toolchain, running as components in a kernel
   designed for reversible effects (see "Relationship to Animas" below).
   When the tools that built the system are products of the system, the
   loop is closed.

Winning looks like this: a production system written entirely by agents —
including improvements to its own toolchain — running unattended for a
year, read line-by-line by no human, with a complete safety case a human
can verify in an afternoon. Magilingua v0.3.0 proves the first claim on that
list at interpreter scale; the rest is the roadmap, stated plainly so
every future step can be judged against it.

<!-- annotation: example output below is produced by `magilingua run examples/hello.magilingua` -->

```magilingua
## Greets the world, the agent-native way.
fn greet(name: Str) -> Str {
    f"Hello, {name}!"
}

fn main() effects(io) {
    print(greet("world"))
}
```

## Status

`0.3.0` — three engines over one front end (lexer, parser, checker,
formatter): the tree-walking interpreter (reference semantics), a
bytecode VM (`--engine vm`), and a native AOT backend
(`--engine native`, bounded subset, fail-closed E0705 outside it).
Zero third-party dependencies: the toolchain that runs
agent-generated code carries no supply chain of its own. (The
native engine additionally requires `rustc` on PATH at run time to
compile generated code; the library itself stays dependency-free.)

## Install

```sh
git clone https://github.com/magitech-ai/magilingua.git
cd magilingua
cargo build --release
./target/release/magilingua --version
```

Requires Rust 1.100+ (edition 2024) to build; running `.magilingua` programs needs
nothing else (the native engine needs `rustc` on PATH at run time).

## Quickstart

```sh
magilingua run    examples/hello.magilingua
magilingua run    examples/fizzbuzz.magilingua
magilingua test   examples/contracts.magilingua
magilingua run    examples/effects.magilingua --allow io,fs --fs-root examples
magilingua check  examples/hello.magilingua --json
magilingua describe examples/fizzbuzz.magilingua --json
```

## The agent protocol

Commands: `run`, `check`, `test`, `describe`, `explain`, `fmt`.

- `--json` makes every inspecting command emit exactly one JSON object on
  stdout. Diagnostics travel in-band; program output travels in the
  `output` field, so `print` can never corrupt the protocol.
- Exit codes: `0` success, `1` diagnostics/trap/test failure,
  `2` usage or I/O error.
- `describe` is the contract an agent programs against: function
  signatures, inferred effects, enum shapes, test names, and an
  `interface_hash` (FNV-1a over the canonical interface JSON) that is
  stable across comment/formatting edits and changes on any signature
  change. Drift detection is a hash comparison.
- `explain <CODE>` documents every diagnostic code, offline.

## Safety & security model

| Property | Where it is enforced |
| --- | --- |
| Integer overflow traps (never wraps) | Runtime, checked arithmetic (`E0601`) |
| Division by zero traps | Runtime (`E0602`) |
| No null; `Option` is explicit | Types + exhaustiveness (`E0306`) |
| Effects must be granted by policy | Static inference + runtime gate (`E0401`) |
| Declared `effects(...)` must cover reality | Checker (`E0403`, warning `W0401`) |
| Filesystem confined to `--fs-root` | Dirfd-anchored opens on Linux (any symlink component denied); canonicalize-then-open elsewhere (`E0703`) |
| Contracts run on every call | `requires`/`ensures` (`E0501`/`E0502`), purity checked (`E0402`) |
| Infinite loops/recursion/allocation bounded | Step budget + call depth + allocation budget (`E0701`/`E0702`/`E0704`) |
| Deterministic `rand_int` per `--seed` | Runtime PRNG (xorshift64*) |
| Mutation requires `let mut` | Checker (`E0307`) |

Effects are exactly four: `io` (print), `fs` (read/write file), `time`
(`clock_ms`), `rand` (`rand_int`). Defaults: `run` grants `io` only;
`test` grants all four but with `--fs-root` defaulting to the test file's
directory. See [docs/SECURITY.md](docs/SECURITY.md) for the threat model
and residual risks.

## Language tour

```magilingua
## Enums + exhaustive match, records via type alias, contracts, effects.
type Account = { balance: Int }

enum Shape { Circle(Float), Rect(Float, Float), Dot }

fn transfer(from: Account, amount: Int) -> Account
    requires(amount > 0)
    ensures(result.balance == from.balance - amount)
{
    Account(balance: from.balance - amount)
}
```

Types: `Int` (i64, checked), `Float` (f64), `Bool`, `Str`, `Nil`,
`List<T>`, `Map<K, V>` (keys: `Int`/`Bool`/`Str`, deterministically
ordered), `Option<T>`, `Result<T, E>`, records `{ x: Int }`, and enums.
No implicit conversions (`float(x)`/`int(x)` are explicit), no tuples
(use a record), no first-class functions or closures (call named top-level
functions directly — see "No first-class functions" in docs/DESIGN.md).

Statements end at newlines (no semicolons, no ASI surprises). Blocks are
expressions; `if` without `else` yields `Nil`. `?` propagates
`Result`/`Option` like Rust. Map literals use brackets: `["a": 1]`, empty
map `[:]`. String interpolation: `f"hi {name}"` with `{{`/`}}` escapes.

Built-ins: `print`, `str`, `type_of`, `len`, `push`, `pop`, `get`, `set`,
`keys`, `has`, `join`, `split`, `trim`, `contains`, `starts_with`,
`ends_with`, `chars`, `parse_int`, `parse_float`, `abs`, `min`, `max`,
`range`, `sort`, `sort_by`, `assert`, `assert_eq`, `panic`, `float`, `int`, `clock_ms`,
`rand_int`, `read_file`, `write_file`, `parse_json`, `to_json`,
`json_type`, `json_get`, `json_index`, `json_str`, `json_int`,
`json_float`, `json_bool`, `json_len`, `json_keys`, `json_null`,
`json_from_bool`, `json_from_int`, `json_from_float`, `json_from_str`,
`json_array`, `json_object`. Signatures and semantics:
[docs/builtins.md](docs/builtins.md).

## Performance (honest numbers)

Release build, measured 2026-12-14 (medians): fib(25) ≈ 0.14 s on the
tree walker, ≈ 0.12 s on the VM; a 1e6-iteration lazy-range loop ≈
0.29 s / 0.22 s. The native backend's compiled binary runs these in
milliseconds; one-shot native runs are dominated by its ~0.4 s
`rustc` compile. See [bench/README.md](bench/README.md) for the
methodology and caveats.

## Relationship to Animas

Magilingua is deliberately **not** built inside
[animas](https://github.com/magitech-ai/animas). Animas is a Python async
micro-kernel for composable host services; Magilingua is a standalone,
zero-dependency, sandboxed language toolchain. Coupling the compiler to a
Python runtime would compromise the security story (the trusted base must
stay small and auditable) and the distribution story (one static binary).

The honest seam exists today at the CLI boundary: [magirunes](https://github.com/magitech-ai/magirunes)
ships `magilingua_check` (bounded source checking, never executes) and —
on its main branch, pending the next release — `magilingua_run` (bounded
execution: fixed `io`+`fs` effects confined to a temporary workspace,
`time`/`rand` denied, pinned step/depth/memory budgets, five-second
deadline) as Animas components for Magimoire agents, with a live consumer
probe in Magimoire. The library-level seam
(`Policy::host_effects`) remains the deeper integration for embedders that
link the crate directly; neither integration changes the language, its
effect discipline, or this binary's zero dependencies.

## Documentation

- [docs/DESIGN.md](docs/DESIGN.md) — design decisions and trade-offs.
- [docs/SECURITY.md](docs/SECURITY.md) — threat model and guarantees.
- [docs/ROADMAP.md](docs/ROADMAP.md) — what v0.2+ should prove next.
- `magilingua explain <CODE>` — every diagnostic code, offline.

## Development

```sh
scripts/gate.sh   # rustfmt, clippy -D warnings, cargo test, magilingua fmt smoke
```

The gate is the same one CI runs. `cargo test` drives the real binary
end-to-end (27 integration tests), including counterfactual checks: e.g.
the symlink-escape test fails if the sandbox check is disabled.

## License

MIT — see [LICENSE](LICENSE).
