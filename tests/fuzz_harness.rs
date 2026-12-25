//! Bounded, deterministic mutation fuzzing for the load pipeline
//! (lexer -> parser -> checker). The toolchain's contract: *no input
//! may panic or hang* — every failure is a named diagnostic.
//!
//! Design (per docs/DESIGN.md principles): one harness, one corpus
//! home (`fuzz/corpus/` plus the shipped examples/bench programs as
//! seeds — read, never copied), one deterministic PRNG. The same
//! harness runs in `cargo test` locally and in CI via scripts/gate.sh;
//! raise MAGILINGUA_FUZZ_ITERS for deeper local runs.
//!
//! Non-goal for now: libFuzzer/cargo-fuzz coverage-guided fuzzing
//! (needs nightly + a sys crate, breaking the zero-dependency rule).
//! If a future consumer needs it, this harness stays as the
//! regression-seed runner: every crash found anywhere becomes a
//! corpus seed here first.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

const DEFAULT_ITERS: usize = 6_000;
const MAX_FUZZ_ITERS: usize = 1_000_000;
const MAX_INPUT_CHARS: usize = 8192;
const CORPUS_TIMEOUT: Duration = Duration::from_secs(120);
const REGRESSION_SEEDS: &[(&str, Option<&str>)] = &[
    ("binary-chain.magilingua", Some("E0208")),
    ("deep-parens.magilingua", Some("E0208")),
    ("deep-type.magilingua", Some("E0208")),
    ("else-if-chain.magilingua", Some("E0208")),
    ("interp-depth-compose.magilingua", Some("E0208")),
    ("nested-blocks.magilingua", Some("E0208")),
    ("nested-interp.magilingua", Some("E0102")),
    ("postfix-chain.magilingua", Some("E0208")),
    ("token-soup.magilingua", None),
    ("unary-chain.magilingua", Some("E0208")),
];

const FRAGMENTS: &[&str] = &[
    "fn ",
    "let ",
    "let mut ",
    "match ",
    "if ",
    "else",
    "while ",
    "for ",
    "return ",
    "break",
    "enum ",
    "type ",
    "test ",
    "requires(",
    "ensures(",
    "effects(",
    "io",
    "fs",
    "(",
    ")",
    "{",
    "}",
    "[",
    "]",
    ",",
    ":",
    ";",
    ".",
    "?",
    "=>",
    "->",
    "==",
    "!=",
    "<=",
    ">=",
    "+",
    "-",
    "*",
    "/",
    "%",
    "=",
    "\"",
    "f\"",
    "\\",
    "\\n",
    "{interpolate}",
    "{{",
    "}}",
    "\n",
    " ",
    "main",
    "Int",
    "List<",
    "Option",
    "Result",
    "Some",
    "None",
    "999999999999999999999999999",
    "1e999",
    "_",
    "é",
    "🎉",
    "\0",
    "#",
    "##",
    "'",
    "`",
    "true",
    "false",
    "nil",
    "and",
    "or",
    "not",
    // 0.3.0 surface: JSON dynamic type + constructors/accessors,
    // sort/sort_by, and the native closure/equality seams.
    "Json",
    "parse_json",
    "to_json",
    "json_type",
    "json_get",
    "json_index",
    "json_str",
    "json_int",
    "json_float",
    "json_bool",
    "json_len",
    "json_keys",
    "json_null",
    "json_from_bool",
    "json_from_int",
    "json_from_float",
    "json_from_str",
    "json_array",
    "json_object",
    "sort",
    "sort_by",
];

fn iterations() -> usize {
    let requested = match std::env::var("MAGILINGUA_FUZZ_ITERS") {
        Ok(value) => value
            .parse::<usize>()
            .expect("MAGILINGUA_FUZZ_ITERS must be a positive integer"),
        Err(std::env::VarError::NotPresent) => DEFAULT_ITERS,
        Err(error) => panic!("cannot read MAGILINGUA_FUZZ_ITERS: {error}"),
    };
    assert!(
        (1..=MAX_FUZZ_ITERS).contains(&requested),
        "MAGILINGUA_FUZZ_ITERS must be between 1 and {MAX_FUZZ_ITERS}"
    );
    requested
}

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
        if bound == 0 {
            return 0;
        }
        (self.next_u64() % bound as u64) as usize
    }
}

