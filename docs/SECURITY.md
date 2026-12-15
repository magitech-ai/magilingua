# Magilingua security model

## Threat model

Magilingua's primary adversary is *untrusted code*: programs written by an AI
agent (possibly prompt-injected, possibly just wrong) that a host wants to
run without handing over the machine. The secondary adversary is a buggy
program: overflow, runaway loops, and missing-key crashes must trap
cleanly, never corrupt state.

Out of scope: a malicious *host* (the policy is set by the host, so a
hostile host already owns the machine), side channels (timing, cache),
and protecting secrets the operator deliberately placed inside
`--fs-root`.

## Guarantees

1. **Memory safety by construction.** The interpreter is written in safe
   Rust; Magilingua values cannot forge references, and container aliasing is
   reference semantics over owned `Rc` values — no use-after-free is
   expressible.
2. **Arithmetic safety.** All `Int` arithmetic is checked (`E0601`);
   division/remainder by zero trap (`E0602`); `int(float)` range-checks;
   list indexing bounds-checks (`E0603`); map indexing traps on missing
   keys (`E0604`); equality on excessively deep values traps
   (`E0607`) instead of answering. Nothing wraps, saturates silently,
   or reads out of bounds.
3. **Capability policy.** The only effects are `io`, `fs`, `time`, `rand`.
   The checker infers them transitively through the call graph; declared
   `effects(...)` lists are verified against inference (`E0403`).
   Closure (`fn`-typed) values carry their effect sets in their type:
   assigning an impure lambda where a pure `fn` type is expected is a
   type error, and calls through `fn` values add the type's set to the
   caller's inference (declared lambda effects verify post-inference;
   variable-mediated transitive effects use the type's recorded set —
   the runtime gate below remains authoritative regardless).
   Independently, the runtime re-checks every effectful builtin against
   the run policy (`E0401`) — a checker bypass still cannot print, read,
   or sample randomness without a grant, including through closures.
4. **Filesystem sandbox.** Every `fs` path is lexically normalized and
   must stay under `--fs-root`. On Linux, opens are race-free: the path
   is walked component by component anchored to already-open directory
   fds with `O_NOFOLLOW` on every component, so a symlink swapped in at
   any depth — final component, intermediate directory, or dangling
   target of a write — fails closed as `E0703` instead of redirecting
   access. On Linux, any symlink component is denied, even one
   pointing back inside the root. Writes create parent directories
   only inside the root, anchored the same way. Other platforms keep
   a canonicalize-then-open check that still follows symlinks landing
   inside the root (see Residual risks).
   Loader-time `import "..."` directives are confined at load
   time: paths resolve relative to the importing file and must
   stay under the entry file's directory tree, checked both
   lexically and on the canonical path (absolute paths, `..`
   escapes, and symlinks landing outside the tree are E0319;
   cycles are E0317). This is a canonicalize-then-read check by
   trusted host-side loader code, not the dirfd-anchored
   mechanism above: a hostile actor able to swap files inside
   the entry tree between check and read races the loader, but
   the loader only ever reads the program sources the host
   pointed it at. Imports never widen a program's effect
   surface beyond what the checker infers from the merged
   program. Library hosts may substitute
   their own filesystem via `Policy::host_effects` (the host effects
   seam): the `fs` effect gate still fires before the host is
   consulted, and host errors surface as `Result.Err` values like
   sandbox I/O errors, but path confinement then becomes the host
   implementation's responsibility — hosts are trusted code. The
   seam extends per-effect to `time` and `rand`: a host may
   supply a clock (`clock_ms`) and/or an entropy stream
   (`next_u64`) behind the same gates — denial never reaches the
   host. Abstaining (the default) keeps the core system clock
   and the seeded PRNG stream, so per-seed determinism holds;
   a host that supplies values opts the run out of per-seed
   determinism for that effect, which is the host's explicit
   choice, never the program's. The
   native engine cannot consult a library host (its generated
   binary performs its own sandboxed fs), so combining `--engine
   native` with `Policy::host_effects` fails closed E0705 rather
   than silently bypassing the seam.
