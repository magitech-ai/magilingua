#!/bin/sh
# The magilingua quality gate: identical locally and in CI.
set -eu
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# The formatter must accept its own output for every shipped program.
for f in examples/*.magilingua examples/modules/*.magilingua bench/*.magilingua; do
    ./target/debug/magilingua fmt --check "$f" >/dev/null
done

# Smoke: every runnable example must run on every engine
# (effects.magilingua needs its grants).
for eng in tree vm native; do
    ./target/debug/magilingua run examples/hello.magilingua --engine $eng >/dev/null
    ./target/debug/magilingua run examples/fizzbuzz.magilingua --engine $eng >/dev/null
    ./target/debug/magilingua run examples/contracts.magilingua --engine $eng >/dev/null
    ./target/debug/magilingua run examples/wordcount.magilingua --engine $eng >/dev/null
    ./target/debug/magilingua test examples/contracts.magilingua --engine $eng >/dev/null
    ./target/debug/magilingua run examples/effects.magilingua --engine $eng --allow io,fs --fs-root examples >/dev/null
    ./target/debug/magilingua run examples/modules/main.magilingua --engine $eng >/dev/null
done

echo "gate: all checks passed"