fn corpus_inputs() -> Vec<String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut inputs: Vec<String> = Vec::new();
    let add_dir = |inputs: &mut Vec<String>, dir: &str, suffix: &str| {
        let path = root.join(dir);
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&path)
            .unwrap_or_else(|error| {
                panic!("cannot read fuzz inputs from {}: {error}", path.display())
            })
            .map(|entry| {
                entry
                    .unwrap_or_else(|error| {
                        panic!("cannot read an entry in {}: {error}", path.display())
                    })
                    .path()
            })
            .collect();
        entries.sort();
        for entry in entries {
            if entry.extension().is_some_and(|ext| ext == suffix) {
                let text = std::fs::read_to_string(&entry)
                    .unwrap_or_else(|error| panic!("cannot read {}: {error}", entry.display()));
                inputs.push(text);
            }
        }
    };
    for (seed, _) in REGRESSION_SEEDS {
        let path = root.join("fuzz/corpus").join(seed);
        assert!(
            path.is_file(),
            "required regression seed is missing: {}",
            path.display()
        );
    }
    for (seed, expected_code) in REGRESSION_SEEDS {
        let Some(expected_code) = expected_code else {
            continue;
        };
        let path = root.join("fuzz/corpus").join(seed);
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let diagnostics = magilingua::load("fuzz", &source).diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == *expected_code),
            "{} must produce {expected_code}; got {:?}",
            path.display(),
            diagnostics
                .iter()
                .map(|diagnostic| &diagnostic.code)
                .collect::<Vec<_>>()
        );
    }
    // The compact token-soup seed targets lexer errors; shipped examples and
    // benchmarks provide the broader lexically valid parser/checker corpus.
    add_dir(&mut inputs, "fuzz/corpus", "magilingua");
    add_dir(&mut inputs, "examples", "magilingua");
    add_dir(&mut inputs, "bench", "magilingua");
    // Inline degenerate seeds: empty, whitespace/control, lone tokens.
    for seed in [
        "",
        "\n\n\n",
        "fn",
        "(",
        "}",
        "\"unterminated",
        "f\"{",
        "f\"{x",
        "\u{0}\u{1}\u{2}",
        "é🎉🎉é",
        "let x = ",
        "fn main() {",
        "match",
        "1 +",
        "a ?",
        "////",
        "####",
        "List<",
        "type T = List<List<List<",
    ] {
        inputs.push(seed.to_string());
    }
    inputs
}

fn hex_dump(input: &str) -> String {
    input.bytes().map(|b| format!("{b:02x}")).collect()
}

fn run_case(input: &str, context: &str) {
    let result = catch_unwind(AssertUnwindSafe(|| magilingua::load("fuzz", input)));
    match result {
        Ok(loaded) => {
            for diag in loaded.diagnostics() {
                if let Some(span) = diag.span {
                    assert!(
                        span.start <= span.end && span.end <= input.len() + 1,
                        "diagnostic {} span {span:?} out of bounds for input len {} ({context})",
                        diag.code,
                        input.len()
                    );
                }
            }
        }
        Err(_) => {
            panic!(
                "toolchain panicked on fuzz input ({context}); \
                 reproduce with input_hex={}",
                hex_dump(input)
            );
        }
    }
}

/// Run the fuzz loop off-thread so a non-terminating load can fail the test
/// within a fixed deadline. The test process exits after the timeout, which
/// also terminates the detached worker.
fn with_timeout(name: &'static str, timeout: Duration, check: impl FnOnce() + Send + 'static) {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(check));
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(())) => {}
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{name} exceeded the {timeout:?} deadline (possible load-pipeline hang)");
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("{name} worker exited without reporting a result");
        }
    }
}

