//! Property tests for the formatter and checker soundness spots.
//!
//! Formatter properties hold over the shipped corpus (examples, bench,
//! and the parseable fuzz seeds): formatting is idempotent, formatted
//! output reparses, and formatting preserves the diagnostic-code
//! multiset (layout must never change meaning).
//!
//! Checker soundness spots hold over the corpus plus hand-written
//! edge snippets: no `Never` type leaks into the checked interface of
//! a successfully loaded program, declared effects cover inferred
//! effects, and startup effects are a subset of main effects.
//!
//! Finally, seeded generated expressions (always terminating: no
//! loops, bounded depth) are loaded and run in-process: the checker
//! either accepts and the interpreter completes or traps with a
//! catalogued code — never panics.

use std::collections::BTreeSet;
use std::path::PathBuf;

use magilingua::fmt::format_program;
use magilingua::lexer::lex;
use magilingua::parser::parse;
use magilingua::runtime::{Policy, run_main};
use magilingua::types::{Checked, Type};

fn corpus_files() -> Vec<(String, String)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["examples", "bench", "fuzz/corpus"] {
        let path = root.join(dir);
        let mut entries: Vec<PathBuf> = match std::fs::read_dir(&path) {
            Ok(read) => read.filter_map(|e| e.ok().map(|e| e.path())).collect(),
            Err(_) => Vec::new(),
        };
        entries.sort();
        for entry in entries {
            if entry.extension().is_some_and(|ext| ext == "magilingua")
                && let Ok(text) = std::fs::read_to_string(&entry)
            {
                files.push((format!("{dir}/{}", entry.display()), text));
            }
        }
    }
    files
}

fn parse_ok(text: &str) -> Option<magilingua::ast::Program> {
    let lexed = lex(text);
    if lexed.diagnostics.iter().any(|d| d.is_error()) {
        return None;
    }
    parse(lexed.tokens, lexed.comments).program
}

fn diagnostic_codes(text: &str) -> Vec<String> {
    let loaded = magilingua::load("property", text);
    let mut codes: Vec<String> = loaded
        .diagnostics()
        .iter()
        .map(|d| d.code.clone())
        .collect();
    codes.sort();
    codes
}

#[test]
fn formatter_is_idempotent_over_corpus() {
    let mut checked_count = 0;
    for (name, text) in corpus_files() {
        let Some(program) = parse_ok(&text) else {
            continue;
        };
        checked_count += 1;
        let once = format_program(&program);
        let Some(reparsed) = parse_ok(&once) else {
            panic!("formatted {name} must reparse");
        };
        let twice = format_program(&reparsed);
        assert_eq!(once, twice, "formatting {name} is not idempotent");
        assert_eq!(
            diagnostic_codes(&text),
            diagnostic_codes(&once),
            "formatting {name} changed its diagnostics"
        );
    }
    // Non-empty case: a parseable program with a checker diagnostic
    // must keep the identical code multiset after formatting (the
    // shipped corpus is diagnostic-clean, so [] == [] alone would
    // not catch a formatter that drops or invents a diagnostic).
    let invalid = "fn main() { let x: Int = \"hi\" }\n";
    let program = parse_ok(invalid).expect("snippet must parse");
    let formatted = format_program(&program);
    let before = diagnostic_codes(invalid);
    assert!(!before.is_empty(), "snippet must carry a diagnostic");
    assert_eq!(before, diagnostic_codes(&formatted));
    // 4 examples + 2 bench programs parse; fuzz seeds are
    // intentionally malformed and skip.
    assert!(
        checked_count >= 6,
        "corpus too small: {checked_count} files"
    );
}

fn type_contains_never(ty: &Type) -> bool {
    match ty {
        Type::Never => true,
        Type::List(inner) | Type::Option(inner) => type_contains_never(inner),
        Type::Map(k, v) => type_contains_never(k) || type_contains_never(v),
        Type::Result(ok, err) => type_contains_never(ok) || type_contains_never(err),
        Type::Record(fields) => fields.values().any(type_contains_never),
        _ => false,
    }
}

