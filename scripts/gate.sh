#!/bin/sh
# The mica quality gate: identical locally and in CI.
set -eu
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# The formatter must accept its own output for every shipped program.
for f in examples/*.mica bench/*.mica; do
    ./target/debug/mica fmt --check "$f" >/dev/null
done

# Smoke: every runnable example must run (effects.mica needs its grants).
./target/debug/mica run examples/hello.mica >/dev/null
./target/debug/mica run examples/fizzbuzz.mica >/dev/null
./target/debug/mica run examples/contracts.mica >/dev/null
./target/debug/mica test examples/contracts.mica >/dev/null
./target/debug/mica run examples/effects.mica --allow io,fs --fs-root examples >/dev/null

echo "gate: all checks passed"