fn mutate(rng: &mut Rng, base: &str) -> String {
    match rng.below(8) {
        0 => {
            // Token soup: random fragments joined.
            let count = 1 + rng.below(40);
            let mut out = String::new();
            for _ in 0..count {
                out.push_str(FRAGMENTS[rng.below(FRAGMENTS.len())]);
            }
            out
        }
        1 => {
            // Truncation at a char boundary.
            let chars: Vec<char> = base.chars().collect();
            if chars.is_empty() {
                return String::new();
            }
            let keep = rng.below(chars.len());
            chars[..keep].iter().collect()
        }
        2 => {
            // Char flips from the fragment alphabet.
            let mut chars: Vec<char> = base.chars().collect();
            if chars.is_empty() {
                return base.to_string();
            }
            for _ in 0..(1 + rng.below(8)) {
                let i = rng.below(chars.len());
                let frag = FRAGMENTS[rng.below(FRAGMENTS.len())];
                chars[i] = frag.chars().next().unwrap_or('?');
            }
            chars.into_iter().collect()
        }
        3 => {
            // Insert a fragment.
            let chars: Vec<char> = base.chars().collect();
            let at = if chars.is_empty() {
                0
            } else {
                rng.below(chars.len() + 1)
            };
            let frag = FRAGMENTS[rng.below(FRAGMENTS.len())];
            let mut out: String = chars[..at].iter().collect();
            out.push_str(frag);
            out.extend(&chars[at..]);
            out
        }
        4 => {
            // Delete a slice.
            let chars: Vec<char> = base.chars().collect();
            if chars.is_empty() {
                return String::new();
            }
            let start = rng.below(chars.len());
            let end = (start + rng.below(64)).min(chars.len());
            let mut kept: Vec<char> = chars[..start].to_vec();
            kept.extend_from_slice(&chars[end..]);
            kept.into_iter().collect()
        }
        5 => {
            // Duplicate a slice.
            let chars: Vec<char> = base.chars().collect();
            if chars.is_empty() {
                return String::new();
            }
            let start = rng.below(chars.len());
            let end = (start + 1 + rng.below(64)).min(chars.len());
            let mut out: String = chars[..end].iter().collect();
            out.extend(&chars[start..end]);
            out.extend(&chars[end..]);
            out
        }
        6 => {
            // Raw byte flips (lossy UTF-8 repair keeps a valid String).
            let mut bytes = base.as_bytes().to_vec();
            if bytes.is_empty() {
                return String::new();
            }
            for _ in 0..(1 + rng.below(8)) {
                let i = rng.below(bytes.len());
                bytes[i] = rng.next_u64() as u8;
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
        _ => {
            // Swap two slices.
            let chars: Vec<char> = base.chars().collect();
            if chars.len() < 4 {
                return base.to_string();
            }
            let mut chars = chars;
            let a = rng.below(chars.len());
            let b = rng.below(chars.len());
            chars.swap(a, b);
            chars.into_iter().collect()
        }
    }
}

#[test]
fn corpus_never_panics_and_is_deterministic() {
    with_timeout("corpus fuzz test", CORPUS_TIMEOUT, || {
        let inputs = corpus_inputs();
        assert!(!inputs.is_empty(), "fuzz corpus must not be empty");
        for (i, input) in inputs.iter().enumerate() {
            run_case(input, &format!("corpus[{i}]"));
            // Determinism: the same input yields the same diagnostic codes.
            let first: Vec<String> = magilingua::load("fuzz", input)
                .diagnostics()
                .iter()
                .map(|d| d.code.clone())
                .collect();
            let second: Vec<String> = magilingua::load("fuzz", input)
                .diagnostics()
                .iter()
                .map(|d| d.code.clone())
                .collect();
            assert_eq!(
                first, second,
                "nondeterministic diagnostics for corpus[{i}]"
            );
        }
    });
}

#[test]
fn mutations_never_panic() {
    let iters = iterations();
    // Allow two seconds per thousand cases plus startup slack, with a fixed
    // thirty-minute ceiling. Even user-requested campaigns remain bounded.
    let timeout = Duration::from_secs((30 + (iters as u64 / 1000) * 2).min(1800));
    with_timeout("mutation fuzz test", timeout, move || {
        let corpus = corpus_inputs();
        let seed = std::env::var("MAGILINGUA_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0xA17C_7F00_D15E_0001);
        let mut rng = Rng(seed);
        for iter in 0..iters {
            let base = &corpus[rng.below(corpus.len())];
            let mut mutated = mutate(&mut rng, base);
            if mutated.chars().count() > MAX_INPUT_CHARS {
                mutated = mutated.chars().take(MAX_INPUT_CHARS).collect();
            }
            if std::env::var_os("MAGILINGUA_FUZZ_DEBUG").is_some() {
                eprintln!("iter {iter} hex={}", hex_dump(&mutated));
            }
            run_case(&mutated, &format!("mutation iter {iter}"));
        }
    });
}

const DEFAULT_DIFF_ITERS: usize = 24;
const MAX_DIFF_ITERS: usize = 2000;

fn diff_iterations() -> usize {
    let requested = match std::env::var("MAGILINGUA_DIFF_ITERS") {
        Ok(value) => value
            .parse::<usize>()
            .expect("MAGILINGUA_DIFF_ITERS must be a positive integer"),
        Err(std::env::VarError::NotPresent) => DEFAULT_DIFF_ITERS,
        Err(error) => panic!("cannot read MAGILINGUA_DIFF_ITERS: {error}"),
    };
    assert!(
        (1..=MAX_DIFF_ITERS).contains(&requested),
        "MAGILINGUA_DIFF_ITERS must be between 1 and {MAX_DIFF_ITERS}"
    );
    requested
}

type Outcome = (String, String, Vec<(String, u64, Vec<u8>)>);

fn engine_outcome(
    program: &magilingua::ast::Program,
    checked: &magilingua::types::Checked,
    engine: magilingua::runtime::Engine,
    fs_root: &std::path::Path,
) -> Outcome {
    let policy = magilingua::runtime::Policy {
        engine,
        allowed_effects: [
            magilingua::types::Effect::Io,
            magilingua::types::Effect::Fs,
            magilingua::types::Effect::Time,
            magilingua::types::Effect::Rand,
        ]
        .into_iter()
        .collect(),
        fs_root: fs_root.to_path_buf(),
        seed: 42,
        // Generous step budget so ordinary long loops (bench
        // programs) complete on every engine; infinite loops
        // still trap E0701 (normalized below).
        max_steps: 50_000_000,
        ..magilingua::runtime::Policy::default()
    };
    let result = magilingua::runtime::run_main(program, checked, policy);
    let trap_key = match &result.trap {
        None => String::new(),
        // Step-trap points are the documented divergence class
        // between engines; compare codes only.
        Some(t) if t.code == "E0701" => "E0701".to_string(),
        Some(t) => format!("{}|{}|{:?}", t.code, t.message, t.span),
    };
    let output = if result.trap.as_ref().is_some_and(|t| t.code == "E0701") {
        String::new()
    } else {
        result.output.clone()
    };
    (output, trap_key, snapshot(fs_root))
}

fn snapshot(root: &std::path::Path) -> Vec<(String, u64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let bytes = std::fs::read(&path).unwrap_or_default();
                let shown = if bytes.len() > 1_000_000 {
                    bytes[..64].to_vec()
                } else {
                    bytes.clone()
                };
                out.push((rel, bytes.len() as u64, shown));
            }
        }
    }
    out.sort();
    out
}