fn assert_no_never_leak(checked: &Checked, context: &str) {
    for (name, sig) in &checked.functions {
        for (param, ty, _) in &sig.params {
            assert!(
                !type_contains_never(ty),
                "{context}: parameter {name}.{param} leaks Never"
            );
        }
        assert!(
            !type_contains_never(&sig.ret),
            "{context}: function {name} returns Never"
        );
    }
    for (name, ty) in &checked.globals {
        assert!(
            !type_contains_never(ty),
            "{context}: global {name} leaks Never"
        );
    }
    for (name, info) in &checked.enums {
        for (variant, payload, _) in &info.variants {
            assert!(
                !payload.iter().any(type_contains_never),
                "{context}: enum {name}.{variant} payload leaks Never"
            );
        }
    }
    for (name, ty) in &checked.aliases {
        assert!(
            !type_contains_never(ty),
            "{context}: alias {name} leaks Never"
        );
    }
}

const EDGE_SNIPPETS: &[&str] = &[
    // Never-typed branches join away.
    "fn f(c: Bool) -> Int { if c { panic(\"x\") } else { 1 } }\nfn main() {}\n",
    // Inferred global type: a Never leak in join surfaces here.
    "let g = if true { panic(\"x\") } else { 1 }\nfn main() {}\n",
    "fn f() -> Int { return 1 }\nfn main() {}\n",
    "fn f() { panic(\"x\") }\nfn main() {}\n",
    // Annotated empties carry their element types.
    "fn main() { let xs: List<Int> = []\n print(str(len(xs))) }\n",
    "fn main() { let m: Map<Str, Int> = [:]\n print(str(len(m))) }\n",
    "fn main() { let o: Option<Int> = Option.None\n print(str(o)) }\n",
    // Effects: declared must cover inferred on any successful load.
    "fn g() -> Int effects(io) { print(\"x\")\n 1 }\nfn main() { print(str(g())) }\n",
    "fn main() { print(str(clock_ms())) }\n",
    // Contracts and ? over Result/Option.
    "fn f(x: Int) -> Result<Int, Str> requires(x > 0) { Result.Ok(x) }\nfn main() {}\n",
    "fn f(o: Option<Int>) -> Int { match o { Option.Some(v) => v, Option.None => 0 } }\nfn main() {}\n",
];

#[test]
fn checker_soundness_spots_over_corpus_and_snippets() {
    let mut sources: Vec<(String, String)> = corpus_files();
    for (i, snippet) in EDGE_SNIPPETS.iter().enumerate() {
        sources.push((format!("snippet[{i}]"), snippet.to_string()));
    }
    let mut checked_count = 0;
    for (name, text) in &sources {
        let loaded = magilingua::load(name, text);
        if loaded.has_errors() {
            continue;
        }
        let Some((_, checked)) = loaded.ready() else {
            panic!("{name}: loaded without errors but ready() is None");
        };
        checked_count += 1;
        assert_no_never_leak(checked, name);
        // Declared effects cover inferred effects.
        for (fname, sig) in &checked.functions {
            if let Some(declared) = &sig.declared_effects {
                let inferred = checked.effects.get(fname);
                if let Some(inferred) = inferred {
                    for effect in inferred {
                        assert!(
                            declared.contains(effect),
                            "{name}: {fname} infers {effect} outside its declared set"
                        );
                    }
                }
            }
        }
        // Startup (globals) effects are part of main's reach.
        for effect in &checked.startup_effects {
            assert!(
                checked.main_effects.contains(effect),
                "{name}: startup effect {effect} missing from main_effects"
            );
        }
    }
    // Floor is today's actual count (6 corpus + 11 snippets):
    // thinning coverage must fail closed, not pass vacuously.
    assert!(
        checked_count >= 17,
        "soundness corpus too small: {checked_count}"
    );
}

// --------------------------------------------------------- generated exprs

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }
}

#[derive(Clone, Copy, PartialEq)]
enum GenTy {
    Int,
    Bool,
    Str,
}