5. **Resource bounds.** A step budget (`E0701`, default 5,000,000 ticks),
   call-depth cap (`E0702`, default 256), and cumulative allocation
   budget (`E0704`, default 268,435,456 charged bytes for strings and
   containers; `--max-memory`) bound CPU, stack, and allocation for
   any single run. The `range(a, b)` builtin ticks and charges per
   element while materializing its list; `for` over `range(...)`
   iterates lazily (one tick per iteration, nothing materialized
   or charged beyond scalar temporaries). Both engines (tree
   walker, `--engine vm`) enforce the same budgets and charges;
   only step-trap *points* differ (per-evaluation vs
   per-instruction ticks).
   The native backend (`--engine native`) compiles the *checked*
   program to a Rust binary via the host `rustc` and executes it
   as a subprocess. Only the documented subset compiles
   (Int/Bool/Nil/Str/Float/lists of scalars, nested lists (container depth ≤ 100, the parser bound; the generated crate pins `recursion_limit` so rustc's drop-check accepts the deep types), records, enums and maps, maps incl. container/nested values, records incl. container fields, enums (scalar/container payloads), Result/Option values (scalar sides plus container/nested Result sides and Results in containers), loops, calls, print/str/len/type_of/float/int/push/pop/range/get/has/set/keys/split/join/read_file/write_file/assert,
   interpolation, string-literal match patterns, contracts, `?` propagation); contract `?` escapes
   that would change type mid-propagation fail closed with E0705;
   anything else fails closed with E0705 before any code is
   generated. Recursive enum types are inside the subset:
   types on or reaching a payload cycle evaluate charged
   sizes, display, and equality through generated iterative
   walkers that mirror the interpreters' bounded traversals
   (depth-512 equality trap `E0607`, display elision, Rc-identity
   size dedup), and the generated binary runs on a
   large-stack worker thread so dropping deeply nested values
   cannot overflow the default stack (depth beyond the
   allocation budget's reach — millions of charged nodes —
   remains a residual abort risk on the native engine only).
   Generated code bakes in the same budgets and gates
   (checked arithmetic, step ticks, call-depth cap, io gate);
   trap codes/messages/spans match the interpreters. Trust
   boundary: the generated binary is host-trusted code compiled
   from a checked program, and `rustc` itself is part of the
   trusted toolchain (its absence or failure is E0705).

6. **Determinism.** `rand_int` uses xorshift64* seeded by `--seed`
   (default fixed), so any run is reproducible from (source, policy, seed).
   `clock_ms` is the only nondeterministic builtin and is `time`-gated.
7. **Contracts.** `requires`/`ensures` execute on every call
   (`E0501`/`E0502`) and are statically restricted to pure code (`E0402`),
   so they cannot be used to smuggle effects past review.

## Residual risks (accepted, documented)

- **TOCTOU on paths (non-Linux).** Linux opens are dirfd-anchored and
  race-free (guarantee 4). Other platforms keep the
  canonicalize-then-open check, where a local attacker who can rewrite
  `--fs-root` *during* a run could race a symlink swap in the window
  between resolution and open. The root directory itself must always
  be trusted host configuration on every platform.
- **Memory exhaustion.** The step budget bounds work, but a single
  expression can allocate proportionally to its inputs (e.g. string
  concatenation doubling, `range` materialization up to the step budget).
  Hosts running hostile code should also set memory limits (cgroups,
  `ulimit`) around the process.
- **Deep-value teardown (values flattened; ASTs caller-owned).**
  `Value`'s `Drop` impl shells container contents out to an
  iterative teardown worklist, so dropping a value at any site —
  scope exit, binding replacement, temporary discard, shutdown —
  cannot overflow the stack however deep the value built within
  the step budget is.
  Caller-built *program trees* rejected by depth validation are
  still caller-owned: dropping a sufficiently deep rejected AST
  recurses in `Drop` (documented in `ast::depth_excess_span`).
- **Interpreter trust.** The Rust interpreter is part of the trusted
  computing base. It is ~2k lines in `src/runtime.rs`, depends only on
  `std`, and is exercised by end-to-end tests including a
  counterfactual symlink test. Fuzzing the parser/checker is roadmap work.
- **`time`/`rand` are grants, not oracles.** `clock_ms` leaks wall time
  to granted programs (that is its purpose); hosts that care should not
  grant `time`.

## Reporting

Report vulnerabilities privately to the Magitech maintainers (see the
organization security policy). Do not open public issues for escapes from
the sandbox.