/// Differential engine oracle: every runnable corpus/mutant
/// program must produce the same output, trap, and filesystem
/// effects on tree/vm/native (native subset E0705 boundaries
/// and step-trap points excepted, as documented).
#[test]
fn differential_engines_agree() {
    let iters = diff_iterations();
    let timeout = Duration::from_secs((30 + iters as u64 * 2).min(1800));
    with_timeout("differential fuzz test", timeout, move || {
        let corpus = corpus_inputs();
        let seed = std::env::var("MAGILINGUA_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0xD1FF_0000_0000_0001);
        let mut rng = Rng(seed);
        let base_dir = std::env::temp_dir().join(format!(
            "magilingua-diff-fuzz-{}-{}",
            std::process::id(),
            seed
        ));
        let run_one = |input: &str, label: &str| -> bool {
            // Wall-clock readings differ between sequential
            // engine runs even when derived values are small;
            // clock-using programs are outside the oracle.
            if input.contains("clock_ms") {
                return false;
            }
            let loaded = magilingua::load("fuzz", input);
            if loaded.has_errors() {
                return false;
            }
            let Some((program, checked)) = loaded.ready() else {
                return false;
            };
            if !checked.functions.contains_key("main") {
                return false;
            }
            let mut outcomes: Vec<(String, Outcome)> = Vec::new();
            for engine in [
                magilingua::runtime::Engine::Tree,
                magilingua::runtime::Engine::Vm,
                magilingua::runtime::Engine::Native,
            ] {
                let root = base_dir.join(format!("{label}-{engine:?}"));
                let _ = std::fs::remove_dir_all(&root);
                std::fs::create_dir_all(&root).expect("create fs_root");
                let result = catch_unwind(std::panic::AssertUnwindSafe(|| {
                    engine_outcome(program, checked, engine, &root)
                }));
                let outcome = match result {
                    Ok(o) => o,
                    Err(_) => panic!(
                        "{engine:?} panicked on {label}; reproduce with input_hex={}",
                        hex_dump(input)
                    ),
                };
                outcomes.push((format!("{engine:?}"), outcome));
                let _ = std::fs::remove_dir_all(&root);
            }
            // Step-trap points are the documented divergence
            // class: when tree and vm both trap E0701, native
            // completing (or trapping E0701 at its own point)
            // is acceptable; any other native trap is not.
            // Note: fs snapshots are also excepted here —
            // different step-trap points legitimately leave
            // different writes completed (pathological only
            // under the generous budget).
            if outcomes[0].1.1 == "E0701" && outcomes[1].1.1 == "E0701" {
                assert!(
                    outcomes[2].1.1.is_empty() || outcomes[2].1.1 == "E0701",
                    "native diverged non-step-wise on {label}: {:?}",
                    outcomes[2].1.1
                );
                return true;
            }
            // Native subset boundaries (E0705) are acceptable
            // when tree/vm agree with each other.
            // Rustc-dump traps are leaks, never boundaries:
            // they surface as E0705 with a "rustc failed"
            // message and must fail the test.
            let native_boundary =
                outcomes[2].1.1.starts_with("E0705") && !outcomes[2].1.1.contains("rustc failed");
            if native_boundary && outcomes[0].1 == outcomes[1].1 {
                return true;
            }
            assert_eq!(
                outcomes[0].1,
                outcomes[1].1,
                "tree/vm disagree on {label}; input_hex={}",
                hex_dump(input)
            );
            assert_eq!(
                outcomes[1].1,
                outcomes[2].1,
                "vm/native disagree on {label}; input_hex={}",
                hex_dump(input)
            );
            true
        };
        let mut runnable = 0usize;
        for (i, input) in corpus.iter().enumerate() {
            if run_one(input, &format!("corpus{i}")) {
                runnable += 1;
            }
        }
        for iter in 0..iters {
            let base = &corpus[rng.below(corpus.len())];
            let mut mutated = mutate(&mut rng, base);
            if mutated.chars().count() > MAX_INPUT_CHARS {
                mutated = mutated.chars().take(MAX_INPUT_CHARS).collect();
            }
            run_one(&mutated, &format!("mut{iter}"));
        }
        let _ = std::fs::remove_dir_all(&base_dir);
        assert!(runnable > 0, "differential corpus pass ran nothing");
    });
}

#[test]
fn fuzz_deadline_is_enforced() {
    let result = catch_unwind(AssertUnwindSafe(|| {
        with_timeout("deadline probe", Duration::from_millis(1), || {
            std::thread::sleep(Duration::from_millis(20));
        });
    }));
    assert!(
        result.is_err(),
        "the fuzz deadline must reject a slow worker"
    );
}
