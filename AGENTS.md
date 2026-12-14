# Magilingua

Agent-native programming language: a zero-dependency Rust toolchain
(lexer, parser, checker, interpreter, formatter) for programs written
by AI agents and executed under an explicit capability policy. Humans
govern by writing laws — effect policies, contracts, invariants —
agents generate everything inside those laws. Start with `README.md`
(product, protocol, safety model) and `docs/DESIGN.md` (decisions and
first-class principles); work items and their order live in
`docs/ROADMAP.md`.

Shared standards and workspace laws:
[agents-home AGENTS](../agents-home/AGENTS.md).

## Local checks

Run `scripts/gate.sh` before committing; CI runs the same gate
(rustfmt, clippy `-D warnings`, the CLI test suite, the bounded fuzz
harness, formatter checks over every `.magilingua` file, and example
smoke runs).

## Agent skills

### Issue tracker

GitHub Issues via `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Canonical five-role triage vocabulary. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` + `docs/adr/`). See `docs/agents/domain.md`.
