#!/bin/sh
# The magilingua quality gate: identical locally and in CI.
set -eu
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# The formatter must accept its own output for every shipped program.
for f in examples/*.magilingua bench/*.magilingua; do
    ./target/debug/magilingua fmt --check "$f" >/dev/null
done

# Smoke: every runnable example must run (effects.magilingua needs its grants).
./target/debug/magilingua run examples/hello.magilingua >/dev/null
./target/debug/magilingua run examples/fizzbuzz.magilingua >/dev/null
./target/debug/magilingua run examples/contracts.magilingua >/dev/null
./target/debug/magilingua test examples/contracts.magilingua >/dev/null
./target/debug/magilingua run examples/effects.magilingua --allow io,fs --fs-root examples >/dev/null

echo "gate: all checks passed"
