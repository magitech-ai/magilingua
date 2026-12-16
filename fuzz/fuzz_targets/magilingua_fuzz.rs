#![no_main]

//! Coverage-guided fuzz target for the Magilingua front end
//! and interpreters. Any panic here is a bug (libFuzzer
//! reports the minimizing input as a crash artifact).
//!
//! Driven surface, cheapest first:
//! 1. `load` — lex, parse (incl. import expansion), check.
//! 2. Formatter idempotence on checked programs:
//!    `format(format(x)) == format(x)` after reparse.
//! 3. `run_main` under small budgets on tree or VM (first
//!    input byte selects; native is excluded — it spawns
//!    `rustc` per input and is covered by the differential
//!    harness instead). Traps are fine; panics are not.
//! 4. `describe` JSON rendering (interface/hash surface).
//!
//! Run (nightly required):
//!   cp ../fuzz/corpus/*.magilingua corpus/magilingua_fuzz/
//!   cp ../examples/*.magilingua corpus/magilingua_fuzz/
//!   cargo fuzz run magilingua_fuzz -- -max_total_time=120

use libfuzzer_sys::fuzz_target;
use magilingua::fmt::format_program;
use magilingua::runtime::{Engine, Policy, run_main};
use std::path::PathBuf;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let loaded = magilingua::load("fuzz.magilingua", &text);
    let Some((program, checked)) = loaded.ready() else {
        return;
    };

    // Formatter idempotence through a reparse (the formatted
    // text must itself load and format to itself). A checked
    // program whose formatted output does not reparse is a
    // formatter bug — crash, don't skip.
    let once = format_program(program);
    let reloaded = magilingua::load("fuzz.magilingua", &once);
    let (reparsed, _) = reloaded
        .ready()
        .expect("formatted output must reparse");
    assert_eq!(once, format_program(reparsed), "formatter not idempotent");

    // Describe surface must never panic either.
    let _ = magilingua::describe_json(checked);

    // Execute under tight budgets; traps are values, panics
    // are crashes. The first input byte picks the engine
    // (and is stripped so corpus mutations stay meaningful).
    let engine = match data.first() {
        Some(b) if b % 2 == 1 => Engine::Vm,
        _ => Engine::Tree,
    };
    let policy = Policy {
        engine,
        allowed_effects: [magilingua::types::Effect::Io].into_iter().collect(),
        fs_root: PathBuf::from("."),
        host_effects: None,
        max_steps: 20_000,
        max_depth: 64,
        max_alloc_bytes: 4 * 1024 * 1024,
        seed: 0x5eed_1234_5678_9abc,
    };
    let _ = run_main(program, checked, policy);
});