fn gen_expr(rng: &mut Rng, ty: GenTy, depth: usize) -> String {
    let wrap = |s: String| format!("({s})");
    if depth == 0 {
        return match ty {
            GenTy::Int => match rng.below(4) {
                0 => "x".to_string(),
                1 => "y".to_string(),
                2 => rng.below(10).to_string(),
                _ => "0".to_string(),
            },
            GenTy::Bool => match rng.below(3) {
                0 => "true".to_string(),
                1 => "false".to_string(),
                _ => "b".to_string(),
            },
            GenTy::Str => match rng.below(3) {
                0 => "\"hi\"".to_string(),
                1 => "\"\"".to_string(),
                _ => "s".to_string(),
            },
        };
    }
    match ty {
        GenTy::Int => match rng.below(6) {
            0 => wrap(format!(
                "{} {} {}",
                gen_expr(rng, GenTy::Int, depth - 1),
                ["+", "-", "*", "/", "%"][rng.below(5)],
                gen_expr(rng, GenTy::Int, depth - 1)
            )),
            1 => wrap(format!("-{}", gen_expr(rng, GenTy::Int, depth - 1))),
            2 => wrap(format!("len({})", gen_expr(rng, GenTy::Str, depth - 1))),
            3 => wrap(format!(
                "if {} {{ {} }} else {{ {} }}",
                gen_expr(rng, GenTy::Bool, depth - 1),
                gen_expr(rng, GenTy::Int, depth - 1),
                gen_expr(rng, GenTy::Int, depth - 1)
            )),
            4 => wrap(format!("abs({})", gen_expr(rng, GenTy::Int, depth - 1))),
            _ => gen_expr(rng, GenTy::Int, 0),
        },
        GenTy::Bool => match rng.below(5) {
            0 => wrap(format!(
                "{} {} {}",
                gen_expr(rng, GenTy::Int, depth - 1),
                ["==", "!=", "<", "<=", ">", ">="][rng.below(6)],
                gen_expr(rng, GenTy::Int, depth - 1)
            )),
            1 => wrap(format!(
                "{} {} {}",
                gen_expr(rng, GenTy::Bool, depth - 1),
                ["and", "or"][rng.below(2)],
                gen_expr(rng, GenTy::Bool, depth - 1)
            )),
            2 => wrap(format!("not {}", gen_expr(rng, GenTy::Bool, depth - 1))),
            3 => wrap(format!(
                "contains({}, {})",
                gen_expr(rng, GenTy::Str, depth - 1),
                gen_expr(rng, GenTy::Str, depth - 1)
            )),
            _ => gen_expr(rng, GenTy::Bool, 0),
        },
        GenTy::Str => match rng.below(5) {
            0 => wrap(format!(
                "{} + {}",
                gen_expr(rng, GenTy::Str, depth - 1),
                gen_expr(rng, GenTy::Str, depth - 1)
            )),
            1 => wrap(format!("str({})", gen_expr(rng, GenTy::Int, depth - 1))),
            2 => wrap(format!("trim({})", gen_expr(rng, GenTy::Str, depth - 1))),
            3 => wrap(format!(
                "if {} {{ {} }} else {{ {} }}",
                gen_expr(rng, GenTy::Bool, depth - 1),
                gen_expr(rng, GenTy::Str, depth - 1),
                gen_expr(rng, GenTy::Str, depth - 1)
            )),
            _ => gen_expr(rng, GenTy::Str, 0),
        },
    }
}

#[test]
fn generated_expressions_load_and_run_soundly() {
    let catalogue: BTreeSet<&str> = magilingua::diag::ALL_CODES.iter().copied().collect();
    let mut rng = Rng(0xC0FF_EE12_3456_789A);
    let mut accepted = 0usize;
    for case in 0..400 {
        let ty = [GenTy::Int, GenTy::Bool, GenTy::Str][rng.below(3)];
        let expr = gen_expr(&mut rng, ty, 3);
        let source = format!(
            "fn main() {{\n let x = 3\n let y = 4\n let b = true\n let s = \"seed\"\n print(str({expr}))\n}}\n"
        );
        let loaded = magilingua::load("generated", &source);
        let Some((program, checked)) = loaded.ready() else {
            // Checker rejection is a sound outcome for generated text;
            // every diagnostic must still be a catalogued code.
            for diag in loaded.diagnostics() {
                assert!(
                    catalogue.contains(diag.code.as_str()),
                    "case {case}: uncatalogued diagnostic {}",
                    diag.code
                );
            }
            continue;
        };
        accepted += 1;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_main(program, checked, Policy::default())
        }));
        let result = result.unwrap_or_else(|_| panic!("case {case} panicked: {source}"));
        if let Some(trap) = &result.trap {
            assert!(
                catalogue.contains(trap.code.as_str()),
                "case {case}: uncatalogued trap {} for {source}",
                trap.code
            );
        }
    }
    // Generator is well-typed by construction: nearly every case
    // must be accepted. A collapse here means the checker started
    // rejecting valid generated programs (or the generator broke).
    assert!(
        accepted >= 300,
        "only {accepted}/400 generated cases accepted"
    );
}
