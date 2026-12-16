//! End-to-end tests driving the real `magilingua` binary. Each test writes a
//! program to a fresh temp directory and asserts on exit code + stdout.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn magilingua() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_magilingua"))
}

fn run(args: &[&str], cwd: &Path) -> Output {
    Command::new(magilingua())
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("failed to run magilingua")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "magilingua-test-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_src(tag: &str, src: &str, extra: &[&str]) -> (TempDir, Output) {
    let dir = TempDir::new(tag);
    let file = dir.write("prog.magilingua", src);
    let mut args: Vec<&str> = vec!["run", file.to_str().unwrap()];
    args.extend_from_slice(extra);
    let output = run(&args, dir.path());
    (dir, output)
}

#[test]
fn hello_runs() {
    let (_dir, output) = run_src("hello", "fn main() { print(\"Hello, world!\") }\n", &[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "Hello, world!\n");
}

#[test]
fn fizzbuzz_example() {
    let dir = TempDir::new("fizzbuzz");
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fizzbuzz.magilingua");
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(output.status.success());
    assert_eq!(
        stdout(&output),
        "1\n2\nFizz\n4\nBuzz\nFizz\n7\n8\nFizz\nBuzz\n11\nFizz\n13\n14\nFizzBuzz\n"
    );
}

#[test]
fn json_run_separates_output_from_protocol() {
    let (_dir, output) = run_src("jsonrun", "fn main() { print(\"payload\") }\n", &["--json"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("\"ok\":true"), "got: {text}");
    assert!(text.contains("\"output\":\"payload\\n\""), "got: {text}");
}

#[test]
fn type_error_is_structured() {
    let dir = TempDir::new("typeerr");
    let file = dir.write("prog.magilingua", "fn main() { let x: Int = \"hi\" }\n");
    let output = run(&["check", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0302\""), "got: {text}");
    assert!(text.contains("\"line\":1"), "got: {text}");
}

#[test]
fn unknown_name_is_e0301() {
    let dir = TempDir::new("unknown");
    let file = dir.write("prog.magilingua", "fn main() { print(missing) }\n");
    let output = run(&["check", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("\"code\":\"E0301\""));
}

#[test]
fn mutation_without_mut_is_e0307() {
    let dir = TempDir::new("mut");
    let file = dir.write("prog.magilingua", "fn main() {\n let x = 1\n x = 2\n}\n");
    let output = run(&["check", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("\"code\":\"E0307\""));
}

#[test]
fn nonexhaustive_match_is_e0306() {
    let dir = TempDir::new("exhaust");
    let file = dir.write(
        "prog.magilingua",
        "fn f(b: Bool) -> Int { match b { true => 1 } }\nfn main() { print(str(f(true))) }\n",
    );
    let output = run(&["check", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("\"code\":\"E0306\""));
}

#[test]
fn declared_effects_must_cover_inferred() {
    let dir = TempDir::new("effects");
    let file = dir.write(
        "prog.magilingua",
        "fn noisy() -> Int effects() {\n print(\"x\")\n 1\n}\nfn main() { print(str(noisy())) }\n",
    );
    let output = run(&["check", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0403\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn runtime_policy_denies_effects() {
    let (_dir, output) = run_src(
        "deny",
        "fn main() { print(str(clock_ms())) }\n",
        &["--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0401\""), "got: {text}");
}

#[test]
fn builtin_effects_reach_callers_and_require_the_corresponding_grant() {
    let dir = TempDir::new("builtin-policy");
    for (call, effect) in [
        (r#"print("hello")"#, "io"),
        ("clock_ms()", "time"),
        ("rand_int(0, 1)", "rand"),
        (r#"read_file("prog.magilingua")"#, "fs"),
        (r#"write_file("result.txt", "ok")"#, "fs"),
    ] {
        dir.write(
            "prog.magilingua",
            &format!("fn work() {{ let result = {call} }}\nfn main() {{ work() }}\n"),
        );
        let description = run(&["describe", "prog.magilingua", "--json"], dir.path());
        assert!(
            description.status.success(),
            "{call}: {}",
            stdout(&description)
        );
        assert!(
            stdout(&description).contains(&format!(r#""main_effects":["{effect}"]"#)),
            "{call}: {}",
            stdout(&description)
        );

        let denied = run(
            &["run", "prog.magilingua", "--allow", "none", "--json"],
            dir.path(),
        );
        assert_eq!(denied.status.code(), Some(1), "{call}: {}", stdout(&denied));
        assert!(
            stdout(&denied).contains(r#""code":"E0401""#),
            "{call}: {}",
            stdout(&denied)
        );
        assert!(
            stdout(&denied).contains(&format!("effect `{effect}` is denied")),
            "{call}: {}",
            stdout(&denied)
        );

        let granted = run(
            &["run", "prog.magilingua", "--allow", effect, "--json"],
            dir.path(),
        );
        assert!(granted.status.success(), "{call}: {}", stdout(&granted));
    }
}

#[test]
fn denied_builtin_traps_before_evaluating_its_arguments() {
    let (_, output) = run_src(
        "denied-args",
        "fn main() { print(panic(\"argument was evaluated\")) }\n",
        &["--allow", "none", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains(r#""code":"E0401""#),
        "{}",
        stdout(&output)
    );
}

#[test]
fn contract_phase_does_not_pollute_body() {
    // Regression for checker phase context: after checking a pure
    // contract, body checking must see in_contract=false again, or
    // effectful builtins in the body are falsely rejected (E0402).
    let dir = TempDir::new("contract-body");
    let file = dir.write(
        "prog.magilingua",
        "fn noisy(n: Int) -> Int effects(io) requires(n > 0) {\n print(\"x\")\n n\n}\nfn main() { print(str(noisy(1))) }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "x\n1\n");
}

#[test]
fn requires_contract_traps() {
    let (_dir, output) = run_src(
        "requires",
        "fn half(a: Int, b: Int) -> Int requires(b != 0) { a / b }\nfn main() { print(str(half(4, 0))) }\n",
        &["--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0501\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn ensures_contract_traps() {
    let (_dir, output) = run_src(
        "ensures",
        "fn neg(x: Int) -> Int ensures(result > 0) { -x }\nfn main() { print(str(neg(5))) }\n",
        &["--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0502\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn overflow_traps_instead_of_wrapping() {
    let (_dir, output) = run_src(
        "overflow",
        "fn main() { print(str(9223372036854775807 + 1)) }\n",
        &["--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0601\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn division_by_zero_traps() {
    let (_dir, output) = run_src("divzero", "fn main() { print(str(1 / 0)) }\n", &["--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0602\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn step_budget_traps_infinite_loops() {
    let (_dir, output) = run_src(
        "budget",
        "fn main() {\n let mut i = 0\n while true { i = i + 1 }\n}\n",
        &["--json", "--max-steps", "1000"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0701\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn call_depth_traps_runaway_recursion() {
    let (_dir, output) = run_src(
        "depth",
        "fn dive(n: Int) -> Int { dive(n + 1) }\nfn main() { print(str(dive(0))) }\n",
        &["--json", "--max-depth", "32"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0702\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn filesystem_is_sandboxed() {
    let dir = TempDir::new("fs");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let r = read_file(\"../secret.txt\")\n match r {\n  Result.Ok(_) => print(\"read\"),\n  Result.Err(_) => print(\"err\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0703\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn filesystem_roundtrip_inside_root() {
    let dir = TempDir::new("fsok");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let w = write_file(\"out.txt\", \"contents\")\n match w {\n  Result.Ok(_) => {\n   let r = read_file(\"out.txt\")\n   match r {\n    Result.Ok(s) => print(s),\n    Result.Err(e) => print(f\"err {e}\"),\n   }\n  },\n  Result.Err(e) => print(f\"err {e}\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "contents\n");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
        "contents"
    );
}

#[test]
fn enums_and_match_work() {
    let (_dir, output) = run_src(
        "enums",
        "enum Shape { Circle(Float), Rect(Float, Float), Dot }\nfn area(s: Shape) -> Float {\n match s {\n  Shape.Circle(r) => 3.0 * r * r,\n  Shape.Rect(w, h) => w * h,\n  Shape.Dot => 0.0,\n }\n}\nfn main() { print(str(area(Shape.Rect(2.0, 3.0)))) }\n",
        &[],
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "6.0\n");
}

#[test]
fn try_operator_propagates() {
    let (_dir, output) = run_src(
        "tryop",
        "fn parse_it(s: Str) -> Result<Int, Str> {\n match parse_int(s) {\n  Option.Some(v) => Result.Ok(v),\n  Option.None => Result.Err(\"bad\"),\n }\n}\nfn bump(s: Str) -> Result<Int, Str> { Result.Ok(parse_it(s)? + 1) }\nfn main() {\n match bump(\"41\") {\n  Result.Ok(v) => print(str(v)),\n  Result.Err(e) => print(f\"err {e}\"),\n }\n}\n",
        &[],
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "42\n");
}

#[test]
fn maps_and_lists_work() {
    let (_dir, output) = run_src(
        "collections",
        "fn main() {\n let mut xs = [1, 2]\n push(xs, 3)\n assert_eq(len(xs), 3)\n assert_eq(pop(xs), Option.Some(3))\n let mut m = [\"a\": 1]\n set(m, \"b\", 2)\n assert_eq(join(keys(m), \",\"), \"a,b\")\n match get(m, \"a\") {\n  Option.Some(v) => print(str(v)),\n  Option.None => print(\"missing\"),\n }\n}\n",
        &[],
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "1\n");
}

#[test]
fn rand_is_deterministic_per_seed() {
    let src = "fn main() { print(str(rand_int(0, 1000000))) }\n";
    let mut outputs = Vec::new();
    for _ in 0..2 {
        let (_dir, output) = run_src("rand", src, &["--allow", "io,rand", "--seed", "42"]);
        assert!(output.status.success());
        outputs.push(stdout(&output));
    }
    assert_eq!(outputs[0], outputs[1]);
    let value: i64 = outputs[0].trim().parse().unwrap();
    assert!((0..1000000).contains(&value));
}

#[test]
fn test_command_grants_all_effects_by_default() {
    // Policy defaults have one home (main::build_policy over
    // Policy::default): run grants io only (pinned by
    // runtime_policy_denies_effects), test grants every effect —
    // here the time and rand effects, which run mode would deny.
    let dir = TempDir::new("test-policy");
    let file = dir.write(
        "prog.magilingua",
        "test \"effects granted\" {\n assert(clock_ms() >= 0)\n assert(rand_int(0, 10) >= 0)\n}\n",
    );
    let output = run(&["test", file.to_str().unwrap(), "--json"], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("\"ok\":true"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn test_command_reports_results() {
    let dir = TempDir::new("tests");
    let file = dir.write(
        "prog.magilingua",
        "test \"passes\" { assert_eq(1 + 1, 2) }\ntest \"fails\" { assert(false) }\n",
    );
    let output = run(&["test", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"name\":\"passes\""), "got: {text}");
    assert!(text.contains("\"name\":\"fails\""), "got: {text}");
    assert!(text.contains("\"code\":\"E0503\""), "got: {text}");
}

#[test]
fn describe_hash_tracks_interface_only() {
    let dir = TempDir::new("describe");
    let a = dir.write("a.magilingua", "fn f(x: Int) -> Int { x + 1 }\n");
    let b = dir.write(
        "b.magilingua",
        "# a comment\nfn f(x: Int) -> Int { x + 1 }\n",
    );
    let c = dir.write("c.magilingua", "fn f(x: Str) -> Int { 1 }\n");
    let hash = |path: &Path| -> String {
        let output = run(&["describe", path.to_str().unwrap(), "--json"], dir.path());
        assert!(output.status.success());
        let text = stdout(&output);
        let start = text.find("\"interface_hash\":\"").unwrap() + "\"interface_hash\":\"".len();
        text[start..start + 16].to_string()
    };
    assert_eq!(hash(&a), hash(&b), "comments must not change the hash");
    assert_ne!(hash(&a), hash(&c), "signature changes must change the hash");
}

#[test]
fn describe_human_hash_matches_json_and_covers_aliases() {
    let dir = TempDir::new("describe-human");
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/contracts.magilingua");

    let json_out = run(
        &["describe", example.to_str().unwrap(), "--json"],
        dir.path(),
    );
    assert!(json_out.status.success());
    let json_text = stdout(&json_out);
    let start = json_text.find("\"interface_hash\":\"").unwrap() + "\"interface_hash\":\"".len();
    let json_hash = &json_text[start..start + 16];

    let human_out = run(&["describe", example.to_str().unwrap()], dir.path());
    assert!(human_out.status.success());
    let human = stdout(&human_out);
    let human_hash_line = human
        .lines()
        .find(|line| line.starts_with("interface_hash: "))
        .expect("human describe must print interface_hash");
    assert_eq!(
        &human_hash_line["interface_hash: ".len()..],
        json_hash,
        "both renderers must present the same interface hash"
    );
    // Sections the JSON form carries must not be missing from the
    // human form: the Account alias and both effect sets.
    assert!(
        human.contains("type Account = { balance: Int }"),
        "got: {human}"
    );
    assert!(human.contains("startup_effects: [io]"), "got: {human}");
    assert!(human.contains("main_effects: [io]"), "got: {human}");
}

#[test]
fn explain_known_and_unknown_codes() {
    let dir = TempDir::new("explain");
    let output = run(&["explain", "E0401"], dir.path());
    assert!(output.status.success());
    assert!(stdout(&output).contains("effect"));
    // E0315 is emitted by the checker for global constants that call
    // functions; it must explain (regression: it once had no entry).
    let output = run(&["explain", "E0315"], dir.path());
    assert!(output.status.success());
    assert!(stdout(&output).contains("global"));
    // E0001 was explained but never emitted; the catalogue dropped it,
    // so it now reports as unknown like any other non-code.
    let output = run(&["explain", "E0001", "--json"], dir.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(stdout(&output).contains("\"explanation\":null"));
    let output = run(&["explain", "E9999", "--json"], dir.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(stdout(&output).contains("\"explanation\":null"));
}

#[test]
fn long_flat_program_parses_without_depth_leak() {
    // Pins the parser's scoped depth guard: 250 sequential
    // statements must not accumulate depth. If the guard's
    // decrement is ever lost, this fails with a false E0208.
    let dir = TempDir::new("flat-program");
    let mut source = String::from("fn main() {\n let mut acc = 0\n");
    for _ in 0..250 {
        source.push_str(" acc = acc + 1\n");
    }
    source.push_str(" print(str(acc))\n}\n");
    let file = dir.write("prog.magilingua", &source);
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "250\n");
}

#[test]
fn block_scope_shadowing_does_not_leak() {
    // Pins the single executor's scope discipline: bindings made
    // inside a block frame must not leak into the enclosing scope
    // (removing exec_block's pop_scope flips the second print to 2).
    let dir = TempDir::new("block-scope");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let x = 1\n if true {\n  let x = 2\n  print(str(x))\n }\n print(str(x))\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "2\n1\n");
}

#[test]
fn loop_tail_break_and_continue_reach_the_loop() {
    // Regression (found by differential review of PR #12): on the old
    // dual-channel runtime, break/continue raised from a loop body's
    // tail expression never converted back to loop signals — valid,
    // checker-clean programs trapped E0606 (or silently broke the
    // outer loop). The single-channel executor propagates them.
    let dir = TempDir::new("loop-tail-break");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut i = 0\n while i < 10 {\n  i = i + 1\n  if i == 3 { break } else { print(str(i)) }\n }\n print(\"done\")\n print(str(i))\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "1\n2\ndone\n3\n");

    let file = dir.write(
        "prog2.magilingua",
        "fn main() {\n let mut i = 0\n while i < 5 {\n  i = i + 1\n  if i % 2 == 0 { continue } else { print(str(i)) }\n }\n print(\"done\")\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "1\n3\n5\ndone\n");
}

#[test]
fn nested_loop_tail_break_only_breaks_inner() {
    // Worst case of the same old bug: tail break in an inner loop
    // silently broke the OUTER loop on the old runtime.
    let dir = TempDir::new("loop-tail-nested");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut i = 0\n while i < 3 {\n  i = i + 1\n  let mut j = 0\n  while j < 10 {\n   j = j + 1\n   if j == 3 { break } else { print(str(j)) }\n  }\n  print(str(i))\n }\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "1\n2\n1\n1\n2\n2\n1\n2\n3\n");
}

#[test]
fn allocation_budget_traps_string_doubling() {
    let dir = TempDir::new("alloc-doubling");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut s = \"x\"\n let mut i = 0\n while i < 40 {\n  s = s + s\n  i = i + 1\n }\n print(str(len(s)))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--max-memory",
            "100000",
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0704\""), "got: {text}");
}

#[test]
fn allocation_budget_charges_printed_output() {
    // B1 regression: retained print output is charged by rendered
    // bytes — 300 prints of a 64KiB string must trap, not retain
    // ~19MB under a 140KB budget.
    let dir = TempDir::new("alloc-print");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut s = \"x\"\n let mut i = 0\n while i < 16 {\n  s = s + s\n  i = i + 1\n }\n let mut j = 0\n while j < 300 {\n  print(s)\n  j = j + 1\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--max-memory",
            "140000",
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(
        text.contains("\"code\":\"E0704\""),
        "got: {}",
        &text[..300.min(text.len())]
    );
}

#[test]
fn allocation_budget_charges_map_key_clones() {
    // B2 regression: string-key clones at insert sites charge key
    // bytes — 200 sets with a 64KiB key must trap, not allocate
    // ~13MB charged at 16/set.
    let dir = TempDir::new("alloc-key");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut s = \"x\"\n let mut i = 0\n while i < 16 {\n  s = s + s\n  i = i + 1\n }\n let mut m: Map<Str, Int> = [:]\n let mut j = 0\n while j < 200 {\n  set(m, s, j)\n  j = j + 1\n }\n print(\"done\")\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--max-memory",
            "1000000",
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(
        text.contains("\"code\":\"E0704\""),
        "got: {}",
        &text[..300.min(text.len())]
    );
}

#[test]
fn allocation_budget_charges_record_and_enum_constructors() {
    // B3: constructor containers charge overhead. Budget 40: the
    // record constructor charges 16 + 32 = 48 > 40 and must trap
    // AT the constructor (line 3). Without the ctor charge the
    // run traps later at print (line 4) — the span distinguishes.
    let dir = TempDir::new("alloc-ctor");
    let file = dir.write(
        "prog.magilingua",
        "type P = { x: Int }\nfn main() {\n let p = P(x: 1)\n print(str(p.x))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--max-memory",
            "40",
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0704\""), "got: {text}");
    assert!(
        text.contains("\"line\":3"),
        "trap must be at the constructor (line 3), got: {text}"
    );

    let file = dir.write(
        "prog2.magilingua",
        "enum T { Leaf(Int) }\nfn main() { print(str(T.Leaf(1))) }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--json", "--max-memory", "0"],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("\"code\":\"E0704\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn enum_clone_push_loop_completes_under_budget() {
    // B4 regression: enum clones are Rc bumps, so pushing the same
    // enum 5,000 times retains pointer bumps (~24 charged/push),
    // not a deep payload copy per push. Completes under 1MB.
    let dir = TempDir::new("alloc-enum-push");
    let file = dir.write(
        "prog.magilingua",
        "enum T { V(List<Int>) }\nfn main() {\n let e = T.V(range(0, 200))\n let mut xs = [e]\n let mut j = 0\n while j < 5000 {\n  push(xs, e)\n  j = j + 1\n }\n print(\"done\")\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--max-memory",
            "1000000",
        ],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("\"ok\":true"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn lazy_range_for_skips_materialization() {
    // `for i in range(...)` iterates lazily: a 100k sum completes
    // under a 1000-byte allocation budget that the materializing
    // range() builtin traps on (see the range-bomb test below).
    let dir = TempDir::new("lazy-range");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut total = 0\n for i in range(0, 100000) {\n  total = total + i\n }\n print(str(total))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--max-memory",
            "1000",
            "--max-steps",
            "100000000",
        ],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "4999950000\n");
}

#[test]
fn lazy_range_early_break_matches_materialized() {
    let dir = TempDir::new("lazy-break");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n for i in range(0, 100) {\n  if i == 3 { break }\n  print(str(i))\n }\n print(\"done\")\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "0\n1\n2\ndone\n");
}

#[test]
fn allocation_budget_traps_range_materialization() {
    let dir = TempDir::new("alloc-range");
    let file = dir.write(
        "prog.magilingua",
        "fn main() { print(str(len(range(0, 1000000)))) }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--json", "--max-memory=1000"],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0704\""), "got: {text}");
}

#[test]
fn deep_equality_traps_e0607() {
    let dir = TempDir::new("deep-eq");
    let file = dir.write(
        "prog.magilingua",
        "enum T { Leaf(Int), Node(T) }\nfn main() {\n let mut a = T.Leaf(0)\n let mut b = T.Leaf(0)\n let mut i = 0\n while i < 600 {\n  a = T.Node(a)\n  b = T.Node(b)\n  i = i + 1\n }\n print(str(a == b))\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap(), "--json"], dir.path());
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(
        text.contains("\"code\":\"E0607\""),
        "deep equality must trap E0607, got: {text}"
    );
}

#[test]
fn fmt_is_idempotent_and_checkable() {
    let dir = TempDir::new("fmt");
    let file = dir.write(
        "prog.magilingua",
        "fn   main( ) {\nlet x=1+2\nprint( str(x) )\n}\n",
    );
    let output = run(&["fmt", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    let formatted = stdout(&output);
    assert!(formatted.contains("let x = 1 + 2"), "got: {formatted}");
    let again = dir.write("prog2.magilingua", &formatted);
    let output2 = run(&["fmt", again.to_str().unwrap()], dir.path());
    assert_eq!(formatted, stdout(&output2));
    let output3 = run(&["fmt", "--check", again.to_str().unwrap()], dir.path());
    assert!(output3.status.success(), "formatted file must pass --check");
}

#[test]
fn fmt_keeps_trailing_and_body_comments_in_place() {
    // Own-line comments stay on their own line at the following
    // construct's indentation (including inside bodies); a
    // trailing comment stays trailing its statement or item.
    // (The `fn main() { # ...` comment trails the brace line the
    // formatter does not model, so it lands as an own-line
    // comment before the first statement — preserved, never lost.)
    let dir = TempDir::new("fmt-comments");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "# header comment\n",
            "fn main() { # fn line\n",
            "    # explain next line\n",
            "    print(\"hi\") # trailing stmt\n",
            "    # trailing body comment\n",
            "}\n",
            "fn helper() { } # after helper\n",
        ),
    );
    let output = run(&["fmt", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    let formatted = stdout(&output);
    let expected = concat!(
        "# header comment\n",
        "fn main() {\n",
        "    # fn line\n",
        "    # explain next line\n",
        "    print(\"hi\")  # trailing stmt\n",
        "    # trailing body comment\n",
        "}\n",
        "\n",
        "fn helper() {}  # after helper\n",
    );
    assert_eq!(formatted, expected);
    // Idempotent: formatting the output changes nothing.
    let again = dir.write("prog2.magilingua", &formatted);
    let output2 = run(&["fmt", again.to_str().unwrap()], dir.path());
    assert_eq!(formatted, stdout(&output2));
}

#[test]
fn fmt_keeps_nested_tail_and_empty_block_comments() {
    let dir = TempDir::new("fmt-comments-nested");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn f(n: Int) -> Int {\n",
            "    if n > 0 { # inner\n",
            "        return 1 # one\n",
            "    }\n",
            "    # before tail\n",
            "    n # tail comment\n",
            "}\n",
            "fn e() { # c in empty\n",
            "}\n",
            "fn main() { print(str(f(1))) }\n",
        ),
    );
    let output = run(&["fmt", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    let formatted = stdout(&output);
    let expected = concat!(
        "fn f(n: Int) -> Int {\n",
        "    if n > 0 {\n",
        "        # inner\n",
        "        return 1  # one\n",
        "    }\n",
        "    # before tail\n",
        "    n  # tail comment\n",
        "}\n",
        "\n",
        "fn e() {\n",
        "    # c in empty\n",
        "}\n",
        "\n",
        "fn main() {\n",
        "    print(str(f(1)))\n",
        "}\n",
    );
    assert_eq!(formatted, expected);
    let again = dir.write("prog2.magilingua", &formatted);
    let output2 = run(&["fmt", again.to_str().unwrap()], dir.path());
    assert_eq!(formatted, stdout(&output2));
}

#[test]
fn records_via_alias_work() {
    let (_dir, output) = run_src(
        "records",
        "type Point = { x: Int, y: Int }\nfn dist2(p: Point) -> Int { p.x * p.x + p.y * p.y }\nfn main() { print(str(dist2(Point(x: 3, y: 4)))) }\n",
        &[],
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "25\n");
}

#[cfg(unix)]
#[test]
fn symlink_escape_is_denied() {
    let dir = TempDir::new("symlink");
    let outside = TempDir::new("outside");
    let secret = outside.write("secret.txt", "top secret\n");
    std::os::unix::fs::symlink(&secret, dir.path().join("link.txt")).unwrap();
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let r = read_file(\"link.txt\")\n match r {\n  Result.Ok(_) => print(\"leaked\"),\n  Result.Err(_) => print(\"err\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0703\""), "got: {text}");
    assert!(!text.contains("top secret"), "secret must not leak: {text}");
}

#[cfg(unix)]
#[test]
fn intermediate_symlink_dir_escape_is_denied() {
    let dir = TempDir::new("symlink-dir");
    let outside = TempDir::new("outside-dir");
    let secret = outside.write("secret.txt", "top secret\n");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("linkdir")).unwrap();
    let _ = &secret;
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let r = read_file(\"linkdir/secret.txt\")\n match r {\n  Result.Ok(_) => print(\"leaked\"),\n  Result.Err(_) => print(\"err\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0703\""), "got: {text}");
    assert!(!text.contains("top secret"), "secret must not leak: {text}");
}

#[cfg(unix)]
#[test]
fn final_symlink_write_is_denied_and_target_untouched() {
    let dir = TempDir::new("symlink-write");
    let outside = TempDir::new("outside-write");
    let victim = outside.write("victim.txt", "original\n");
    std::os::unix::fs::symlink(&victim, dir.path().join("target.txt")).unwrap();
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let w = write_file(\"target.txt\", \"pwned\")\n match w {\n  Result.Ok(_) => print(\"written\"),\n  Result.Err(_) => print(\"err\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0703\""), "got: {text}");
    assert!(!text.contains("written"), "write must not succeed: {text}");
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "original\n",
        "outside-root target must be untouched"
    );
}

#[cfg(unix)]
#[test]
fn dangling_symlink_write_is_denied() {
    let dir = TempDir::new("symlink-dangle");
    let outside = TempDir::new("outside-dangle");
    let target = outside.path().join("newfile.txt");
    std::os::unix::fs::symlink(&target, dir.path().join("link.txt")).unwrap();
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let w = write_file(\"link.txt\", \"pwned\")\n match w {\n  Result.Ok(_) => print(\"written\"),\n  Result.Err(_) => print(\"err\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0703\""), "got: {text}");
    assert!(
        !target.exists(),
        "dangling symlink target outside the root must not be created"
    );
}

#[cfg(unix)]
#[test]
fn intermediate_symlink_write_is_denied() {
    let dir = TempDir::new("symlink-dir-write");
    let outside = TempDir::new("outside-dir-write");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("linkdir")).unwrap();
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let w = write_file(\"linkdir/evil.txt\", \"pwned\")\n match w {\n  Result.Ok(_) => print(\"written\"),\n  Result.Err(_) => print(\"err\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("\"code\":\"E0703\""), "got: {text}");
    assert!(
        !outside.path().join("evil.txt").exists(),
        "no file may be created outside the root through a symlinked dir"
    );
}

#[test]
fn nested_write_creates_directories_inside_root() {
    let dir = TempDir::new("nested-write");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let w = write_file(\"a/b/c/out.txt\", \"deep\")\n match w {\n  Result.Ok(_) => {\n   let r = read_file(\"a/b/c/out.txt\")\n   match r {\n    Result.Ok(s) => print(s),\n    Result.Err(e) => print(f\"err {e}\"),\n   }\n  },\n  Result.Err(e) => print(f\"err {e}\"),\n }\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "deep\n");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a/b/c/out.txt")).unwrap(),
        "deep"
    );
}

#[test]
fn float_literal_survives_formatting() {
    // Integral floats >= 1e16 must format back as Float literals,
    // not bore integer literals (regression: Display dropped the
    // '.'/exponent, so fmt changed the program's types).
    let dir = TempDir::new("float-fmt");
    let file = dir.write("prog.magilingua", "fn main() { print(str(1e16)) }\n");
    let formatted_out = run(&["fmt", file.to_str().unwrap()], dir.path());
    assert!(formatted_out.status.success());
    let formatted = stdout(&formatted_out);
    assert!(formatted.contains(".0"), "got: {formatted}");
    let reformatted = dir.write("prog2.magilingua", &formatted);
    let run_out = run(&["run", reformatted.to_str().unwrap()], dir.path());
    assert!(
        run_out.status.success(),
        "formatted program must still typecheck/run, got: {}",
        stdout(&run_out)
    );
    assert!(stdout(&run_out).contains(".0"), "got: {}", stdout(&run_out));
}

#[test]
fn deep_enum_print_is_bounded() {
    // Rendering a 600-deep value must elide past the depth bound
    // (512, mirroring E0607) instead of recursing unbounded — the
    // old twin traversals stack-overflowed on sufficiently deep
    // values reachable from ordinary print/str/interpolation.
    let dir = TempDir::new("deep-print");
    let file = dir.write(
        "prog.magilingua",
        "enum T { Leaf(Int), Node(T) }\nfn main() {\n let mut a = T.Leaf(0)\n let mut i = 0\n while i < 600 {\n  a = T.Node(a)\n  i = i + 1\n }\n print(str(a))\n print(\"done\")\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains('…'), "deep render must elide: {text:.100}");
    assert!(text.ends_with("done\n"), "got: {text:.100}");
    assert!(!text.contains("Leaf"), "leaf past the bound must be elided");
}

#[test]
fn deep_temporary_discards_teardown_completes() {
    // A uniquely-owned deep temporary discarded without ever being
    // bound (statement result, scrutinee, container replacement)
    // must flatten-drop via Value's Drop impl, not recurse.
    let dir = TempDir::new("deep-temp-discard");
    let file = dir.write(
        "prog.magilingua",
        "enum T { Leaf(Int), Node(T) }\nfn build() -> T {\n let mut a = T.Leaf(0)\n let mut i = 0\n while i < 30000 {\n  a = T.Node(a)\n  i = i + 1\n }\n a\n}\nfn main() {\n build()\n match build() {\n  T.Node(_) => print(\"match-ok\"),\n  T.Leaf(_) => print(\"leaf\"),\n }\n let mut xs = [build()]\n xs[0] = T.Leaf(0)\n print(\"done\")\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output).chars().take(120).collect::<String>(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "match-ok\ndone\n");
}

#[test]
fn vm_engine_matches_tree_on_broad_program() {
    // The bytecode VM (--engine vm) must produce identical output
    // to the tree walker on a program exercising loops, match with
    // guards, `?`, contracts, enums, and records.
    let dir = TempDir::new("vm-broad");
    let src = concat!(
        "enum Shape { Circle(Int), Rect(Int, Int) }\n",
        "type Point = { x: Int, y: Int }\n",
        "fn area(s: Shape) -> Int {\n",
        "    match s {\n",
        "        Shape.Circle(r) => r * r,\n",
        "        Shape.Rect(w, h) => w * h,\n",
        "    }\n",
        "}\n",
        "fn half(x: Int) -> Result<Int, Str>\n",
        "    requires x >= 0\n",
        "{\n",
        "    if x % 2 == 0 { Ok(x / 2) } else { Err(\"odd\") }\n",
        "}\n",
        "fn run_it() -> Result<Int, Str> {\n",
        "    let p = Point(x: 3, y: 4)\n",
        "    let mut total = p.x + p.y\n",
        "    for i in range(0, 4) {\n",
        "        total = total + half(i * 2)?\n",
        "    }\n",
        "    Ok(total + area(Shape.Circle(2)))\n",
        "}\n",
        "fn main() {\n",
        "    match run_it() {\n",
        "        Result.Ok(v) => print(str(v)),\n",
        "        Result.Err(e) => print(f\"err {e}\"),\n",
        "    }\n",
        "}\n",
    );
    let file = dir.write("prog.magilingua", src);
    let tree = run(&["run", file.to_str().unwrap()], dir.path());
    let vm = run(
        &["run", file.to_str().unwrap(), "--engine", "vm"],
        dir.path(),
    );
    assert!(tree.status.success(), "tree: {}", stdout(&tree));
    assert!(vm.status.success(), "vm: {}", stdout(&vm));
    assert_eq!(stdout(&vm), "17\n");
    assert_eq!(stdout(&vm), stdout(&tree));
}

#[test]
fn vm_engine_lazy_range_skips_materialization() {
    let dir = TempDir::new("vm-lazy");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut total = 0\n for i in range(0, 100000) {\n  total = total + i\n }\n print(str(total))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "vm",
            "--max-memory",
            "1000",
            "--max-steps",
            "100000000",
        ],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "4999950000\n");
}

#[test]
fn vm_engine_allocation_charges_match_tree() {
    // The materializing range() builtin charges identically under
    // both engines: same trap code, message (incl. charged bytes),
    // and span in JSON mode.
    let dir = TempDir::new("vm-alloc");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n print(str(len(range(0, 1000000))))\n}\n",
    );
    let tree = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--json",
            "--max-memory",
            "1000",
        ],
        dir.path(),
    );
    let vm = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "vm",
            "--json",
            "--max-memory",
            "1000",
        ],
        dir.path(),
    );
    assert!(!tree.status.success());
    assert!(!vm.status.success());
    assert_eq!(stdout(&vm), stdout(&tree));
    assert!(stdout(&vm).contains("E0704"), "got: {}", stdout(&vm));
}

#[test]
fn vm_engine_step_and_depth_budgets_trap() {
    let dir = TempDir::new("vm-budgets");
    let file = dir.write(
        "prog.magilingua",
        "fn dive(n: Int) -> Int { dive(n + 1) }\nfn main() { print(str(dive(0))) }\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "vm",
            "--max-depth",
            "10",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0702"),
        "got: {}",
        stdout(&output)
    );

    let file2 = dir.write(
        "loop.magilingua",
        "fn main() {\n let mut i = 0\n while true { i = i + 1 }\n}\n",
    );
    let output = run(
        &[
            "run",
            file2.to_str().unwrap(),
            "--engine",
            "vm",
            "--max-steps",
            "1000",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0701"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn vm_engine_test_subcommand() {
    let dir = TempDir::new("vm-test");
    let file = dir.write(
        "prog.magilingua",
        "fn add(a: Int, b: Int) -> Int { a + b }\ntest \"adds\" {\n assert_eq(add(2, 3), 5)\n}\n",
    );
    let output = run(
        &["test", file.to_str().unwrap(), "--engine", "vm"],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout(&output).contains("adds"), "got: {}", stdout(&output));
}

#[test]
fn vm_engine_contract_escapes_propagate() {
    // `?` inside requires/ensures propagates Control::Return out
    // through the caller (tree semantics): the caller's body is
    // abandoned. Both engines print only "before".
    let dir = TempDir::new("vm-contract-escapes");
    let requires_src = concat!(
        "fn inner(x: Int) -> Result<Int, Str> {\n",
        "    if x == 1 { Ok(x) } else { Err(\"bad\") }\n",
        "}\n",
        "fn guarded(x: Int) -> Result<Int, Str>\n",
        "    requires inner(x)? == 1\n",
        "{\n",
        "    Ok(x * 10)\n",
        "}\n",
        "fn main() {\n",
        "    print(\"before\")\n",
        "    match guarded(2) {\n",
        "        Result.Ok(v) => print(str(v)),\n",
        "        Result.Err(e) => print(f\"err {e}\"),\n",
        "    }\n",
        "    print(\"after\")\n",
        "}\n",
    );
    let file = dir.write("requires.magilingua", requires_src);
    for engine in ["tree", "vm"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(stdout(&output), "before\n", "{engine}");
    }

    let ensures_src = concat!(
        "fn probe(x: Int) -> Result<Int, Str> {\n",
        "    if x >= 0 { Ok(x) } else { Err(\"from-probe\") }\n",
        "}\n",
        "fn outer(x: Int) -> Result<Int, Str>\n",
        "    ensures probe(x)? >= 0\n",
        "{\n",
        "    Ok(x)\n",
        "}\n",
        "fn main() {\n",
        "    print(\"before\")\n",
        "    match outer(-5) {\n",
        "        Result.Ok(v) => print(f\"ok {v}\"),\n",
        "        Result.Err(e) => print(f\"err {e}\"),\n",
        "    }\n",
        "    print(\"after\")\n",
        "}\n",
    );
    let file = dir.write("ensures.magilingua", ensures_src);
    for engine in ["tree", "vm"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(stdout(&output), "before\n", "{engine}");
    }
}

#[test]
fn vm_engine_break_continue_stack_residue() {
    // break from a nested expression with pending operands must
    // not corrupt the enclosing expression's stack slots.
    let dir = TempDir::new("vm-loop-residue");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let v = 500 + {\n",
            "  let mut i = 0\n",
            "  while i < 3 {\n",
            "   let xs = [1, { break }]\n",
            "   i = i + 1\n",
            "  }\n",
            "  42\n",
            " }\n",
            " print(str(v))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(stdout(&output), "542\n", "{engine}");
    }
}

#[test]
fn vm_engine_enum_variants_named_like_ctors() {
    // Enum variants named Some/None/Ok/Err match by variant name
    // (tree matcher dispatches on value shape first).
    let dir = TempDir::new("vm-enum-ctor-names");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum F { None, Ok(Int), Err(Str), Val }\n",
            "fn g(f: F) -> Str {\n",
            "    match f {\n",
            "        F.None => \"none-var\",\n",
            "        F.Ok(v) => f\"ok-var {v}\",\n",
            "        F.Err(e) => f\"err-var {e}\",\n",
            "        F.Val => \"val\",\n",
            "    }\n",
            "}\n",
            "fn main() {\n",
            "    print(g(F.None))\n",
            "    print(g(F.Ok(3)))\n",
            "    print(g(F.Err(\"boom\")))\n",
            "    print(g(F.Val))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "vm"],
        dir.path(),
    );
    assert!(output.status.success(), "vm: {}", stdout(&output));
    assert_eq!(stdout(&output), "none-var\nok-var 3\nerr-var boom\nval\n");
}

#[test]
fn vm_engine_ctor_named_variant_arities() {
    // Ctor-named enum variants whose payload arity differs from
    // the builtin ctor arity (Some/Ok with 2 payloads, Ok with
    // none) dispatch on value shape like the tree matcher; the
    // pattern must not poison compilation of the whole program.
    let dir = TempDir::new("vm-ctor-arities");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum E { Some(Int, Int), Ok, Err(Int), Other }\n",
            "fn f(e: E) -> Str {\n",
            "    match e {\n",
            "        E.Some(a, b) => f\"pair {a + b}\",\n",
            "        E.Ok => \"ok-zero\",\n",
            "        E.Err(n) => f\"err {n}\",\n",
            "        E.Other => \"other\",\n",
            "    }\n",
            "}\n",
            "fn dead() -> Int {\n",
            "    match E.Some(1, 2) {\n",
            "        E.Some(a, b) => a + b,\n",
            "        _ => 0,\n",
            "    }\n",
            "}\n",
            "fn main() {\n",
            "    print(f(E.Some(3, 4)))\n",
            "    print(f(E.Ok))\n",
            "    print(f(E.Err(5)))\n",
            "    print(f(E.Other))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(
            stdout(&output),
            "pair 7\nok-zero\nerr 5\nother\n",
            "{engine}"
        );
    }
}

#[test]
fn vm_engine_unit_variant_path_is_uncharged() {
    // `let s = Shape.Dot` (path form) charges nothing in the tree
    // walker; the VM must match byte-for-byte in JSON at tiny
    // budgets.
    let dir = TempDir::new("vm-unit-variant");
    let file = dir.write(
        "prog.magilingua",
        "enum Shape { Dot, Circle(Int) }\nfn main() {\n let s = Shape.Dot\n print(str(s))\n print(\"dot\")\n}\n",
    );
    for budget in ["0", "10", "24", "100"] {
        let tree = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        let vm = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "vm",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(stdout(&vm), stdout(&tree), "budget {budget}");
        assert_eq!(
            vm.status.success(),
            tree.status.success(),
            "budget {budget}"
        );
    }
}

#[test]
fn vm_engine_test_depth_not_counted() {
    // Test bodies do not consume call depth in either engine:
    // --max-depth 1 still allows a test to call one function.
    let dir = TempDir::new("vm-test-depth");
    let file = dir.write(
        "prog.magilingua",
        "fn one() -> Int { 1 }\ntest \"t\" {\n assert_eq(one(), 1)\n}\n",
    );
    for engine in ["tree", "vm"] {
        let output = run(
            &[
                "test",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--max-depth",
                "1",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn import_basic_both_engines() {
    let dir = TempDir::new("import-basic");
    dir.write(
        "lib.magilingua",
        "fn helper() -> Int { 41 }\nlet bonus = 1\n",
    );
    let file = dir.write(
        "main.magilingua",
        "import \"lib.magilingua\"\nfn main() {\n print(str(helper() + bonus))\n}\n",
    );
    for engine in ["tree", "vm"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(stdout(&output), "42\n", "{engine}");
    }
}

#[test]
fn import_nested_and_diamond_dedupes() {
    // entry -> b -> d, entry -> c -> d: d is included once.
    let dir = TempDir::new("import-diamond");
    dir.write("d.magilingua", "fn base() -> Int { 40 }\n");
    dir.write(
        "b.magilingua",
        "import \"d.magilingua\"\nfn from_b() -> Int { base() + 1 }\n",
    );
    dir.write(
        "c.magilingua",
        "import \"d.magilingua\"\nfn from_c() -> Int { base() + 2 }\n",
    );
    let file = dir.write(
        "main.magilingua",
        "import \"b.magilingua\"\nimport \"c.magilingua\"\nfn main() {\n print(str(from_b() + from_c()))\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "83\n");
}

#[test]
fn import_cycle_errors() {
    let dir = TempDir::new("import-cycle");
    dir.write(
        "b.magilingua",
        "import \"a.magilingua\"\nfn x() -> Int { 1 }\n",
    );
    let file = dir.write(
        "a.magilingua",
        "import \"b.magilingua\"\nfn main() { print(\"a\") }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0317"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn import_missing_and_absolute_errors() {
    let dir = TempDir::new("import-missing");
    let missing = dir.write(
        "main.magilingua",
        "import \"nope.magilingua\"\nfn main() { print(\"x\") }\n",
    );
    let output = run(&["run", missing.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0318"),
        "got: {}",
        stdout(&output)
    );

    let absolute = dir.write(
        "abs.magilingua",
        "import \"/definitely/not/here.magilingua\"\nfn main() { print(\"x\") }\n",
    );
    let output = run(&["run", absolute.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0319"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn import_escape_rejected() {
    // The entry file lives in sub/; ../outside.magilingua exists
    // but is outside the entry directory tree.
    let dir = TempDir::new("import-escape");
    dir.write("outside.magilingua", "fn outside() -> Int { 1 }\n");
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    let file = dir.write(
        "sub/main.magilingua",
        "import \"../outside.magilingua\"\nfn main() { print(str(outside())) }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0319"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn import_diagnostic_attributed_to_imported_file() {
    let dir = TempDir::new("import-attribution");
    dir.write("bad.magilingua", "fn broken() -> Int { \"not an int\" }\n");
    let file = dir.write(
        "main.magilingua",
        "import \"bad.magilingua\"\nfn main() { print(str(broken())) }\n",
    );
    let human = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(!human.status.success());
    let human_out = stdout(&human);
    assert!(human_out.contains("E0308"), "got: {human_out}");
    assert!(
        human_out.contains("bad.magilingua:1:20"),
        "diagnostic must point into the imported file, got: {human_out}"
    );

    let json = run(&["run", file.to_str().unwrap(), "--json"], dir.path());
    let json_out = stdout(&json);
    assert!(json_out.contains("\"file\""), "got: {json_out}");
    assert!(json_out.contains("bad.magilingua"), "got: {json_out}");
    assert!(json_out.contains("\"line\":1"), "got: {json_out}");
    assert!(json_out.contains("\"col\":20"), "got: {json_out}");
}

#[test]
fn import_test_blocks_run() {
    let dir = TempDir::new("import-tests");
    dir.write(
        "lib.magilingua",
        "fn double(x: Int) -> Int { x * 2 }\ntest \"lib doubles\" {\n assert_eq(double(21), 42)\n}\n",
    );
    let file = dir.write(
        "main.magilingua",
        "import \"lib.magilingua\"\nfn main() { print(str(double(2))) }\n",
    );
    let output = run(&["test", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("lib doubles"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn import_duplicate_name_rejected() {
    let dir = TempDir::new("import-duplicate");
    dir.write("lib.magilingua", "fn helper() -> Int { 1 }\n");
    let file = dir.write(
        "main.magilingua",
        "import \"lib.magilingua\"\nfn helper() -> Int { 2 }\nfn main() { print(str(helper())) }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0204"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains("at byte"),
        "duplicate help must not cite virtual byte offsets: {}",
        stdout(&output)
    );
}

#[test]
fn import_splice_order_matters() {
    // Items splice at the import position: a global defined by
    // the import is visible only after it.
    let dir = TempDir::new("import-order");
    dir.write("base.magilingua", "let base = 40\n");
    let after = dir.write(
        "after.magilingua",
        "import \"base.magilingua\"\nlet derived = base + 2\nfn main() { print(str(derived)) }\n",
    );
    let output = run(&["run", after.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "42\n");

    let before = dir.write(
        "before.magilingua",
        "let derived = base + 2\nimport \"base.magilingua\"\nfn main() { print(str(derived)) }\n",
    );
    let output = run(&["run", before.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0301"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn fmt_formats_entry_file_only() {
    // The formatter sees the entry file (imports intact), never
    // the merged program.
    let dir = TempDir::new("import-fmt");
    dir.write("lib.magilingua", "fn helper() -> Int { 1 }\n");
    let file = dir.write(
        "main.magilingua",
        "import \"lib.magilingua\"\nfn main() { print(str(helper())) }\n",
    );
    let output = run(&["fmt", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    let out = stdout(&output);
    assert!(out.contains("import \"lib.magilingua\""), "got: {out}");
    assert!(out.contains("fn main()"), "got: {out}");
    assert!(
        !out.contains("fn helper"),
        "lib leaked into fmt output: {out}"
    );
}

#[test]
fn import_as_namespaces_colliding_names() {
    // `import "..." as lib` namespaces the file's declarations:
    // both files may define `helper`, and qualified references
    // (`lib.helper()`, `lib.Shape.Circle`, `lib.P` types,
    // `lib.origin` globals) resolve to the namespaced
    // declarations on every engine.
    let dir = TempDir::new("import-as-basic");
    dir.write(
        "lib.magilingua",
        concat!(
            "enum Shape { Circle(Int), Rect(Int, Int) }\n",
            "type P = { x: Int, y: Int }\n",
            "let origin = P(x: 0, y: 0)\n",
            "fn area(s: Shape) -> Int {\n",
            "    match s {\n",
            "        Shape.Circle(r) => 3 * r * r,\n",
            "        Shape.Rect(w, h) => w * h,\n",
            "    }\n",
            "}\n",
            "fn helper() -> Int { 40 }\n",
        ),
    );
    let file = dir.write(
        "main.magilingua",
        concat!(
            "import \"lib.magilingua\" as lib\n",
            "fn helper() -> Int { 1 }\n",
            "fn describe(s: lib.Shape) -> Str {\n",
            "    match s {\n",
            "        lib.Shape.Circle(r) => f\"circle r={r}\",\n",
            "        lib.Shape.Rect(w, h) => f\"rect {w}x{h}\",\n",
            "    }\n",
            "}\n",
            "fn main() {\n",
            "    print(str(helper() + lib.helper()))\n",
            "    print(str(lib.area(lib.Shape.Circle(2))))\n",
            "    print(str(lib.area(lib.Shape.Rect(3, 4))))\n",
            "    print(describe(lib.Shape.Rect(1, 2)))\n",
            "    let o: lib.P = lib.origin\n",
            "    print(str(o.x + o.y))\n",
            "    print(str(lib.origin == lib.P(x: 0, y: 0)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(
            stdout(&output),
            "41\n12\n12\nrect 1x2\n0\ntrue\n",
            "{engine}"
        );
    }
}

#[test]
fn import_as_nested_diamond_and_dual_alias() {
    // Nested `as` imports resolve through each file's own
    // aliases; a diamond under the same alias loads once;
    // the same file under two aliases loads as two namespaces.
    let dir = TempDir::new("import-as-nested");
    dir.write("b.magilingua", "fn val() -> Int { 20 }\n");
    dir.write(
        "a.magilingua",
        concat!(
            "import \"b.magilingua\" as b\n",
            "fn val() -> Int { b.val() + 1 }\n",
            "fn shadow(helper: Int) -> Int { helper }\n",
        ),
    );
    let file = dir.write(
        "main.magilingua",
        concat!(
            "import \"a.magilingua\" as a\n",
            "import \"b.magilingua\" as b\n",
            "fn main() {\n",
            "    print(str(a.val()))\n",
            "    print(str(b.val()))\n",
            "    print(str(a.shadow(7)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "native"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "nested/{engine}: {}",
            stdout(&output)
        );
        assert_eq!(stdout(&output), "21\n20\n7\n", "nested/{engine}");
    }
    let dual = dir.write(
        "dual.magilingua",
        concat!(
            "import \"b.magilingua\" as x\n",
            "import \"b.magilingua\" as y\n",
            "fn main() { print(str(x.val() + y.val())) }\n",
        ),
    );
    let output = run(&["run", dual.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "dual: {}", stdout(&output));
    assert_eq!(stdout(&output), "40\n");
    // Plain splice and namespaced copies of one file coexist.
    let plain = dir.write(
        "plain.magilingua",
        concat!(
            "import \"b.magilingua\"\n",
            "import \"b.magilingua\" as b\n",
            "fn main() { print(str(val() + b.val())) }\n",
        ),
    );
    let output = run(
        &["run", plain.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "plain+as: {}", stdout(&output));
    assert_eq!(stdout(&output), "40\n");
}

#[test]
fn import_as_shadowing_and_unqualified_rejection() {
    // A local binding named like an alias shadows it (the
    // rewrite is scope-aware); params shadow own declarations.
    // An unqualified reference to a namespaced declaration is
    // an unknown name — qualification is required.
    let dir = TempDir::new("import-as-shadow");
    dir.write(
        "lib.magilingua",
        concat!(
            "fn val() -> Int { 20 }\n",
            "fn helper() -> Int { 40 }\n",
            "fn pick(helper: Int) -> Int { helper }\n",
        ),
    );
    let file = dir.write(
        "main.magilingua",
        concat!(
            "import \"lib.magilingua\" as lib\n",
            "fn main() {\n",
            "    let lib = 5\n",
            "    print(str(lib))\n",
            "    print(str(b_val()))\n",
            "}\n",
            "fn b_val() -> Int { 3 }\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "shadow: {}", stdout(&output));
    assert_eq!(stdout(&output), "5\n3\n");

    // A parameter named like an own-segment declaration
    // shadows it: `helper` in the body is the parameter.
    let param_file = dir.write(
        "param.magilingua",
        concat!(
            "import \"lib.magilingua\" as lib\n",
            "fn main() { print(str(lib.pick(5))) }\n",
        ),
    );
    for engine in ["tree", "native"] {
        let output = run(
            &["run", param_file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "param/{engine}: {}",
            stdout(&output)
        );
        assert_eq!(stdout(&output), "5\n", "param/{engine}");
    }

    let unqual = dir.write(
        "unqual.magilingua",
        concat!(
            "import \"lib.magilingua\" as lib\n",
            "fn main() { print(str(val())) }\n",
        ),
    );
    let output = run(&["run", unqual.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0301") && stdout(&output).contains("unknown function `val`"),
        "unqualified reference must be rejected by name: {}",
        stdout(&output)
    );
}

#[test]
fn import_as_describe_and_fmt() {
    // Describe shows qualified names; the formatter round-trips
    // `import ... as` and dotted type names idempotently.
    let dir = TempDir::new("import-as-describe");
    dir.write(
        "lib.magilingua",
        "enum Shape { Circle(Int) }\nfn helper() -> Int { 40 }\n",
    );
    let file = dir.write(
        "main.magilingua",
        concat!(
            "import \"lib.magilingua\" as lib\n",
            "fn main() { print(str(lib.helper())) }\n",
        ),
    );
    let output = run(&["describe", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "describe: {}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("fn lib.helper()"), "describe: {text}");
    assert!(text.contains("enum lib.Shape"), "describe: {text}");

    let output = run(&["fmt", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "fmt: {}", stdout(&output));
    let formatted = stdout(&output);
    assert!(
        formatted.contains("import \"lib.magilingua\" as lib"),
        "fmt: {formatted}"
    );
    let again = dir.write("main2.magilingua", &formatted);
    let output2 = run(&["fmt", again.to_str().unwrap()], dir.path());
    assert_eq!(formatted, stdout(&output2), "fmt must be idempotent");
}

#[test]
fn import_doc_comments_stay_in_their_file() {
    // Doc attachment is per-file: the entry's doc comment after
    // the import belongs to the entry fn, not the imported one.
    let dir = TempDir::new("import-docs");
    dir.write(
        "lib.magilingua",
        "## lib helper doc\nfn helper() -> Int { 41 }\n",
    );
    let file = dir.write(
        "main.magilingua",
        "import \"lib.magilingua\"\n## main doc here\nfn main() { print(str(helper())) }\n",
    );
    let output = run(&["describe", file.to_str().unwrap(), "--json"], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    let out = stdout(&output);
    let helper_at = out.find("\"name\":\"helper\"").expect("helper in describe");
    let lib_doc_at = out.find("lib helper doc").expect("lib doc present");
    let main_at = out.find("\"name\":\"main\"").expect("main in describe");
    let main_doc_at = out.find("main doc here").expect("main doc present");
    assert!(
        helper_at < lib_doc_at && lib_doc_at < main_at && main_at < main_doc_at,
        "docs misattached: {out}"
    );
}

#[test]
fn import_newline_before_path() {
    let dir = TempDir::new("import-newline");
    dir.write("lib.magilingua", "fn helper() -> Int { 7 }\n");
    let file = dir.write(
        "main.magilingua",
        "import\n    \"lib.magilingua\"\nfn main() { print(str(helper())) }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "7\n");
}

#[cfg(unix)]
#[test]
fn import_symlink_escape_rejected() {
    // A symlink inside the entry tree pointing outside it must
    // not smuggle outside code in.
    let dir = TempDir::new("import-symlink-escape");
    dir.write("outside.magilingua", "fn outside() -> Int { 1337 }\n");
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("outside.magilingua"),
        dir.path().join("sub").join("link.magilingua"),
    )
    .unwrap();
    let file = dir.write(
        "sub/main.magilingua",
        "import \"link.magilingua\"\nfn main() { print(str(outside())) }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0319"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains("1337"),
        "got: {}",
        stdout(&output)
    );
}

#[cfg(unix)]
#[test]
fn import_symlink_inside_root_allowed() {
    // Symlinks whose canonical target stays inside the entry
    // tree resolve normally (and dedupe against the real path).
    let dir = TempDir::new("import-symlink-inside");
    dir.write("real.magilingua", "fn helper() -> Int { 9 }\n");
    std::os::unix::fs::symlink(
        dir.path().join("real.magilingua"),
        dir.path().join("alias.magilingua"),
    )
    .unwrap();
    let file = dir.write(
        "main.magilingua",
        "import \"alias.magilingua\"\nimport \"real.magilingua\"\nfn main() { print(str(helper())) }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "9\n");
}

#[test]
fn doc_on_non_fn_does_not_pollute_same_named_fn() {
    // Docs surface only on functions; an alias/enum doc must
    // not become a same-named fn's doc (either order).
    let dir = TempDir::new("doc-collision");
    dir.write(
        "prog.magilingua",
        concat!(
            "## alias doc\n",
            "type Thing = { x: Int }\n",
            "fn Thing() -> Int { 1 }\n",
            "fn main() {}\n",
        ),
    );
    dir.write(
        "prog2.magilingua",
        concat!(
            "## fn first doc\n",
            "fn first() -> Int { 1 }\n",
            "## enum doc\n",
            "enum first { A }\n",
            "fn main() {}\n",
        ),
    );
    // Extract the doc field of the named function from describe
    // JSON (functions are emitted in name order).
    fn doc_of(out: &str, name: &str) -> String {
        let at = out
            .find(&format!("\"name\":\"{name}\""))
            .expect("fn listed");
        let doc_at = out[at..].find("\"doc\":").expect("doc field") + at;
        let rest = &out[doc_at..];
        let end = rest.find(',').expect("doc field end");
        rest[..end].to_string()
    }
    for (prog, name, expected) in [
        ("prog.magilingua", "Thing", "\"doc\":null"),
        ("prog2.magilingua", "first", "\"doc\":\"fn first doc\""),
    ] {
        let path = dir.path().join(prog);
        let output = run(&["describe", path.to_str().unwrap(), "--json"], dir.path());
        assert!(output.status.success(), "got: {}", stdout(&output));
        let out = stdout(&output);
        assert_eq!(doc_of(&out, name), expected, "{prog}: {out}");
    }
}

#[cfg(unix)]
#[test]
fn import_fifo_rejected_without_hanging() {
    let dir = TempDir::new("import-fifo");
    let fifo = dir.path().join("pipe.magilingua");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo available");
    assert!(status.success());
    let file = dir.write(
        "main.magilingua",
        "import \"pipe.magilingua\"\nfn main() { print(\"x\") }\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0318"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("not a regular file"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn fn_value_rejected_e0304() {
    // Documented rejection: named functions are not values.
    let (_dir, output) = run_src(
        "fn-value",
        "fn helper(x: Int) -> Int { x + 1 }\nfn main() {\n let f = helper\n print(str(f))\n}\n",
        &[],
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0304"), "got: {out}");
    assert!(out.contains("not a first-class value"), "got: {out}");
}

#[test]
fn builtin_value_rejected_e0304() {
    let (_dir, output) = run_src(
        "builtin-value",
        "fn main() {\n let f = len\n print(str(f))\n}\n",
        &[],
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0304"), "got: {out}");
    assert!(out.contains("builtin `len`"), "got: {out}");
}

#[test]
fn call_non_function_value_rejected_e0304() {
    // Calling a typed local/param/global is a clear E0304 (not
    // E0301 unknown function), and the binding counts as used.
    for (tag, src) in [
        (
            "call-local",
            "fn main() {\n let x = 5\n print(str(x(1)))\n}\n",
        ),
        (
            "call-param",
            "fn apply(g: Int) -> Int { g(1) }\nfn main() { print(str(apply(3))) }\n",
        ),
        ("call-global", "let g = 5\nfn main() { print(str(g())) }\n"),
    ] {
        let (_dir, output) = run_src(tag, src, &[]);
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        let out = stdout(&output);
        assert!(out.contains("E0304"), "{tag}: {out}");
        assert!(out.contains("not a function"), "{tag}: {out}");
        assert!(!out.contains("E0301"), "{tag}: {out}");
        assert!(!out.contains("unused binding"), "{tag}: {out}");
    }
}

#[test]
fn dotted_path_fn_value_rejections() {
    // Totality across path shapes: chain calls on values and
    // fn/builtin-rooted dotted paths reject as E0304 (never
    // E0301), with no spurious unused-binding warning.
    for (tag, src) in [
        (
            "chain-call",
            "type Inner = { f: Int }\ntype Outer = { r: Inner }\nfn main() {\n let s = Outer(r: Inner(f: 1))\n print(str(s.r.f()))\n}\n",
        ),
        (
            "fn-rooted-value",
            "fn helper() -> Int { 1 }\nfn main() { print(str(helper.x)) }\n",
        ),
        ("builtin-rooted-value", "fn main() { print(str(len.x)) }\n"),
        (
            "fn-rooted-call",
            "fn helper() -> Int { 1 }\nfn main() { print(str(helper.x())) }\n",
        ),
    ] {
        let (_dir, output) = run_src(tag, src, &[]);
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        let out = stdout(&output);
        assert!(out.contains("E0304"), "{tag}: {out}");
        assert!(!out.contains("E0301"), "{tag}: {out}");
        assert!(!out.contains("unused binding"), "{tag}: {out}");
    }

    // A local shadowing a builtin name reads as a value in
    // chain position: method-call wording (Pair parity), and
    // the binding counts as used.
    let (_dir, output) = run_src(
        "chain-shadow-call",
        "type Inner = { f: Int }\ntype Outer = { r: Inner }\nfn main() {\n let len = Outer(r: Inner(f: 1))\n print(str(len.r.f()))\n}\n",
        &[],
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0304"), "{out}");
    assert!(out.contains("method call `len.r.f`"), "{out}");
    assert!(!out.contains("unused binding"), "{out}");
}

#[test]
fn anonymous_fn_is_a_lambda_and_nested_named_fn_rejected() {
    // Anonymous `fn(...)` is a lambda literal (closures land
    // on tree/vm; native fails closed E0705). A *named* nested
    // function declaration remains a parse error.
    let (_dir, output) = run_src(
        "anon-fn",
        "fn main() {\n let f = fn(x: Int) -> Int { x + 1 }\n print(str(f(1)))\n}\n",
        &[],
    );
    assert!(output.status.success(), "anon-fn: {}", stdout(&output));
    assert_eq!(stdout(&output), "2\n");

    let (_dir, output) = run_src(
        "nested-fn",
        "fn main() {\n fn inner(x: Int) -> Int { x + 1 }\n print(str(inner(1)))\n}\n",
        &[],
    );
    assert!(!output.status.success(), "nested-fn must be rejected");
    let out = stdout(&output);
    assert!(out.contains("E0202"), "nested-fn: {out}");
}

#[test]
fn closures_higher_order_captures_and_equality() {
    // Higher-order helpers over closures, capture-by-value
    // snapshots, nested lambdas, closures in lists, display/
    // type labels, and site+value equality — identical on
    // tree/vm/native, identical output.
    let dir = TempDir::new("closures-basic");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn map_int(xs: List<Int>, f: fn(Int) -> Int) -> List<Int> {\n",
            "    let mut out: List<Int> = []\n",
            "    let mut i = 0\n",
            "    while i < len(xs) {\n",
            "        push(out, f(xs[i]))\n",
            "        i = i + 1\n",
            "    }\n",
            "    out\n",
            "}\n",
            "fn fold(xs: List<Int>, init: Int, f: fn(Int, Int) -> Int) -> Int {\n",
            "    let mut acc = init\n",
            "    let mut i = 0\n",
            "    while i < len(xs) {\n",
            "        acc = f(acc, xs[i])\n",
            "        i = i + 1\n",
            "    }\n",
            "    acc\n",
            "}\n",
            "fn main() {\n",
            "    print(str(map_int([1, 2, 3], fn(n: Int) -> Int { n * 10 })))\n",
            "    print(str(fold([1, 2, 3, 4], 0, fn(a: Int, b: Int) -> Int { a + b })))\n",
            "    let base = 100\n",
            "    let add_base = fn(n: Int) -> Int { base + n }\n",
            "    print(str(add_base(1)))\n",
            "    let mut total = 0\n",
            "    let bump = fn(n: Int) -> Int { n + total }\n",
            "    total = 5\n",
            "    print(str(bump(1)))\n",
            "    let mk = fn(x: Int) -> fn(Int) -> Int { fn(y: Int) -> Int { x + y } }\n",
            "    print(str(mk(10)(5)))\n",
            "    let fs = [add_base, bump]\n",
            "    print(str(fs[0](1)))\n",
            "    print(str(type_of(add_base)))\n",
            "    print(str(add_base))\n",
            "    print(str(add_base == add_base))\n",
            "    print(str(add_base == bump))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(
            stdout(&output),
            "[10, 20, 30]\n10\n101\n1\n15\n101\nFn\nfn\ntrue\nfalse\n",
            "{engine}"
        );
        assert!(
            !stdout(&output).contains("rustc failed"),
            "{engine} leaked a rustc dump"
        );
    }
}

#[test]
fn closures_return_and_try_continue_callers() {
    // `return` and `?` inside a lambda return from the
    // lambda only: the caller continues on both engines.
    // (VM regression: escapes once landed on the caller's
    // escape target, skipping the continuation entirely.)
    let dir = TempDir::new("closures-continuation");
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "explicit-return",
            concat!(
                "fn outer() -> Int {\n",
                "    let f = fn() -> Int { return 42 }\n",
                "    let r = f()\n",
                "    print(\"continued\")\n",
                "    r\n",
                "}\n",
                "fn main() { print(str(outer())) }\n",
            )
            .to_string(),
            "continued\n42\n",
        ),
        (
            "try-escape",
            concat!(
                "fn may(n: Int) -> Result<Int, Str> { if n < 0 { Err(\"neg\") } else { Ok(n) } }\n",
                "fn main() {\n",
                "    let f = fn() -> Result<Int, Str> { Ok(may(-1)?) }\n",
                "    let r = f()\n",
                "    print(\"continued\")\n",
                "    print(str(r))\n",
                "}\n",
            )
            .to_string(),
            "continued\nResult.Err(\"neg\")\n",
        ),
        (
            "nested-return",
            concat!(
                "fn main() {\n",
                "    let outer = fn() -> Int {\n",
                "        let inner = fn() -> Int { return 7 }\n",
                "        inner() + 1\n",
                "    }\n",
                "    let r = outer()\n",
                "    print(\"continued\")\n",
                "    print(str(r))\n",
                "}\n",
            )
            .to_string(),
            "continued\n8\n",
        ),
    ];
    for (tag, src, expected) in &cases {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag}/{engine}: {}",
                stdout(&output)
            );
            assert_eq!(stdout(&output), *expected, "{tag}/{engine}");
        }
    }
}

#[test]
fn closures_capture_set_and_gate_parity() {
    // Capture sets are free-variable-only on every engine
    // (charges and equality agree even when unreferenced
    // locals mutate between creations), and native closure
    // calls do not pre-gate by type effects: argument traps
    // and declared-but-unused effects surface identically.
    let dir = TempDir::new("closures-parity");
    // F1: equality ignores unreferenced captured locals.
    let eq_file = dir.write(
        "eq.magilingua",
        concat!(
            "fn main() {\n",
            "    let mut x = 1\n",
            "    let mut fs: List<fn() -> Int> = []\n",
            "    let mut i = 0\n",
            "    while i < 2 {\n",
            "        let f = fn() -> Int { 42 }\n",
            "        push(fs, f)\n",
            "        x = x + 1\n",
            "        i = i + 1\n",
            "    }\n",
            "    print(str(fs[0] == fs[1]))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &["run", eq_file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "eq/{engine}: {}", stdout(&output));
        assert_eq!(stdout(&output), "true\n", "eq/{engine}");
    }

    // F2a: argument evaluation traps before any io gate.
    let arg_file = dir.write(
        "argtrap.magilingua",
        concat!(
            "fn apply(f: fn(Int) -> Int effects(io), x: Int) -> Int { f(x) }\n",
            "fn boom() -> Int { 1 / 0 }\n",
            "fn main() {\n",
            "    let f = fn(n: Int) -> Int effects(io) { n + 1 }\n",
            "    let r = apply(f, boom())\n",
            "    panic(\"done\")\n",
            "}\n",
        ),
    );
    // F2b: declared-but-unused io in the type never gates.
    let unused_file = dir.write(
        "unused.magilingua",
        concat!(
            "fn main() {\n",
            "    let f = fn(n: Int) -> Int effects(io) { n + 1 }\n",
            "    panic(str(f(41)))\n",
            "}\n",
        ),
    );
    for (tag, file, code) in [
        ("argtrap", &arg_file, "E0602"),
        ("unused", &unused_file, "E0605"),
    ] {
        let mut shapes = Vec::new();
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &[
                    "run",
                    file.to_str().unwrap(),
                    "--engine",
                    engine,
                    "--allow",
                    "fs",
                    "--json",
                ],
                dir.path(),
            );
            let text = stdout(&output);
            assert!(
                text.contains(&format!("\"code\":\"{code}\"")),
                "{tag}/{engine} expected {code}: {text}"
            );
            shapes.push(text);
        }
        assert_eq!(shapes[0], shapes[1], "{tag}: vm shape diverges");
        assert_eq!(shapes[0], shapes[2], "{tag}: native shape diverges");
    }

    // F1 charges: creation-charge boundary identical on
    // tree/native for a loop capturing the loop variable.
    let charge_file = dir.write(
        "charge.magilingua",
        concat!(
            "fn main() {\n",
            "    let mut fs: List<fn() -> Int> = []\n",
            "    let mut i = 0\n",
            "    while i < 100 {\n",
            "        let f = fn() -> Int { i }\n",
            "        push(fs, f)\n",
            "        i = i + 1\n",
            "    }\n",
            "    print(str(len(fs)))\n",
            "}\n",
        ),
    );
    let succeeds = |engine: &str, budget: u64| {
        let budget = budget.to_string();
        let output = run(
            &[
                "run",
                charge_file.to_str().unwrap(),
                "--engine",
                engine,
                "--max-memory",
                &budget,
            ],
            dir.path(),
        );
        output.status.success() && stdout(&output).contains("100")
    };
    let (mut lo, mut hi) = (1u64, 4_000_000u64);
    assert!(succeeds("tree", hi));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if succeeds("tree", mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    assert!(
        !succeeds("native", lo - 1),
        "native must trap below the boundary"
    );
    assert!(
        succeeds("native", lo),
        "native must succeed at the boundary"
    );
}

#[test]
fn native_engine_fn_typed_globals() {
    // `fn`-typed globals run natively: the startup State
    // literal takes a registered dummy closure default
    // (panic-bodied, unreachable before initializers run),
    // so direct, record-field, and list-element closure
    // globals initialize and call identically on all engines.
    let dir = TempDir::new("native-fn-globals");
    for (tag, src, expected) in [
        (
            "direct",
            concat!(
                "let g: fn(Int) -> Int = fn(n: Int) -> Int { n + 1 }\n",
                "fn main() { print(str(g(41))) }\n",
            ),
            "42\n",
        ),
        (
            "record-field",
            concat!(
                "type R = { f: fn(Int) -> Int }\n",
                "let r = R(f: fn(n: Int) -> Int { n * 2 })\n",
                "fn main() { print(str(r)) }\n",
            ),
            "{ f: fn }\n",
        ),
        (
            "list-element",
            concat!(
                "let fs: List<fn(Int) -> Int> = [fn(n: Int) -> Int { n + 5 }]\n",
                "fn main() { print(str(fs[0](37))) }\n",
            ),
            "42\n",
        ),
        (
            "alias-only-record",
            concat!(
                "type R = { f: fn() -> Int }\n",
                "fn main() { print(\"hi\") }\n",
            ),
            "hi\n",
        ),
        (
            "match-on-fn",
            concat!(
                "fn main() {\n",
                "    let f = fn(n: Int) -> Int { n + 1 }\n",
                "    let r = match f {\n",
                "        _ => 7,\n",
                "    }\n",
                "    print(str(r))\n",
                "    print(str(f))\n",
                "}\n",
            ),
            "7\nfn\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag}/{engine}: {}",
                stdout(&output)
            );
            assert_eq!(stdout(&output), expected, "{tag}/{engine}");
        }
    }
}

#[test]
fn closures_effect_discipline() {
    // Effects travel with the fn type: impure lambdas cannot
    // hide in pure signatures (E0302 at assignment), declared
    // lambda effects verify post-inference (E0403), direct
    // literal calls propagate exactly to the caller (E0403),
    // and the runtime gate remains authoritative (E0401).
    let dir = TempDir::new("closures-effects");
    let cases: Vec<(&str, &str, &str)> = vec![
        (
            "impure-into-pure-param",
            concat!(
                "fn pure(f: fn(Int) -> Int) -> Int { f(1) }\n",
                "fn main() {\n",
                "    let noisy = fn(n: Int) -> Int effects(io) { print(\"side\")\n",
                "        n }\n",
                "    print(str(pure(noisy)))\n",
                "}\n",
            ),
            "E0302",
        ),
        (
            "undeclared-impure-into-pure-param",
            concat!(
                "fn pure(f: fn(Int) -> Int) -> Int { f(1) }\n",
                "fn main() {\n",
                "    let noisy = fn(n: Int) -> Int { print(\"side\")\n",
                "        n }\n",
                "    print(str(pure(noisy)))\n",
                "}\n",
            ),
            "E0302",
        ),
        (
            "declared-pure-lambda-prints",
            concat!(
                "fn main() {\n",
                "    let f = fn(n: Int) -> Int effects() { print(\"side\")\n",
                "        n }\n",
                "    print(str(f(3)))\n",
                "}\n",
            ),
            "E0403",
        ),
        (
            "direct-literal-call-from-pure-fn",
            concat!(
                "fn noisy() -> Int { print(\"side\")\n",
                "    1 }\n",
                "fn caller() -> Int effects() {\n",
                "    (fn(n: Int) -> Int { noisy() })(1)\n",
                "}\n",
                "fn main() { print(str(caller())) }\n",
            ),
            "E0403",
        ),
    ];
    for (tag, src, code) in &cases {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(!output.status.success(), "{tag}/{engine} must be rejected");
            assert!(
                stdout(&output).contains(code),
                "{tag}/{engine} expected {code}: {}",
                stdout(&output)
            );
        }
    }

    // Variable-mediated transitive effects are a documented
    // checker approximation: the run still traps E0401 at
    // the runtime gate when the policy denies the effect.
    let file = dir.write(
        "runtime-gate.magilingua",
        concat!(
            "fn noisy() -> Int { print(\"side\")\n",
            "    1 }\n",
            "fn caller() -> Int effects() {\n",
            "    let f = fn(n: Int) -> Int { noisy() }\n",
            "    f(1)\n",
            "}\n",
            "fn main() { print(str(caller())) }\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--allow", "none", "--json"],
        dir.path(),
    );
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("\"code\":\"E0401\""),
        "runtime gate must deny io: {}",
        stdout(&output)
    );
}

#[test]
fn wordcount_example_runs_both_engines() {
    // The documented supported pattern (named helpers + loops)
    // on a realistic workload, identical across engines.
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/wordcount.magilingua");
    let dir = TempDir::new("wordcount-example");
    for engine in ["tree", "vm"] {
        let output = run(
            &["run", example.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(stdout(&output), "top: the\ndistinct: 7\n", "{engine}");
    }
}

#[test]
fn native_engine_bench_programs_match() {
    // The native backend (subset: Int/Bool, loops, calls)
    // produces identical output to the interpreters on the
    // shipped bench programs.
    let dir = TempDir::new("native-bench");
    for (prog, expected) in [
        ("bench/sum.magilingua", "499999500000\n"),
        ("bench/fib.magilingua", "75025\n"),
    ] {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(prog);
        let mut args = vec!["run", file.to_str().unwrap(), "--engine", "native"];
        if prog.contains("sum") {
            args.extend(["--max-steps", "100000000"]);
        }
        let output = run(&args, dir.path());
        assert!(
            output.status.success(),
            "{prog}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(stdout(&output), expected, "{prog}");
    }
}

#[test]
fn native_engine_traps_match_tree() {
    // Trap codes/messages/output match the tree walker on the
    // subset (step-trap points are the documented divergence
    // class; codes compared here via --json).
    let dir = TempDir::new("native-traps");
    for (tag, src, extra, code) in [
        (
            "overflow",
            "fn main() { print(str(9223372036854775807 + 1)) }\n",
            &[][..],
            "E0601",
        ),
        (
            "divzero",
            "fn main() {\n print(str(1 / 0))\n}\n",
            &[][..],
            "E0602",
        ),
        (
            "requires",
            "fn f(x: Int) -> Int\n    requires x > 0\n{ x }\nfn main() { print(str(f(-1))) }\n",
            &[][..],
            "E0501",
        ),
        (
            "depth",
            "fn dive(n: Int) -> Int { dive(n + 1) }\nfn main() { print(str(dive(0))) }\n",
            &["--max-depth", "10"][..],
            "E0702",
        ),
        (
            "steps",
            "fn main() {\n let mut i = 0\n while true { i = i + 1 }\n}\n",
            &["--max-steps", "1000"][..],
            "E0701",
        ),
        (
            "denied-io",
            "fn main() { print(\"hi\") }\n",
            &["--allow", "none"][..],
            "E0401",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
            ]
            .iter()
            .copied()
            .chain(extra.iter().copied())
            .collect::<Vec<_>>(),
            dir.path(),
        );
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains(code),
            "{tag} expected {code}: {}",
            stdout(&output)
        );
    }
}

#[test]
fn native_engine_ineligible_programs_fail_closed() {
    let dir = TempDir::new("native-ineligible");
    // (Deep container nesting up to the parser bound is
    // supported — see native_engine_deep_lists_and_none_singleton.)
    let cases: Vec<(String, String)> = vec![(
        "map-list-key-sig".to_string(),
        "fn f(m: Map<List<Int>, Int>) -> Int { 0 }\nfn main() { print(\"x\") }\n".to_string(),
    )];
    for (tag, src) in &cases {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains("E0705"),
            "{tag} expected E0705: {}",
            stdout(&output)
        );
        assert!(
            stdout(&output).contains("native backend"),
            "{tag}: {}",
            stdout(&output)
        );
    }
}

#[test]
fn native_engine_test_subcommand() {
    let dir = TempDir::new("native-test");
    let file = dir.write(
        "prog.magilingua",
        "fn add(a: Int, b: Int) -> Int { a + b }\ntest \"adds\" {\n assert_eq(add(2, 3), 5)\n}\n",
    );
    let output = run(
        &["test", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout(&output).contains("adds"), "got: {}", stdout(&output));
}

#[test]
fn native_engine_for_continue_increments() {
    // `continue` in a for-range loop must run the increment
    // (labeled body loop in generated code), not spin.
    let dir = TempDir::new("native-for-continue");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n for i in range(0, 5) {\n  if i == 2 { continue }\n  print(str(i))\n }\n print(\"done\")\n}\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "0\n1\n3\n4\ndone\n");
}

#[test]
fn native_engine_str_nil_arg_evaluates() {
    // str() of a Nil/Never argument still evaluates it
    // (side effects and traps preserved).
    let dir = TempDir::new("native-str-nil");
    let file = dir.write(
        "prog.magilingua",
        "fn noop() {\n print(\"side\")\n}\nfn main() { print(str(noop())) }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "side\nnil\n");

    let file = dir.write(
        "trap.magilingua",
        "fn boom() {\n print(\"before\")\n assert(false)\n}\nfn main() { print(str(boom())) }\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0503"), "got: {out}");
    assert!(out.contains("before"), "got: {out}");
}

#[test]
fn native_engine_memory_budget_enforced() {
    let dir = TempDir::new("native-mem");
    let file = dir.write(
        "prog.magilingua",
        "fn main() { print(\"hello world hello\") }\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
            "--max-memory",
            "10",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0704"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_return_in_match_arm() {
    // Diverging match arms (return inside an arm block) unify
    // with value arms in generated code.
    let dir = TempDir::new("native-match-return");
    let file = dir.write(
        "prog.magilingua",
        "fn pick(n: Int) -> Int {\n match n {\n  1 => { return 42 },\n  _ => 7,\n }\n}\nfn main() { print(str(pick(1) + pick(2))) }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "49\n");
}

#[test]
fn native_engine_str_values_run() {
    // Str slice: bindings, params, returns, concat, equality/
    // ordering, len (chars), type_of, interpolation.
    let dir = TempDir::new("native-str");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn greet(name: Str) -> Str { \"hi \" + name }\n",
            "fn main() {\n",
            " let s = greet(\"bob\")\n",
            " print(s + s)\n",
            " print(f\"len={len(s)} type={type_of(s)}\")\n",
            " print(str(s == \"hi bob\"))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "hi bobhi bob\nlen=6 type=Str\ntrue\n");
}

#[test]
fn native_engine_str_concat_charge_boundary() {
    // Charges mirror the tree walker to the byte:
    // literals 18+18, concat result 20, str() result 20,
    // print 20 (16+len) + 16 result = 112 total.
    let dir = TempDir::new("native-str-charge");
    let file = dir.write(
        "prog.magilingua",
        "fn main() { print(str(\"ab\" + \"cd\")) }\n",
    );
    for (budget, ok) in [("111", false), ("112", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_str_assert_eq_message() {
    // Failure messages render strings debug-quoted, like the
    // tree walker's assert_eq.
    let dir = TempDir::new("native-str-assert");
    let file = dir.write("prog.magilingua", "fn main() { assert_eq(\"a\", \"b\") }\n");
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("assertion failed: \\\"a\\\" != \\\"b\\\""),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_interp_nil_part_evaluates() {
    // Interpolation evaluates every part, including Nil-typed
    // ones (side effects and traps preserved).
    let dir = TempDir::new("native-interp-nil");
    let file = dir.write(
        "prog.magilingua",
        "fn boom() {\n print(\"before\")\n assert(false)\n}\nfn main() { print(f\"v={boom()}\") }\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0503"), "got: {out}");
    assert!(out.contains("before"), "got: {out}");

    let file = dir.write(
        "side.magilingua",
        "fn side() {\n print(\"inner\")\n}\nfn main() { print(f\"a{side()}b\") }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "inner\nanilb\n");
}

#[test]
fn native_engine_str_assert_eq_raw_quoting() {
    // Tree assert_eq messages quote strings raw (no escaping);
    // the charge boundary flips at the raw message length.
    let dir = TempDir::new("native-str-rawquote");
    let file = dir.write(
        "prog.magilingua",
        "fn main() { assert_eq(\"a\\\"b\", \"c\") }\n",
    );
    for (budget, code) in [("65", "E0704"), ("66", "E0503")] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "budget {budget}");
        assert!(
            stdout(&output).contains(code),
            "budget {budget} expected {code}: {}",
            stdout(&output)
        );
    }
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
            "--max-memory",
            "1000",
        ],
        dir.path(),
    );
    assert!(
        stdout(&output).contains("assertion failed: \\\"a\\\"b\\\" != \\\"c\\\""),
        "raw-quoted message expected: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_float_formatting_parity() {
    // str(Float) renders exactly like the tree walker's
    // format_float (integral floats keep ".0", non-finite
    // values render "0.0").
    let dir = TempDir::new("native-float-fmt");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " print(str(1.0))\n",
            " print(str(1e16))\n",
            " print(str(0.1 + 0.2))\n",
            " print(str(-0.0))\n",
            " print(str(1.0 / 0.0))\n",
            " print(str(0.0 / 0.0))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "1.0\n10000000000000000.0\n0.30000000000000004\n-0.0\n0.0\n0.0\n"
    );
}

#[test]
fn native_engine_float_nan_ordering_traps() {
    let dir = TempDir::new("native-float-nan");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let x = 0.0 / 0.0\n print(str(x < 1.0))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0611"), "got: {out}");
    assert!(
        out.contains("cannot order `Float` and `Float`"),
        "got: {out}"
    );
}

#[test]
fn native_engine_float_conversions_and_match() {
    let dir = TempDir::new("native-float-conv");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn area(r: Float) -> Float { 3.14159 * r * r }\n",
            "fn main() {\n",
            " print(str(int(2.7)))\n",
            " print(str(float(3)))\n",
            " print(str(int(area(2.0))))\n",
            " let r = match 1.5 {\n",
            "  1.5 => \"one-five\",\n",
            "  _ => \"other\",\n",
            " }\n",
            " print(r)\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "2\n3.0\n12\none-five\n");

    let file = dir.write(
        "overflow.magilingua",
        "fn main() { print(str(int(1e30))) }\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0601"), "got: {out}");
    assert!(out.contains("outside the Int range"), "got: {out}");
}

#[test]
fn native_engine_list_basics_and_aliasing() {
    // Reference semantics: aliasing shares the list (Rc cell),
    // exactly like the tree walker.
    let dir = TempDir::new("native-list-basics");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let mut xs = [1, 2, 3]\n",
            " let mut a = xs\n",
            " push(a, 4)\n",
            " print(str(xs))\n",
            " print(str(pop(xs)))\n",
            " print(str(xs[0] + xs[1]))\n",
            " print(str([9] + xs))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[1, 2, 3, 4]\nOption.Some(4)\n3\n[9, 1, 2, 3]\n"
    );
}

#[test]
fn native_engine_list_for_snapshot_and_range() {
    let dir = TempDir::new("native-list-for");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let mut xs = [1, 2, 3]\n",
            " for x in xs {\n",
            "  push(xs, 99)\n",
            "  print(str(x))\n",
            " }\n",
            " print(str(len(xs)))\n",
            " print(str(range(2, 5)))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "1\n2\n3\n6\n[2, 3, 4]\n");
}

#[test]
fn native_engine_list_charge_boundary() {
    // Literal 40 + str() result 25 + print 25 + result 16 = 106.
    let dir = TempDir::new("native-list-charge");
    let file = dir.write("prog.magilingua", "fn main() { print(str([1, 2, 3])) }\n");
    for (budget, ok) in [("105", false), ("106", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_pop_option_match() {
    let dir = TempDir::new("native-pop-match");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let mut xs = [5]\n",
            " let r = match pop(xs) {\n",
            "  Option.Some(v) => v + 1,\n",
            "  Option.None => 0,\n",
            " }\n",
            " print(str(r))\n",
            " print(str(pop(xs)))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "6\nOption.None\n");
}

#[test]
fn native_engine_interp_list_renders_at_eval_point() {
    // List interp parts render when evaluated, before later
    // parts mutate the shared list.
    let dir = TempDir::new("native-interp-list");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let mut xs = [1, 2, 3]\n print(f\"xs={xs} popped={pop(xs)}\")\n}\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "xs=[1, 2, 3] popped=Option.Some(3)\n");
}

#[test]
fn native_engine_list_nan_self_equality() {
    // Tree values_equal short-circuits ptr_eq lists: a
    // NaN-containing list equals itself (and aliases).
    let dir = TempDir::new("native-list-nan");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let nan = 0.0 / 0.0\n",
            " let xs = [nan]\n",
            " print(str(xs == xs))\n",
            " assert_eq(xs, xs)\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "true\nok\n");
}

#[test]
fn native_engine_empty_list_hints() {
    // Empty literals borrow element types from context:
    // equality, len, assignment, interp display.
    let dir = TempDir::new("native-empty-list");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let mut xs = [1, 2]\n",
            " print(str(xs == []))\n",
            " print(str(len([])))\n",
            " xs = []\n",
            " print(str(xs))\n",
            " print(f\"empty=[]\")\n",
            " print(f\"{[]}\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "false\n0\n[]\nempty=[]\n[]\n");
}

#[test]
fn native_engine_empty_list_contexts() {
    // Empty literals without an annotation borrow a placeholder
    // element type where it is unobservable (equality of
    // empties, display, type_of); annotated block tails keep
    // their hint across preceding statements.
    let dir = TempDir::new("native-empty-contexts");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " print(str([] == []))\n",
            " print(type_of([]))\n",
            " let mut ys: List<Str> = {\n",
            "  print(\"hi\")\n",
            "  []\n",
            " }\n",
            " push(ys, \"x\")\n",
            " print(str(ys))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "true\nList\nhi\n[\"x\"]\n");
}

#[test]
fn native_engine_map_basics_and_wordcount() {
    // Maps (get/has/set/keys/display/type_of) plus the shipped
    // wordcount example end-to-end under the native backend.
    let dir = TempDir::new("native-map-basics");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let mut m = [\"b\": 2, \"a\": 1]\n",
            " set(m, \"c\", 3)\n",
            " print(str(m))\n",
            " print(str(get(m, \"a\")))\n",
            " print(str(has(m, \"c\")))\n",
            " print(str(keys(m)))\n",
            " print(type_of(m))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[\"a\": 1, \"b\": 2, \"c\": 3]\nOption.Some(1)\ntrue\n[\"a\", \"b\", \"c\"]\nMap\n"
    );

    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/wordcount.magilingua");
    let output = run(
        &["run", example.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "top: the\ndistinct: 7\n");
}

#[test]
fn native_engine_map_charge_boundary_and_missing_key() {
    // print(str(["a": 1])) charges 146 in total on both engines
    // (key charge per entry, literal total, str/print/results).
    let dir = TempDir::new("native-map-charge");
    let file = dir.write("prog.magilingua", "fn main() { print(str([\"a\": 1])) }\n");
    for (budget, ok) in [("145", false), ("146", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
            assert!(
                stdout(&output).contains("146 bytes charged"),
                "got: {}",
                stdout(&output)
            );
        }
    }

    let file = dir.write(
        "missing.magilingua",
        "fn main() {\n let m = [\"a\": 1]\n print(str(m[\"z\"]))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    let out = stdout(&output);
    assert!(out.contains("E0604"), "got: {out}");
    assert!(out.contains("map has no key \\\"z\\\""), "got: {out}");
}

#[test]
fn native_engine_map_literal_mg_map_strings() {
    // String contents resembling the map-temp placeholder must
    // survive codegen verbatim (no text substitution over
    // generated chunks).
    let dir = TempDir::new("native-map-mgmap");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let m = [\"mg_map_x\": \"mg_map_hello\"]\n print(str(m))\n print(str(get(m, \"mg_map_x\")))\n}\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[\"mg_map_x\": \"mg_map_hello\"]\nOption.Some(\"mg_map_hello\")\n"
    );
}

#[test]
fn native_engine_map_float_key_traps_e0312() {
    // Float-keyed maps from signatures are admitted (empty
    // only); a get with a Float key traps E0312 at runtime
    // exactly like tree — never a rustc leak.
    let dir = TempDir::new("native-map-floatkey");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let m: Map<Float, Int> = [:]\n print(str(get(m, 1.5)))\n}\n",
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("E0312"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("Float cannot be a map key"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains("rustc failed"),
        "leaked a rustc dump: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_map_diverging_value_interp() {
    // A map whose values all diverge must not panic codegen
    // (value type falls back to expect/placeholder).
    let dir = TempDir::new("native-map-diverge");
    let file = dir.write(
        "prog.magilingua",
        "fn f() -> Int {\n let m: Map<Str, Int> = [\"k\": { return 7 }]\n print(f\"{m}\")\n 0\n}\nfn main() { print(str(f())) }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "7\n");
}

#[test]
fn native_engine_join_empty_list() {
    let dir = TempDir::new("native-join-empty");
    let file = dir.write("prog.magilingua", "fn main() { print(join([], \"-\")) }\n");
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "\n");
}

#[test]
fn native_engine_record_basics() {
    let dir = TempDir::new("native-record-basics");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type Point = { x: Int, y: Int }\n",
            "fn bump(p: Point) -> Point { Point(x: p.x + 1, y: p.y) }\n",
            "fn main() {\n",
            " let p = Point(y: 2, x: 1)\n",
            " print(str(p))\n",
            " print(str(bump(p)))\n",
            " print(type_of(p))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "{ x: 1, y: 2 }\n{ x: 2, y: 2 }\nRecord\n");
}

#[test]
fn native_engine_record_nan_self_eq() {
    // Tree values_equal ptr_eq shortcut: a record holding NaN
    // equals itself (and aliases), distinct ones do not.
    let dir = TempDir::new("native-record-nan");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { v: Float }\n",
            "fn main() {\n",
            " let nan = 0.0 / 0.0\n",
            " let p = P(v: nan)\n",
            " print(str(p == p))\n",
            " print(str(P(v: nan) == P(v: nan)))\n",
            " assert_eq(p, p)\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "true\nfalse\nok\n");
}

#[test]
fn native_engine_record_charge_boundary() {
    // Ctor charge 80 + str() result 30 + print 30 + result 16
    // = 156 total, identical on both engines.
    let dir = TempDir::new("native-record-charge");
    let file = dir.write(
        "prog.magilingua",
        "type P = { x: Int, y: Int }\nfn main() { print(str(P(x: 1, y: 2))) }\n",
    );
    for (budget, ok) in [("155", false), ("156", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
            assert!(
                stdout(&output).contains("156 bytes charged"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_enum_basics() {
    let dir = TempDir::new("native-enum-basics");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum Shape { Circle(Int), Rect(Int, Int), Dot }\n",
            "enum E { A(Int), B(Int), C }\n",
            "fn area(e: Shape) -> Int {\n",
            " match e {\n",
            "  Shape.Circle(r) if r > 1 => r * 3,\n",
            "  Shape.Circle(r) => r,\n",
            "  Shape.Rect(w, h) => w * h,\n",
            "  Shape.Dot => 0,\n",
            " }\n",
            "}\n",
            "fn code(e: E) -> Int {\n",
            " match e {\n",
            "  E.A(v) if v > 5 => 100,\n",
            "  E.A(v) => v,\n",
            "  E.B(_) => 2,\n",
            "  E.C => 3,\n",
            " }\n",
            "}\n",
            "fn main() {\n",
            " print(str(Shape.Circle(3)))\n",
            " print(str(Shape.Rect(2, 4)))\n",
            " print(str(Shape.Dot))\n",
            " print(type_of(Shape.Dot))\n",
            " print(str(area(Shape.Circle(3))))\n",
            " print(str(area(Shape.Rect(2, 4))))\n",
            " print(str(code(E.A(9))))\n",
            " print(str(code(E.C)))\n",
            " print(str(Shape.Circle(3) == Shape.Circle(3)))\n",
            " print(str(Shape.Circle(3) != Shape.Dot))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "Shape.Circle(3)\nShape.Rect(2, 4)\nShape.Dot\nShape\n9\n8\n100\n3\ntrue\ntrue\n"
    );
}

#[test]
fn native_engine_enum_payload_display() {
    // Str payloads render quoted, Floats via the format_float
    // port, lowercase variant names as-is.
    let dir = TempDir::new("native-enum-payload");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum E { S(Str), F(Float), circle(Int) }\n",
            "fn main() {\n",
            " print(str(E.S(\"hi\")))\n",
            " print(str(E.F(1.5)))\n",
            " print(str(E.F(0.0 / 0.0)))\n",
            " print(str(E.circle(1)))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "E.S(\"hi\")\nE.F(1.5)\nE.F(0.0)\nE.circle(1)\n"
    );
}

#[test]
fn native_engine_enum_nan_self_eq() {
    // Tree values_equal ptr_eq shortcut on the shared payload
    // Rc: an enum holding NaN equals itself, a distinct but
    // equal-shaped one does not.
    let dir = TempDir::new("native-enum-nan");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum E { V(Float) }\n",
            "fn main() {\n",
            " let nan = 0.0 / 0.0\n",
            " let e = E.V(nan)\n",
            " print(str(e == e))\n",
            " print(str(E.V(nan) == E.V(nan)))\n",
            " assert_eq(e, e)\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "true\nfalse\nok\n");
}

#[test]
fn native_engine_enum_charge_boundary() {
    // Ctor charge 16+5+6+8=35, str() result 31, print 31+16:
    // 113 total, identical on both engines.
    let dir = TempDir::new("native-enum-charge");
    let file = dir.write(
        "prog.magilingua",
        "enum Shape { Circle(Int) }\nfn main() { print(str(Shape.Circle(3))) }\n",
    );
    for (budget, ok) in [("112", false), ("113", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
            assert!(
                stdout(&output).contains("113 bytes charged"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_result_option_basics() {
    let dir = TempDir::new("native-result-basics");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn f(r: Result<Int, Str>) -> Str {\n",
            " match r {\n",
            "  Result.Ok(v) => f\"ok {v}\",\n",
            "  Result.Err(e) => f\"err {e}\",\n",
            " }\n",
            "}\n",
            "fn main() {\n",
            " print(str(Ok(42)))\n",
            " print(str(Err(\"bad\")))\n",
            " print(type_of(Ok(1)))\n",
            " print(f(Ok(3)))\n",
            " print(f(Err(\"x\")))\n",
            " print(str(Ok(3) != Err(\"x\")))\n",
            " print(str(Some(1) == None))\n",
            " let o: Option<Str> = Option.Some(\"hi\")\n",
            " print(str(o))\n",
            " print(str(Option.None))\n",
            " assert_eq(Ok(3), Ok(3))\n",
            " print(\"done\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "Result.Ok(42)\nResult.Err(\"bad\")\nResult\nok 3\nerr x\ntrue\nfalse\nOption.Some(\"hi\")\nOption.None\ndone\n"
    );
}

#[test]
fn native_engine_result_nan_self_eq() {
    // Result equality is elementwise with no sharing shortcut
    // in the tree walker: a NaN payload does not equal itself.
    let dir = TempDir::new("native-result-nan");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let nan = 0.0 / 0.0\n",
            " let r = Ok(nan)\n",
            " print(str(r == r))\n",
            " print(str(Ok(nan) == Ok(nan)))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "false\nfalse\n");
}

#[test]
fn native_engine_try_propagation() {
    // Body `?`: the escaping function returns the Err/None
    // value, its caller resumes; the rest of the escaping
    // function body is abandoned.
    let dir = TempDir::new("native-try");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn may(x: Int) -> Result<Int, Str> { if x > 0 { Ok(x) } else { Err(\"neg\") } }\n",
            "fn run_it(x: Int) -> Result<Int, Str> {\n",
            " print(\"start\")\n",
            " let v = may(x)?\n",
            " print(\"after\")\n",
            " Ok(v * 2)\n",
            "}\n",
            "fn f(x: Int) -> Result<Int, Str> {\n",
            " if x > 5 {\n",
            "  Ok(may(x)?)\n",
            " } else {\n",
            "  Err(\"no\")\n",
            " }\n",
            "}\n",
            "fn main() {\n",
            " match run_it(21) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " match run_it(-1) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " match f(21) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " print(\"end\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "start\nafter\n42\nstart\nerr neg\n21\nend\n"
    );
}

#[test]
fn native_engine_try_in_loop_and_arg() {
    let dir = TempDir::new("native-try-loop");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn step(n: Int) -> Result<Int, Str> { if n == 3 { Err(\"stop\") } else { Ok(n * 10) } }\n",
            "fn dbl(x: Int) -> Result<Int, Str> { Ok(x * 2) }\n",
            "fn may(x: Int) -> Result<Int, Str> { if x > 0 { Ok(x) } else { Err(\"neg\") } }\n",
            "fn run_all() -> Result<Int, Str> {\n",
            " let mut total = 0\n",
            " for i in range(0, 6) {\n",
            "  total = total + step(i)?\n",
            " }\n",
            " Ok(total)\n",
            "}\n",
            "fn chained() -> Result<Int, Str> { dbl(may(21)?) }\n",
            "fn main() {\n",
            " match run_all() {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"stopped {e}\"),\n",
            " }\n",
            " match chained() {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "stopped stop\n42\n");
}

#[test]
fn native_engine_try_option() {
    let dir = TempDir::new("native-try-option");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn find(xs: List<Int>) -> Option<Int> {\n",
            " for x in xs {\n",
            "  if x == 2 { return Some(x) }\n",
            " }\n",
            " None\n",
            "}\n",
            "fn run_it() -> Option<Int> {\n",
            " print(str(find([1, 2, 3])?))\n",
            " Some(0)\n",
            "}\n",
            "fn main() {\n",
            " match run_it() {\n",
            "  Option.Some(v) => print(str(v)),\n",
            "  Option.None => print(\"none\"),\n",
            " }\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "2\n0\n");
}

#[test]
fn native_engine_try_in_contracts() {
    // `?` in requires/ensures: the escape propagates past the
    // contract's function (its body/ensures do not run) and is
    // consumed as the caller's return value — for main that
    // abandons the rest of main and the host discards it.
    let dir = TempDir::new("native-try-contracts");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn may(x: Int) -> Result<Int, Str> { if x == 1 { Ok(x) } else { Err(\"bad\") } }\n",
            "fn guarded(x: Int) -> Result<Int, Str>\n",
            "    requires may(x)? == 1\n",
            "{ Ok(x * 10) }\n",
            "fn main() {\n",
            " print(\"before\")\n",
            " match guarded(1) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " match guarded(2) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " print(\"after\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "before\n10\n");
}

#[test]
fn native_engine_try_in_ensures() {
    let dir = TempDir::new("native-try-ensures");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn probe(x: Int) -> Result<Int, Str> { if x >= 0 { Ok(x) } else { Err(\"from-probe\") } }\n",
            "fn outer(x: Int) -> Result<Int, Str>\n",
            "    ensures probe(x)? >= 0\n",
            "{ Ok(x) }\n",
            "fn main() {\n",
            " print(\"before\")\n",
            " match outer(5) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " match outer(-5) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " print(\"after\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "before\n5\n");
}

#[test]
fn native_engine_contract_escape_matched_ensures_trap() {
    // Matched consumption: the escape becomes the intermediate
    // caller's result, its `ensures` run on it and trap E0502.
    let dir = TempDir::new("native-try-matched");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn may(x: Int) -> Result<Int, Str> { if x == 1 { Ok(x) } else { Err(\"bad\") } }\n",
            "fn guarded() -> Result<Int, Str>\n",
            "    requires may(2)? == 1\n",
            "{ Ok(1) }\n",
            "fn g() -> Result<Int, Str>\n",
            "    ensures result == Ok(999)\n",
            "{\n",
            " print(\"g-before\")\n",
            " let r = guarded()\n",
            " Ok(7)\n",
            "}\n",
            "fn main() { print(str(g())) }\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(!output.status.success(), "got: {}", stdout(&output));
    assert!(
        stdout(&output).contains("g-before"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("E0502"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_contract_escape_mismatch_fail_closed() {
    // The tree walker type-puns a contract escape into a
    // mismatched intermediate caller; native frames are typed,
    // so the shape fails closed E0705 instead of miscompiling.
    let dir = TempDir::new("native-try-mismatch");
    for (tag, src) in [
        (
            "intermediate",
            concat!(
                "fn may(x: Int) -> Result<Int, Str> { if x == 1 { Ok(x) } else { Err(\"bad\") } }\n",
                "fn guarded() -> Result<Int, Str>\n",
                "    requires may(2)? == 1\n",
                "{ Ok(1) }\n",
                "fn g() -> Int {\n",
                " let r = guarded()\n",
                " 7\n",
                "}\n",
                "fn main() { print(str(g())) }\n",
            ),
        ),
        (
            "main-ensures",
            concat!(
                "fn may(x: Int) -> Result<Int, Str> { if x == 1 { Ok(x) } else { Err(\"bad\") } }\n",
                "fn guarded() -> Result<Int, Str>\n",
                "    requires may(2)? == 1\n",
                "{ Ok(1) }\n",
                "fn main()\n",
                "    ensures 1 == 1\n",
                "{\n",
                " let r = guarded()\n",
                "}\n",
            ),
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains("E0705"),
            "{tag} expected E0705: {}",
            stdout(&output)
        );
        assert!(
            stdout(&output).contains("contract `?` escape"),
            "{tag}: {}",
            stdout(&output)
        );
    }
}

#[test]
fn native_engine_try_ok_payload_conversion() {
    // The checker (E0314) only requires Err-side compatibility:
    // `?` may unwrap `Result<Int, E>` inside a function
    // returning `Result<Str, E>`, and a `Result<Int, Never>`
    // variable inside a `Result<Int, E>` function. Escape
    // values are rebuilt at the return type.
    let dir = TempDir::new("native-try-convert");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn may(x: Int) -> Result<Int, Str> { if x > 0 { Ok(x) } else { Err(\"neg\") } }\n",
            "fn to_str(x: Int) -> Result<Str, Str> { Ok(str(may(x)?)) }\n",
            "fn keep(x: Int) -> Result<Int, Str> {\n",
            " let r = Ok(x)\n",
            " Ok(r?)\n",
            "}\n",
            "fn main() {\n",
            " match to_str(-1) {\n",
            "  Result.Ok(v) => print(v),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " match to_str(3) {\n",
            "  Result.Ok(v) => print(v),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " match keep(4) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "err neg\n3\n4\n");
}

#[test]
fn native_engine_enum_keyword_variants() {
    // Magilingua identifiers that are Rust keywords (`Self`,
    // `crate`, `move`) must not leak into generated Rust as
    // keywords: generated variants are prefix-mangled.
    let dir = TempDir::new("native-enum-keywords");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum E { Self(Int), Crate(Int), move(Int) }\n",
            "fn main() {\n",
            " print(str(E.Self(1)))\n",
            " print(str(E.Crate(2)))\n",
            " print(str(E.move(3)))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "E.Self(1)\nE.Crate(2)\nE.move(3)\n");
}

#[test]
fn native_engine_empty_enum() {
    // A zero-variant enum generates an unreachable display arm
    // instead of a non-exhaustive match rustc failure.
    let dir = TempDir::new("native-enum-empty");
    let file = dir.write(
        "prog.magilingua",
        "enum E { }\nfn main() { print(\"hi\") }\n",
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "hi\n");
}

#[test]
fn native_engine_try_option_in_contract() {
    // Option contract escape: consumed as main's return value
    // (discarded by the host), abandoning the rest of main.
    let dir = TempDir::new("native-try-option-contract");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn find(xs: List<Int>) -> Option<Int> {\n",
            " for x in xs {\n",
            "  if x == 2 { return Some(x) }\n",
            " }\n",
            " None\n",
            "}\n",
            "fn g() -> Option<Int>\n",
            "    requires find([1])? == 2\n",
            "{ Some(9) }\n",
            "fn main() {\n",
            " print(\"before\")\n",
            " match g() {\n",
            "  Option.Some(v) => print(str(v)),\n",
            "  Option.None => print(\"none\"),\n",
            " }\n",
            " print(\"after\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "before\n");
}

#[test]
fn native_engine_try_in_while_cond() {
    let dir = TempDir::new("native-try-while");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn step(n: Int) -> Result<Int, Str> { if n >= 3 { Err(\"stop\") } else { Ok(n) } }\n",
            "fn run_all() -> Result<Int, Str> {\n",
            " let mut n = 0\n",
            " while step(n)? < 3 {\n",
            "  n = n + 1\n",
            " }\n",
            " Ok(n)\n",
            "}\n",
            "fn main() {\n",
            " match run_all() {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "err stop\n");
}

#[test]
fn native_engine_body_try_ensures_run() {
    // A body `?` escape becomes the function's result and its
    // `ensures` run on it (here: trap E0502).
    let dir = TempDir::new("native-try-ensures-body");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn may(x: Int) -> Result<Int, Str> { if x > 0 { Ok(x) } else { Err(\"neg\") } }\n",
            "fn run_it(x: Int) -> Result<Int, Str>\n",
            "    ensures result == Ok(999)\n",
            "{\n",
            " let v = may(x)?\n",
            " Ok(v)\n",
            "}\n",
            "fn main() {\n",
            " print(\"before\")\n",
            " let r = run_it(-1)\n",
            " print(\"after\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(!output.status.success(), "got: {}", stdout(&output));
    assert!(
        stdout(&output).contains("before"),
        "got: {}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("E0502"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_test_body_contract_escape() {
    // A contract escape reaching a test body is a pass (the
    // rest of the test body is abandoned), like tree Return.
    let dir = TempDir::new("native-test-escape");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn may(x: Int) -> Result<Int, Str> { if x == 1 { Ok(x) } else { Err(\"bad\") } }\n",
            "fn guarded() -> Result<Int, Str>\n",
            "    requires may(2)? == 1\n",
            "{ Ok(1) }\n",
            "test \"escapes\" {\n",
            " let r = guarded()\n",
            " assert_eq(1, 2)\n",
            "}\n",
            "fn main() { print(\"main\") }\n",
        ),
    );
    let output = run(
        &["test", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(
        output.status.success(),
        "got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("escapes"),
        "got: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_try_never_unwrap() {
    // `?` on a `Never`-Ok operand (`Err(_)` ctor/variable):
    // the unwrapped `!` value is coerced to the return Ok type
    // so it is concrete in un-guided contexts (contract Eq,
    // while conditions, bindings).
    let dir = TempDir::new("native-try-never");
    for (tag, src, expected) in [
        (
            "contract-eq",
            concat!(
                "fn f() -> Result<Int, Str>\n",
                "    requires Err(\"e\")? == 1\n",
                "{ Ok(2) }\n",
                "fn main() {\n",
                " match f() {\n",
                "  Result.Ok(v) => print(str(v)),\n",
                "  Result.Err(e) => print(f\"err {e}\"),\n",
                " }\n",
                "}\n",
            ),
            "",
        ),
        (
            "while-var",
            concat!(
                "fn g() -> Result<Int, Str> {\n",
                " let r = Err(\"e\")\n",
                " while r? == 1 { print(\"loop\") }\n",
                " Ok(2)\n",
                "}\n",
                "fn main() {\n",
                " match g() {\n",
                "  Result.Ok(v) => print(str(v)),\n",
                "  Result.Err(e) => print(f\"err {e}\"),\n",
                " }\n",
                "}\n",
            ),
            "err e\n",
        ),
        (
            "let-bind",
            concat!(
                "fn f() -> Result<Int, Str> {\n",
                " let v = Err(\"e\")?\n",
                " Ok(v)\n",
                "}\n",
                "fn main() {\n",
                " match f() {\n",
                "  Result.Ok(v) => print(str(v)),\n",
                "  Result.Err(e) => print(f\"err {e}\"),\n",
                " }\n",
                "}\n",
            ),
            "err e\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", "native"],
            dir.path(),
        );
        assert!(output.status.success(), "{tag}: {}", stdout(&output));
        assert_eq!(stdout(&output), expected, "{tag}");
    }
}

#[test]
fn native_engine_str_pattern_match() {
    // String-literal patterns (top-level and nested in
    // Option/Result/Enum payloads) compile to synthetic
    // bindings + guards; user guards compose after them.
    let dir = TempDir::new("native-str-pattern");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn classify(s: Str) -> Str {\n",
            " match s {\n",
            "  \"hi\" => \"greeting\",\n",
            "  \"bye\" => \"farewell\",\n",
            "  other => f\"other:{other}\",\n",
            " }\n",
            "}\n",
            "fn classify2(s: Str) -> Str {\n",
            " match s {\n",
            "  \"a\\nb\" => \"nl\",\n",
            "  _ => \"other\",\n",
            " }\n",
            "}\n",
            "fn outer(o: Option<Str>) -> Str {\n",
            " match o {\n",
            "  Some(\"hi\") => \"some-hi\",\n",
            "  Some(x) => f\"some:{x}\",\n",
            "  None => \"none\",\n",
            " }\n",
            "}\n",
            "enum E { S(Str), N }\n",
            "fn enum_s(e: E) -> Str {\n",
            " match e {\n",
            "  E.S(\"hi\") => \"enum-hi\",\n",
            "  E.S(x) => f\"enum:{x}\",\n",
            "  E.N => \"enum-n\",\n",
            " }\n",
            "}\n",
            "fn g(s: Str, flag: Bool) -> Str {\n",
            " match s {\n",
            "  \"hi\" if flag => \"hi-flag\",\n",
            "  \"hi\" => \"hi\",\n",
            "  _ => \"other\",\n",
            " }\n",
            "}\n",
            "fn main() {\n",
            " print(classify(\"hi\"))\n",
            " print(classify(\"bye\"))\n",
            " print(classify(\"hey\"))\n",
            " print(classify2(\"a\\nb\"))\n",
            " print(classify2(\"ab\"))\n",
            " print(outer(Some(\"hi\")))\n",
            " print(outer(Some(\"yo\")))\n",
            " print(outer(None))\n",
            " print(enum_s(E.S(\"hi\")))\n",
            " print(enum_s(E.S(\"zz\")))\n",
            " print(enum_s(E.N))\n",
            " print(g(\"hi\", true))\n",
            " print(g(\"hi\", false))\n",
            " print(g(\"yo\", true))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "greeting\nfarewell\nother:hey\nnl\nother\nsome-hi\nsome:yo\nnone\nenum-hi\nenum:zz\nenum-n\nhi-flag\nhi\nother\n"
    );
}

#[test]
fn native_engine_nil_pattern() {
    // `nil` patterns on Nil scrutinees (the last unsupported
    // pattern form): exhaustiveness is discharged by the
    // checker (E0306 without a covering arm), charges match.
    let dir = TempDir::new("native-nil-pattern");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn nothing() { }\n",
            "fn main() {\n",
            " match nothing() {\n",
            "  nil => print(\"was-nil\"),\n",
            " }\n",
            " let u = print(\"side\")\n",
            " match u {\n",
            "  nil => print(\"nil-var\"),\n",
            " }\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "was-nil\nside\nnil-var\n");
}

#[test]
fn native_engine_nil_equality() {
    // Nil == Nil / != and assert_eq on Nil operands (the
    // review F1 follow-up): both sides always equal, success
    // charge identical to other scalar types.
    let dir = TempDir::new("native-nil-eq");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn nothing() { }\n",
            "fn main() {\n",
            " assert_eq(nothing(), nothing())\n",
            " assert_eq(print(\"a\"), print(\"b\"))\n",
            " print(str(nothing() == nothing()))\n",
            " print(str(nothing() != nothing()))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "a\nb\ntrue\nfalse\nok\n");
}

#[test]
fn native_engine_record_container_fields() {
    // List/Map/nested-record (and Enum/Option/Result) fields:
    // display via the field type's helper, fieldwise equality
    // mirroring values_equal_at (shared containers shortcut on
    // ptr_eq, so NaN list/record payloads self-equal).
    let dir = TempDir::new("native-record-fields");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type Inner = { x: Int }\n",
            "type P = { xs: List<Int>, m: Map<Str, Int>, inner: Inner, name: Str }\n",
            "enum E { A(Int), B }\n",
            "type Q = { e: E, o: Option<Int>, r: Result<Str, Int> }\n",
            "type PF = { xs: List<Float> }\n",
            "enum EF { V(Float) }\n",
            "type PE = { e: EF }\n",
            "type R = { x: Nil, n: Int }\n",
            "fn main() {\n",
            " let p = P(xs: [1, 2], m: [\"a\": 1], inner: Inner(x: 7), name: \"n\")\n",
            " print(str(p))\n",
            " print(str(p.xs))\n",
            " print(str(p.inner.x))\n",
            " let q = P(xs: [1, 2], m: [\"a\": 1], inner: Inner(x: 7), name: \"n\")\n",
            " print(str(p == q))\n",
            " let nan = 0.0 / 0.0\n",
            " let np = PF(xs: [nan])\n",
            " print(str(np == np))\n",
            " print(str(PF(xs: [nan]) == np))\n",
            " assert_eq(np, np)\n",
            " let shared = [nan]\n",
            " let sa = PF(xs: shared)\n",
            " let sb = PF(xs: shared)\n",
            " print(str(sa == sb))\n",
            " assert_eq(sa, sb)\n",
            " let w = Q(e: E.A(3), o: Some(4), r: Err(9))\n",
            " print(str(w))\n",
            " let r = R(x: print(\"hi\"), n: 3)\n",
            " print(str(r))\n",
            " let se = EF.V(nan)\n",
            " let ea = PE(e: se)\n",
            " let eb = PE(e: se)\n",
            " print(str(ea == eb))\n",
            " assert_eq(ea, eb)\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "{ inner: { x: 7 }, m: [\"a\": 1], name: \"n\", xs: [1, 2] }\n[1, 2]\n7\ntrue\ntrue\nfalse\ntrue\n{ e: E.A(3), o: Option.Some(4), r: Result.Err(9) }\nhi\n{ n: 3, x: nil }\ntrue\nok\n"
    );
}

#[test]
fn native_engine_record_container_charge_boundary() {
    // List literal 32 + ctor 80 + str() 36 + print 52 = 200,
    // identical on both engines (ctor charge is field-count
    // based, field values charge at their own sites).
    let dir = TempDir::new("native-record-fields-charge");
    let file = dir.write(
        "prog.magilingua",
        "type P = { xs: List<Int>, n: Int }\nfn main() { print(str(P(xs: [1, 2], n: 3))) }\n",
    );
    for (budget, ok) in [("199", false), ("200", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
            assert!(
                stdout(&output).contains("200 bytes charged"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_list_containers_basics() {
    // Lists of lists/records/enums/options: display via
    // on-demand helpers, recursive type_of labels, pop/index/
    // for/mutation through shared inner containers.
    let dir = TempDir::new("native-list-containers");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { x: Int, xs: List<Str> }\n",
            "type RS = { s: Str, n: Int }\n",
            "type RM = { m: Map<Str, Str>, n: Int }\n",
            "enum E { A(Int), B }\n",
            "fn main() {\n",
            " let mut xs = [[1, 2], [], [3]]\n",
            " print(str(xs))\n",
            " print(type_of(xs))\n",
            " print(str(pop(xs)))\n",
            " let mut inner = xs[0]\n",
            " push(inner, 99)\n",
            " print(str(xs))\n",
            " let ps = [P(x: 1, xs: [\"a\"]), P(x: 2, xs: [])]\n",
            " print(str(ps))\n",
            " print(type_of(ps))\n",
            " print(str(ps[0].xs))\n",
            " for p in ps { print(str(p.x)) }\n",
            " let es = [E.A(1), E.B]\n",
            " print(str(es))\n",
            " let os = [Some(1), None]\n",
            " print(str(os))\n",
            " print(type_of(os))\n",
            " let mut rs = [P(x: 9, xs: [\"z\"])]\n",
            " print(str(pop(rs)))\n",
            " let z = [[]]\n",
            " print(str(z))\n",
            " let mut rss = [RS(s: \"hello\", n: 1)]\n",
            " print(str(pop(rss)))\n",
            " print(str([RS(s: \"a\", n: 2)] + [RS(s: \"b\", n: 3)]))\n",
            " let mut rms = [RM(m: [\"a\": \"hello\"], n: 1)]\n",
            " print(str(pop(rms)))\n",
            " print(str([RM(m: [\"a\": \"x\"], n: 2)] + [RM(m: [:], n: 3)]))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[[1, 2], [], [3]]\nList<List<Int>>\nOption.Some([3])\n[[1, 2, 99], []]\n[{ x: 1, xs: [\"a\"] }, { x: 2, xs: [] }]\nList<Record>\n[\"a\"]\n1\n2\n[E.A(1), E.B]\n[Option.Some(1), Option.None]\nList<Option>\nOption.Some({ x: 9, xs: [\"z\"] })\n[[]]\nOption.Some({ n: 1, s: \"hello\" })\n[{ n: 2, s: \"a\" }, { n: 3, s: \"b\" }]\nOption.Some({ m: [\"a\": \"hello\"], n: 1 })\n[{ m: [\"a\": \"x\"], n: 2 }, { m: [], n: 3 }]\n"
    );
}

#[test]
fn native_engine_list_containers_nan_eq() {
    // Zipwise list equality with per-element ptr_eq shortcuts:
    // shared NaN inner lists/records self-equal, distinct
    // copies do not (mirroring values_equal_at).
    let dir = TempDir::new("native-list-containers-nan");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { v: Float }\n",
            "fn main() {\n",
            " let nan = 0.0 / 0.0\n",
            " let inner = [nan]\n",
            " let a = [inner]\n",
            " let b = [inner]\n",
            " print(str(a == b))\n",
            " print(str([[nan]] == [[nan]]))\n",
            " assert_eq(a, b)\n",
            " let shared = P(v: nan)\n",
            " print(str([shared] == [shared]))\n",
            " print(str([P(v: nan)] == [P(v: nan)]))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "true\nfalse\ntrue\nfalse\nok\n");
}

#[test]
fn native_engine_list_container_concat_charge() {
    // Concat charges charged_size of the combined list
    // (recursive, shared children counted once): literals
    // 56 + 48, concat 136, str 29, print 29 + 16 = 314.
    let dir = TempDir::new("native-list-concat-charge");
    let file = dir.write(
        "prog.magilingua",
        "fn main() {\n let a = [[1, 2]]\n let b = [[3]]\n let c = a + b\n print(str(c))\n}\n",
    );
    for (budget, ok) in [("313", false), ("314", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
            assert!(
                stdout(&output).contains("314 bytes charged"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_list_containers_shared_enum_charge() {
    // Enum payload dedup in charged_size: the header counts
    // per occurrence but the shared Str payload counts once.
    // e charge 26 + [e] 24 + concat (32 + 2*18 header + 21
    // payload-once) 89 + str 29 + print 29+16 = 264 total.
    let dir = TempDir::new("native-list-enum-charge");
    let file = dir.write(
        "prog.magilingua",
        "enum E { S(Str) }\nfn main() {\n let e = E.S(\"hello\")\n let a = [e]\n let c = a + a\n print(str(c))\n}\n",
    );
    for (budget, ok) in [("263", false), ("264", true)] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
                "--max-memory",
                budget,
            ],
            dir.path(),
        );
        assert_eq!(
            output.status.success(),
            ok,
            "budget {budget}: {}",
            stdout(&output)
        );
        if !ok {
            assert!(
                stdout(&output).contains("E0704"),
                "got: {}",
                stdout(&output)
            );
            assert!(
                stdout(&output).contains("264 bytes charged"),
                "got: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn native_engine_map_container_values() {
    // Map values may be scalar lists, records, enums, or
    // options (incl. pop results): on-demand display helpers,
    // zipwise entrywise equality (shared NaN record values
    // self-equal via the ptr_eq shortcut).
    let dir = TempDir::new("native-map-values");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { v: Float }\n",
            "type FR = { a: List<Float>, b: Int }\n",
            "enum E { A(Int), B }\n",
            "fn show(m: Map<Str, P>) -> Str { str(m) }\n",
            "fn take_opt(o: Option<Option<Int>>) -> Str { str(o) }\n",
            "fn main() {\n",
            " let m = [\"a\": [1, 2], \"b\": []]\n",
            " print(str(m))\n",
            " print(str(m[\"a\"]))\n",
            " let e = [1: E.A(9), 2: E.B]\n",
            " print(str(e))\n",
            " print(show([\"x\": P(v: 1.5)]))\n",
            " let nan = 0.0 / 0.0\n",
            " let shared = P(v: nan)\n",
            " let a = [\"x\": shared]\n",
            " let b = [\"x\": shared]\n",
            " print(str(a == b))\n",
            " print(str([\"x\": P(v: nan)] == [\"x\": P(v: nan)]))\n",
            " assert_eq(a, b)\n",
            " let mut m2: Map<Str, List<Int>> = [:]\n",
            " set(m2, \"k\", [3])\n",
            " print(str(get(m2, \"k\")))\n",
            " print(str([\"b\": [2]] == [\"c\": [2]]))\n",
            " print(str([\"a\": [1], \"b\": [2]] == [\"a\": [1], \"c\": [2]]))\n",
            " let shared_list = [nan]\n",
            " print(str(FR(a: shared_list, b: 1) == FR(a: shared_list, b: 2)))\n",
            " print(str(FR(a: shared_list, b: 1) == FR(a: shared_list, b: 1)))\n",
            " print(take_opt(Some(None)))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[\"a\": [1, 2], \"b\": []]\n[1, 2]\n[1: E.A(9), 2: E.B]\n[\"x\": { v: 1.5 }]\ntrue\nfalse\nOption.Some([3])\nfalse\nfalse\nfalse\ntrue\nOption.Some(Option.None)\nok\n"
    );
}

#[test]
fn native_engine_nested_maps() {
    // Maps as list elements, map values, and Option inners;
    // list-of-records/maps as map values. List nesting stays
    // bounded (triple-nested lists remain E0705).
    let dir = TempDir::new("native-nested-maps");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { v: Float }\n",
            "fn f() -> Option<Map<Str, Int>> { Some([\"a\": 1]) }\n",
            "fn main() {\n",
            " let xs = [[\"a\": 1], [\"b\": 2]]\n",
            " print(str(xs))\n",
            " print(type_of(xs))\n",
            " let mut ys = [[\"a\": 1]]\n",
            " print(str(pop(ys)))\n",
            " let m = [\"outer\": [\"inner\": 42]]\n",
            " print(str(m))\n",
            " print(str(m[\"outer\"][\"inner\"]))\n",
            " print(str(f()))\n",
            " let nan = 0.0 / 0.0\n",
            " let shared = [P(v: nan)]\n",
            " let a = [\"x\": shared]\n",
            " let b = [\"x\": shared]\n",
            " print(str(a == b))\n",
            " print(str([\"x\": [P(v: nan)]] == [\"x\": [P(v: nan)]]))\n",
            " assert_eq(a, b)\n",
            " let mm = [\"a\": [:], \"b\": [\"x\": 1]]\n",
            " print(str(mm))\n",
            " let mut sm: Map<Str, Map<Str, Int>> = [:]\n",
            " set(sm, \"y\", [:])\n",
            " print(str(sm))\n",
            " let mut pl: List<List<Str>> = []\n",
            " push(pl, [])\n",
            " print(str(pl))\n",
            " let im = if true { [:] } else { [\"a\": \"x\"] }\n",
            " print(str(im))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[[\"a\": 1], [\"b\": 2]]\nList<Map>\nOption.Some([\"a\": 1])\n[\"outer\": [\"inner\": 42]]\n42\nOption.Some([\"a\": 1])\ntrue\nfalse\n[\"a\": [], \"b\": [\"x\": 1]]\n[\"y\": []]\n[[]]\n[]\nok\n"
    );
}

#[test]
fn native_engine_result_container_sides() {
    // Result sides may be lists/records/maps (nested_elem_ok
    // types): on-demand display helpers, recursive equality
    // (shared NaN payloads self-equal via ptr_eq shortcuts).
    let dir = TempDir::new("native-result-containers");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { x: Int }\n",
            "fn f(ok: Bool) -> Result<List<Int>, Str> { if ok { Ok([1]) } else { Err(\"no\") } }\n",
            "fn may(x: Int) -> Result<Int, Str> { if x > 0 { Ok(x) } else { Err(\"neg\") } }\n",
            "fn g(x: Int) -> Result<List<Int>, Str> { Ok([may(x)?]) }\n",
            "type RP = { r: Result<List<Int>, Str> }\n",
            "fn main() {\n",
            " print(str(Ok([1, 2])))\n",
            " print(str(Err([\"a\"])))\n",
            " print(str(Ok(P(x: 3))))\n",
            " print(str(f(true)))\n",
            " print(str(f(false)))\n",
            " match g(-1) {\n",
            "  Result.Ok(v) => print(str(v)),\n",
            "  Result.Err(e) => print(f\"err {e}\"),\n",
            " }\n",
            " let nan = 0.0 / 0.0\n",
            " let shared = [nan]\n",
            " let a = Ok(shared)\n",
            " let b = Ok(shared)\n",
            " print(str(a == b))\n",
            " print(str(Ok([nan]) == Ok([nan])))\n",
            " assert_eq(a, b)\n",
            " print(str(RP(r: Ok([1]))))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "Result.Ok([1, 2])\nResult.Err([\"a\"])\nResult.Ok({ x: 3 })\nResult.Ok([1])\nResult.Err(\"no\")\nerr neg\ntrue\nfalse\n{ r: Result.Ok([1]) }\nok\n"
    );
}

#[test]
fn native_engine_result_in_containers() {
    // Result values as list elements, map values, record
    // fields, and nested Result sides — display/size/equality
    // all recurse through the Result arm.
    let dir = TempDir::new("native-result-contents");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn f() -> Result<Result<List<Int>, Str>, Str> { Ok(Ok([1])) }\n",
            "fn main() {\n",
            " let xs = [Ok(1), Err(\"x\")]\n",
            " print(str(xs))\n",
            " print(type_of(xs))\n",
            " let mut ys = [Ok([1, 2]), Err(\"x\")]\n",
            " print(str(pop(ys)))\n",
            " let m = [\"a\": Ok(1), \"b\": Err(\"x\")]\n",
            " print(str(m))\n",
            " print(str(f()))\n",
            " let nan = 0.0 / 0.0\n",
            " let shared = Ok([nan])\n",
            " let a = [shared]\n",
            " let b = [shared]\n",
            " print(str(a == b))\n",
            " print(str([Ok([nan])] == [Ok([nan])]))\n",
            " assert_eq(a, b)\n",
            " print(str([Ok(1)] == [Err(\"x\")]))\n",
            " print(str([Ok(1)] == [Ok(1)]))\n",
            " let sel = match true {\n",
            "  true => [Ok(1)],\n",
            "  false => [Err(\"x\")],\n",
            " }\n",
            " print(str(sel))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[Result.Ok(1), Result.Err(\"x\")]\nList<Result>\nOption.Some(Result.Err(\"x\"))\n[\"a\": Result.Ok(1), \"b\": Result.Err(\"x\")]\nResult.Ok(Result.Ok([1]))\ntrue\nfalse\nfalse\ntrue\n[Result.Ok(1)]\nok\n"
    );
}

#[test]
fn native_engine_never_sided_var_widening() {
    // Guidance cannot retype a variable carrying a Never-sided
    // literal type ([Ok(1)] binds Result<Int, Never>): mixing
    // it with concrete-sided counterparts widens by generated
    // conversion functions at read-only sites (Eq/assert_eq,
    // matching tree outcomes exactly). At value-escaping sites
    // (match/if results), widening is only sound when no
    // List/Map Rc is rebuilt — Result/Option payload widening
    // preserves aliasing and runs; List-level widening severs
    // Rc identity and fails closed E0705 instead of copying.
    let dir = TempDir::new("native-never-var");
    for (tag, src, ok, expected) in [
        (
            "eq",
            "fn main() {\n let a = [Ok(1)]\n print(str(a == [Err(\"x\")]))\n print(str(a == [Ok(1)]))\n}\n",
            true,
            "false\ntrue\n",
        ),
        (
            "assert-eq",
            "fn main() {\n let a = [Ok(1)]\n assert_eq(a, [Err(\"x\")])\n print(\"ok\")\n}\n",
            false,
            "assertion failed: [Result.Ok(1)] != [Result.Err(\"x\")]",
        ),
        (
            "match",
            "fn f(s: Str) -> List<Result<Int, Str>> {\n let a = [Ok(1)]\n match s { \"x\" => a, _ => [Err(\"e\")] }\n}\nfn main() { print(str(f(\"x\"))) }\n",
            false,
            "E0705",
        ),
        (
            "if",
            "fn main() {\n let a = [Ok(1)]\n let m = if true { a } else { [Err(\"e\")] }\n print(str(m))\n}\n",
            false,
            "E0705",
        ),
        (
            "result-payload-aliasing",
            "fn main() {\n let a = Ok([1])\n let mut r = match \"x\" { \"x\" => a, _ => Err(\"e\") }\n match r {\n  Result.Ok(xs) => { let mut ys = xs\n   push(ys, 99) },\n  Result.Err(_) => print(\"err\"),\n }\n print(str(a))\n print(str(r))\n}\n",
            true,
            "Result.Ok([1, 99])",
        ),
        (
            "shared-nan-through-widening",
            "fn main() {\n let nan = 0.0 / 0.0\n let shared = [nan]\n let a = [Ok(shared)]\n print(str(a == [Err(\"x\")]))\n print(str(a == [Ok(shared)]))\n}\n",
            true,
            "false\ntrue\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", "native"],
            dir.path(),
        );
        assert_eq!(output.status.success(), ok, "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains(expected),
            "{tag} expected {expected:?}: {}",
            stdout(&output)
        );
        assert!(
            !stdout(&output).contains("rustc failed"),
            "{tag} leaked a rustc dump: {}",
            stdout(&output)
        );
    }
}

#[test]
fn native_engine_enum_container_payloads() {
    // Enum payloads may be containers (lists/maps/records/
    // enums/options/results): display recurses, equality
    // recurses per payload with ptr_eq shortcuts (shared
    // NaN list payloads self-equal).
    let dir = TempDir::new("native-enum-payloads");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "type P = { x: Int }\n",
            "enum E { L(List<Int>), R(P), M(Map<Str, Int>), O(Option<Int>), N }\n",
            "enum I { A(Int) }\n",
            "enum O { Wrap(I), Empty }\n",
            "fn f(e: E) -> Str {\n",
            " match e {\n",
            "  E.L(xs) => f\"list {xs}\",\n",
            "  E.R(p) => f\"rec {p.x}\",\n",
            "  E.M(m) => f\"map {m}\",\n",
            "  E.O(o) => f\"opt {o}\",\n",
            "  E.N => \"none\",\n",
            " }\n",
            "}\n",
            "fn main() {\n",
            " print(str(E.L([1, 2])))\n",
            " print(str(E.R(P(x: 3))))\n",
            " print(str(E.M([\"a\": 1])))\n",
            " print(str(E.O(Some(3))))\n",
            " print(str(E.O(None)))\n",
            " print(str(O.Wrap(I.A(5))))\n",
            " print(f(E.L([9])))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "E.L([1, 2])\nE.R({ x: 3 })\nE.M([\"a\": 1])\nE.O(Option.Some(3))\nE.O(Option.None)\nO.Wrap(I.A(5))\nlist [9]\n"
    );

    let dir2 = TempDir::new("native-enum-payloads-nan");
    let file2 = dir2.write(
        "prog.magilingua",
        concat!(
            "enum EF { V(List<Float>) }\n",
            "fn main() {\n",
            " let nan = 0.0 / 0.0\n",
            " let shared = [nan]\n",
            " let a = EF.V(shared)\n",
            " let b = EF.V(shared)\n",
            " print(str(a == b))\n",
            " print(str(EF.V([nan]) == EF.V([nan])))\n",
            " assert_eq(a, b)\n",
            " let lst = [a]\n",
            " print(str(lst == [b]))\n",
            " print(\"ok\")\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file2.to_str().unwrap(), "--engine", "native"],
        dir2.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "true\nfalse\ntrue\nok\n");
}

#[test]
fn native_engine_recursive_enums() {
    // Recursive enum types — self, mutual, container-mediated,
    // record-mediated, map-mediated — run on all three engines
    // with identical display, equality, and size behavior
    // (iterative walkers in generated code).
    let dir = TempDir::new("native-recursive-enum");
    for (tag, src, expected) in [
        (
            "self",
            "enum E { V(E), N }\nfn main() { print(str(E.V(E.N) == E.V(E.N)))\n print(str(E.V(E.N))) }\n",
            "true\nE.V(E.N)\n",
        ),
        (
            "mutual",
            concat!(
                "enum A { V(B), N }\n",
                "enum B { W(A), M }\n",
                "fn main() {\n",
                "    let a = A.V(B.W(A.N))\n",
                "    print(str(a))\n",
                "    print(str(a == A.V(B.W(A.N))))\n",
                "    print(str(a == A.V(B.M)))\n",
                "}\n",
            ),
            "A.V(B.W(A.N))\ntrue\nfalse\n",
        ),
        (
            "container",
            concat!(
                "enum E { V(List<E>), N }\n",
                "fn main() {\n",
                "    let e = E.V([E.N, E.V([E.N])])\n",
                "    print(str(e))\n",
                "    print(str(e == E.V([E.N, E.V([E.N])])))\n",
                "    let mut xs: List<E> = []\n",
                "    push(xs, e)\n",
                "    match pop(xs) {\n",
                "        Option.Some(v) => print(str(v)),\n",
                "        Option.None => print(\"empty\"),\n",
                "    }\n",
                "}\n",
            ),
            "E.V([E.N, E.V([E.N])])\ntrue\nE.V([E.N, E.V([E.N])])\n",
        ),
        (
            "record",
            concat!(
                "type P = { x: Int, e: E }\n",
                "enum E { V(P), N }\n",
                "fn main() {\n",
                "    let e = E.V(P(x: 7, e: E.N))\n",
                "    print(str(e))\n",
                "    print(str(e == E.V(P(x: 7, e: E.N))))\n",
                "    print(str(e == E.V(P(x: 8, e: E.N))))\n",
                "}\n",
            ),
            "E.V({ e: E.N, x: 7 })\ntrue\nfalse\n",
        ),
        (
            "map",
            concat!(
                "enum E { V(Map<Str, E>), N }\n",
                "fn main() {\n",
                "    let e = E.V([\"k\": E.V([\"j\": E.N])])\n",
                "    print(str(e))\n",
                "    print(str(e == E.V([\"k\": E.V([\"j\": E.N])])))\n",
                "    print(str(e == E.V([\"k\": E.N])))\n",
                "}\n",
            ),
            "E.V([\"k\": E.V([\"j\": E.N])])\ntrue\nfalse\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag}/{engine}: {}",
                stdout(&output)
            );
            assert_eq!(stdout(&output), expected, "{tag}/{engine}");
            assert!(
                !stdout(&output).contains("rustc failed"),
                "{tag}/{engine} leaked a rustc dump"
            );
        }
    }
}

#[test]
fn native_engine_recursive_enum_globals() {
    // Globals of recursive type: the generated State literal
    // evaluates a finite default (base-case variant search)
    // before initializers overwrite it — a placeholder
    // default would panic at startup. All engines agree.
    let dir = TempDir::new("native-recursive-enum-globals");
    for (tag, src, expected) in [
        (
            "base-case-second-variant",
            "enum E { V(E), N }\nlet g = E.N\nfn main() { print(str(g)) }\n",
            "E.N\n",
        ),
        (
            "annotated-nested",
            "enum E { V(E), N }\nlet g: E = E.V(E.N)\nfn main() { print(str(g)) }\n",
            "E.V(E.N)\n",
        ),
        (
            "container-escape",
            "enum E { V(List<E>) }\nlet g = E.V([])\nfn main() { print(str(g)) }\n",
            "E.V([])\n",
        ),
        (
            "mutual-base-case",
            concat!(
                "enum A { V(B) }\n",
                "enum B { W(A), M }\n",
                "let g = A.V(B.M)\n",
                "fn main() { print(str(g)) }\n",
            ),
            "A.V(B.M)\n",
        ),
        (
            "earlier-global-chain",
            concat!(
                "enum E { V(E), N }\n",
                "let h = E.N\n",
                "let g = E.V(h)\n",
                "fn main() { print(str(g)) }\n",
            ),
            "E.V(E.N)\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag}/{engine}: {}",
                stdout(&output)
            );
            assert_eq!(stdout(&output), expected, "{tag}/{engine}");
        }
    }
}

#[test]
fn native_engine_recursive_enum_deep_display_drop_and_eq() {
    // Values far deeper than any type nesting: display elides
    // at depth 512 exactly like the tree walker (byte-identical
    // output), a 100k-deep value survives a size-charged pop
    // and program-end drop (worker-thread stack), and equality
    // traps E0607 past depth 512 on every engine while a
    // shallow mismatch still short-circuits to false first.
    let dir = TempDir::new("native-recursive-enum-deep");
    let build_loop = concat!(
        "    let mut t = Expr.Num(0)\n",
        "    let mut i = 0\n",
        "    while i < __N__ {\n",
        "        t = Expr.Add(t, Expr.Num(1))\n",
        "        i = i + 1\n",
        "    }\n",
    );
    // Display elision + drop at depth 600.
    let display_src = format!(
        "enum Expr {{ Num(Int), Add(Expr, Expr) }}\nfn main() {{\n{}    print(str(t))\n}}\n",
        build_loop.replace("__N__", "600")
    );
    let file = dir.write("display.magilingua", &display_src);
    let mut outputs = Vec::new();
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "display/{engine}: {}",
            stdout(&output)
        );
        outputs.push(stdout(&output));
    }
    assert_eq!(outputs[0], outputs[1]);
    assert_eq!(outputs[0], outputs[2]);
    assert!(
        outputs[0].contains('\u{2026}'),
        "expected elision: {}",
        outputs[0]
    );

    // 100k-deep build: pop charges the full iterative size,
    // program-end drop tears the chain down without overflow.
    let deep_src = format!(
        concat!(
            "enum Expr {{ Num(Int), Add(Expr, Expr) }}\n",
            "fn main() {{\n",
            "{build}",
            "    let mut xs: List<Expr> = []\n",
            "    push(xs, t)\n",
            "    match pop(xs) {{\n",
            "        Option.Some(e) => print(\"popped\"),\n",
            "        Option.None => print(\"empty\"),\n",
            "    }}\n",
            "    print(str(t == t))\n",
            "}}\n",
        ),
        build = build_loop.replace("__N__", "100000")
    );
    let file = dir.write("deep.magilingua", &deep_src);
    for engine in ["tree", "native"] {
        let output = run(
            &["run", file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "deep/{engine}: {}",
            stdout(&output)
        );
        assert_eq!(stdout(&output), "popped\ntrue\n", "deep/{engine}");
    }

    // Depth 900k: dropping the chain at program end overflows
    // a default 8 MiB stack (the generated binary runs on a
    // 512 MiB worker-thread stack); both engines build and
    // drop it cleanly under a raised step budget.
    let drop_src = format!(
        concat!(
            "enum Expr {{ Num(Int), Add(Expr, Expr) }}\n",
            "fn main() {{\n",
            "{build}",
            "    print(\"built\")\n",
            "}}\n",
        ),
        build = build_loop.replace("__N__", "900000")
    );
    let file = dir.write("drop.magilingua", &drop_src);
    for engine in ["tree", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--max-steps",
                "50000000",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "drop/{engine}: {}",
            stdout(&output)
        );
        assert_eq!(stdout(&output), "built\n", "drop/{engine}");
    }

    // Equality past depth 512 traps E0607 (identical code and
    // message) on all engines; a shallow mismatch wins first.
    let build_fn = concat!(
        "enum Expr { Num(Int), Add(Expr, Expr) }\n",
        "fn build(n: Int) -> Expr {\n",
        "    let mut t = Expr.Num(0)\n",
        "    let mut i = 0\n",
        "    while i < n {\n",
        "        t = Expr.Add(t, Expr.Num(1))\n",
        "        i = i + 1\n",
        "    }\n",
        "    t\n",
        "}\n",
    );
    let trap_file = dir.write(
        "eqtrap.magilingua",
        &format!("{build_fn}fn main() {{ print(str(build(600) == build(600))) }}\n"),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                trap_file.to_str().unwrap(),
                "--engine",
                engine,
                "--json",
            ],
            dir.path(),
        );
        let text = stdout(&output);
        assert!(
            text.contains("\"code\":\"E0607\"")
                && text.contains("values are nested too deeply to compare for equality"),
            "eqtrap/{engine}: {text}"
        );
    }
    let false_file = dir.write(
        "eqfalse.magilingua",
        &format!(
            "{build_fn}fn main() {{\n    let a = Expr.Add(Expr.Num(1), build(600))\n    let b = Expr.Add(Expr.Num(2), build(600))\n    print(str(a == b))\n}}\n"
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &["run", false_file.to_str().unwrap(), "--engine", engine],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "eqfalse/{engine}: {}",
            stdout(&output)
        );
        assert_eq!(stdout(&output), "false\n", "eqfalse/{engine}");
    }
}

#[test]
fn native_engine_recursive_enum_size_charge_boundary() {
    // Walker size charges are byte-exact against the tree
    // model: the minimum --max-memory admitting the charged
    // pop of a 2000-deep tree is identical on tree and
    // native (boundary - 1 traps E0704).
    let dir = TempDir::new("native-recursive-enum-size");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "enum Expr { Num(Int), Add(Expr, Expr) }\n",
            "fn main() {\n",
            "    let mut t = Expr.Num(0)\n",
            "    let mut i = 0\n",
            "    while i < 2000 {\n",
            "        t = Expr.Add(t, Expr.Num(1))\n",
            "        i = i + 1\n",
            "    }\n",
            "    let mut xs: List<Expr> = []\n",
            "    push(xs, t)\n",
            "    match pop(xs) {\n",
            "        Option.Some(e) => print(\"ok\"),\n",
            "        Option.None => print(\"empty\"),\n",
            "    }\n",
            "}\n",
        ),
    );
    let succeeds = |engine: &str, budget: u64| {
        let budget = budget.to_string();
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--max-memory",
                &budget,
            ],
            dir.path(),
        );
        output.status.success() && stdout(&output).contains("ok")
    };
    let (mut lo, mut hi) = (1u64, 4_000_000u64);
    assert!(succeeds("tree", hi), "tree must succeed at the ceiling");
    while lo < hi {
        let mid = (lo + hi) / 2;
        if succeeds("tree", mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    assert!(
        !succeeds("native", lo - 1),
        "native must trap below the boundary"
    );
    assert!(
        succeeds("native", lo),
        "native must succeed at the boundary"
    );
}

#[test]
fn native_display_budget_matches_tree() {
    // Display elision (10,000-node budget) is engine-identical
    // for non-recursive containers too: a wide shared DAG and
    // a giant scalar list render byte-identically (tree
    // elides past the budget; native routes all container
    // display through the budgeted iterative walker).
    let dir = TempDir::new("native-display-budget");
    for (tag, src) in [
        (
            "wide-dag",
            concat!(
                "fn main() {\n",
                "    let inner: List<Int> = [1, 2, 3]\n",
                "    let mut outer: List<List<Int>> = []\n",
                "    let mut i = 0\n",
                "    while i < 20000 {\n",
                "        push(outer, inner)\n",
                "        i = i + 1\n",
                "    }\n",
                "    print(str(outer))\n",
                "}\n",
            ),
        ),
        (
            "giant-scalar-list",
            concat!(
                "fn main() {\n",
                "    let mut xs: List<Int> = []\n",
                "    let mut i = 0\n",
                "    while i < 20000 {\n",
                "        push(xs, i)\n",
                "        i = i + 1\n",
                "    }\n",
                "    print(str(xs))\n",
                "}\n",
            ),
        ),
        (
            "float-keyed-empty-map",
            "fn main() {\n    let m: Map<Float, Int> = [:]\n    print(str(m))\n    print(str(len(m)))\n}\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let mut outputs = Vec::new();
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag}/{engine}: {}",
                stdout(&output)
            );
            outputs.push(stdout(&output));
        }
        assert_eq!(outputs[0], outputs[1], "{tag}: vm diverges from tree");
        assert_eq!(outputs[0], outputs[2], "{tag}: native diverges from tree");
        if tag == "float-keyed-empty-map" {
            assert_eq!(outputs[0], "[]\n0\n", "{tag}");
        } else {
            assert!(
                outputs[0].contains('\u{2026}'),
                "{tag}: expected budget elision"
            );
        }
    }
}

#[test]
fn native_display_late_record_shape_no_renumber() {
    // Walker node indices are positional in the final
    // universe; emissions before late registrations must not
    // bake them in. An adaptor record (cycle-reaching field)
    // displayed alongside a second registered record shape
    // (whose field types register display roots during
    // emission) must not renumber the first record's node.
    let dir = TempDir::new("native-display-renumber");
    for (tag, src) in [
        (
            "adaptor-first",
            concat!(
                "enum E { V(E), N }\n",
                "type R1 = { e: E }\n",
                "type R2 = { xs: List<Int> }\n",
                "fn main() {\n",
                "    let r = R1(e: E.V(E.N))\n",
                "    print(str(r))\n",
                "}\n",
            ),
        ),
        (
            "adaptor-second",
            concat!(
                "enum E { V(E), N }\n",
                "type R2 = { xs: List<Int> }\n",
                "type R1 = { e: E }\n",
                "fn main() {\n",
                "    let r = R1(e: E.V(E.N))\n",
                "    print(str(r))\n",
                "}\n",
            ),
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &["run", file.to_str().unwrap(), "--engine", engine],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag}/{engine}: {}",
                stdout(&output)
            );
            assert_eq!(stdout(&output), "{ e: E.V(E.N) }\n", "{tag}/{engine}");
            assert!(
                !stdout(&output).contains("rustc failed"),
                "{tag}/{engine} leaked a rustc dump"
            );
        }
    }
}

#[test]
fn native_engine_deep_lists_and_none_singleton() {
    // Fully recursive list nesting up to the depth cap, and
    // [None] singleton literals (Option<Never> elements).
    let dir = TempDir::new("native-deep-lists");
    let deep17 = format!("{}1{}", "[".repeat(17), "]".repeat(17));
    let src = concat!(
        "fn f() -> List<List<List<Int>>> { [[[7]]] }\n",
        "fn main() {\n",
        " let xs = [None]\n",
        " print(str(xs))\n",
        " print(type_of(xs))\n",
        " let mut ys = [None, Some(1)]\n",
        " print(str(pop(ys)))\n",
        " print(str(f()))\n",
        " print(type_of(f()))\n",
    )
    .to_string()
        + &format!(" let deep = {deep17}\n print(str(deep))\n print(\"ok\")\n}}\n");
    let file = dir.write("prog.magilingua", &src);
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[Option.None]\nList<Option>\nOption.Some(Option.Some(1))\n[[[7]]]\nList<List<List<Int>>>\n"
            .to_string()
            + &deep17 + "\nok\n"
    );

    // Depth 64 (past the old cap of 16, inside the parser's
    // own bound) runs natively: the generated crate pins
    // `#![recursion_limit = "1024"]`, under which rustc's
    // drop-check accepts the deep generated types.
    let deep64 = format!("{}1{}", "[".repeat(64), "]".repeat(64));
    let file = dir.write(
        "deep64.magilingua",
        &format!("fn main() {{\n let x = {deep64}\n print(str(x))\n}}\n"),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), deep64 + "\n");

    // Beyond the parser's nesting bound (and thereby the
    // container cap): a clean diagnostic, never a rustc
    // drop-check overflow dump.
    let deep150 = format!("{}1{}", "[".repeat(150), "]".repeat(150));
    let file = dir.write(
        "deep150.magilingua",
        &format!("fn main() {{\n let x = {deep150}\n print(str(x))\n}}\n"),
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--json",
        ],
        dir.path(),
    );
    assert!(!output.status.success(), "got: {}", stdout(&output));
    assert!(
        stdout(&output).contains("E0208"),
        "expected clean E0208: {}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains("rustc failed"),
        "leaked a rustc dump: {}",
        stdout(&output)
    );
}

#[test]
fn native_engine_float_map_keys() {
    // Float-keyed maps from signatures are representable
    // (empty only — every key operation traps E0312 at runtime
    // after the key charge, exactly like tree).
    let dir = TempDir::new("native-float-keys");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn show(m: Map<Float, Int>) -> Str { str(m) }\n",
            "fn main() {\n",
            " print(show([:]))\n",
            " let m: Map<Float, Int> = [:]\n",
            " print(str(keys(m)))\n",
            " print(str(len(m)))\n",
            " print(type_of(m))\n",
            " print(str(m == [:]))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "[]\n[]\n0\nMap\ntrue\n");

    // Nested Float-keyed maps (predicate widening): sigs,
    // list elements, enum payloads.
    let file = dir.write(
        "nested.magilingua",
        concat!(
            "enum E { M(Map<Float, Int>) }\n",
            "fn nested(m: Map<Str, Map<Float, Int>>) -> Str { str(m) }\n",
            "fn listed(xs: List<Map<Float, Int>>) -> Str { str(xs) }\n",
            "fn main() {\n",
            " print(nested([\"a\": [:]]))\n",
            " print(listed([[:]]))\n",
            " print(str(E.M([:])))\n",
            "}\n",
        ),
    );
    let output = run(
        &["run", file.to_str().unwrap(), "--engine", "native"],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(stdout(&output), "[\"a\": []]\n[[]]\nE.M([])\n");

    for (tag, src) in [
        (
            "get",
            "fn main() {\n let m: Map<Float, Int> = [:]\n print(str(get(m, 1.5)))\n}\n",
        ),
        (
            "has",
            "fn main() {\n let m: Map<Float, Int> = [:]\n print(str(has(m, 1.5)))\n}\n",
        ),
        (
            "index",
            "fn main() {\n let m: Map<Float, Int> = [:]\n print(str(m[1.5]))\n}\n",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--json",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains("E0312"),
            "{tag} expected E0312: {}",
            stdout(&output)
        );
        assert!(
            stdout(&output).contains("Float cannot be a map key"),
            "{tag} expected trap message: {}",
            stdout(&output)
        );
        assert!(
            !stdout(&output).contains("rustc failed"),
            "{tag} leaked a rustc dump: {}",
            stdout(&output)
        );
    }
}

#[test]
fn native_engine_fs_builtins() {
    // read_file/write_file in the generated binary: sandboxed
    // under --fs-root with the tree walker's E0703 escape
    // traps, Err(io message) results, parent creation on
    // write, and the fs effect gate — all matching tree.
    let dir = TempDir::new("native-fs");
    dir.write("data.txt", "hello\n");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            "    match read_file(\"data.txt\") {\n",
            "        Result.Ok(t) => print(t),\n",
            "        Result.Err(e) => print(f\"err:{e}\"),\n",
            "    }\n",
            "    match read_file(\"missing.txt\") {\n",
            "        Result.Ok(t) => print(t),\n",
            "        Result.Err(e) => print(f\"err:{e}\"),\n",
            "    }\n",
            "    match write_file(\"no/dir/out.txt\", \"content\") {\n",
            "        Result.Ok(_) => print(\"wrote\"),\n",
            "        Result.Err(e) => print(f\"werr:{e}\"),\n",
            "    }\n",
            "    match read_file(\"no/dir/out.txt\") {\n",
            "        Result.Ok(t) => print(t),\n",
            "        Result.Err(e) => print(f\"rerr:{e}\"),\n",
            "    }\n",
            "}\n",
        ),
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--allow",
            "io,fs",
            "--fs-root",
            dir.path().to_str().unwrap(),
        ],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "hello\n\nerr:No such file or directory (os error 2)\nwrote\ncontent\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("no/dir/out.txt")).unwrap(),
        "content"
    );

    // Escape traps E0703 at the call span; denial traps E0401.
    for (tag, src, code) in [
        (
            "escape",
            "fn main() {\n match read_file(\"../outside.txt\") {\n  Result.Ok(t) => print(t),\n  Result.Err(e) => print(f\"err:{e}\"),\n }\n}\n",
            "E0703",
        ),
        (
            "denied",
            "fn main() {\n match read_file(\"data.txt\") {\n  Result.Ok(t) => print(t),\n  Result.Err(e) => print(f\"err:{e}\"),\n }\n}\n",
            "E0401",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let allow = if tag == "denied" { "io" } else { "io,fs" };
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--allow",
                allow,
                "--fs-root",
                dir.path().to_str().unwrap(),
                "--json",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains(code),
            "{tag} expected {code}: {}",
            stdout(&output)
        );
        assert!(
            !stdout(&output).contains("rustc failed"),
            "{tag} leaked a rustc dump: {}",
            stdout(&output)
        );
    }
}

#[test]
fn native_engine_string_numeric_builtins() {
    // The pure string/numeric builtin surface (trim, contains,
    // starts_with, ends_with, chars, parse_int, parse_float,
    // abs, min, max) plus panic/clock_ms/rand_int with the
    // deterministic seed — all matching tree exactly.
    let dir = TempDir::new("native-builtins2");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let padded = \"  hi  \"\n",
            " print(f\"[{trim(padded)}]\")\n",
            " print(str(contains(\"hello\", \"ell\")))\n",
            " print(str(starts_with(\"hello\", \"he\")))\n",
            " print(str(ends_with(\"hello\", \"lo\")))\n",
            " print(str(chars(\"héllo\")))\n",
            " print(str(parse_int(\" 42 \")))\n",
            " print(str(parse_int(\"abc\")))\n",
            " print(str(parse_float(\"1.5\")))\n",
            " print(str(parse_float(\"inf\")))\n",
            " print(str(abs(-5)))\n",
            " print(str(abs(-5.5)))\n",
            " print(str(min(3, 7)))\n",
            " print(str(max(3, 7)))\n",
            " print(str(min(2.5, 1.5)))\n",
            " print(str(rand_int(0, 100)))\n",
            " print(str(rand_int(0, 100)))\n",
            " print(type_of(clock_ms()))\n",
            "}\n",
        ),
    );
    let output = run(
        &[
            "run",
            file.to_str().unwrap(),
            "--engine",
            "native",
            "--allow",
            "io,fs,time,rand",
            "--seed",
            "42",
        ],
        dir.path(),
    );
    assert!(output.status.success(), "got: {}", stdout(&output));
    assert_eq!(
        stdout(&output),
        "[hi]\ntrue\ntrue\ntrue\n[\"h\", \"é\", \"l\", \"l\", \"o\"]\nOption.Some(42)\nOption.None\nOption.Some(1.5)\nOption.None\n5\n5.5\n3\n7\n1.5\n0\n98\nInt\n"
    );

    // panic traps E0605 with the message; rand range and
    // effect denials trap identically.
    for (tag, src, needle) in [
        ("panic", "fn main() { panic(\"boom\") }\n", "E0605"),
        (
            "rand-range",
            "fn main() { print(str(rand_int(5, 5))) }\n",
            "requires low < high, found [5, 5)",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                "native",
                "--allow",
                "io,fs,time,rand",
                "--json",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{tag}: {}", stdout(&output));
        assert!(
            stdout(&output).contains(needle),
            "{tag} expected {needle}: {}",
            stdout(&output)
        );
        assert!(
            !stdout(&output).contains("rustc failed"),
            "{tag} leaked a rustc dump: {}",
            stdout(&output)
        );
    }
}

#[test]
fn rand_int_full_range_all_engines() {
    // Full-range rand_int: the u64 remainder can exceed
    // i64::MAX; computing the offset in i128 keeps results
    // in-range on every engine (previously the tree walker
    // panicked the host in debug builds).
    let dir = TempDir::new("rand-full-range");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() {\n",
            " let lo = 0 - 9223372036854775807 - 1\n",
            " let hi = 9223372036854775807\n",
            " let a = rand_int(lo, hi)\n",
            " let b = rand_int(lo, hi)\n",
            " print(str(a >= lo and a < hi))\n",
            " print(str(b >= lo and b < hi))\n",
            " print(str(a))\n",
            " print(str(b))\n",
            " print(str(rand_int(0, 100)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io,rand",
                "--seed",
                "42",
            ],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(
            stdout(&output),
            "true\ntrue\n-2968352952645082208\n5206701389886729690\n46\n",
            "{engine}"
        );
    }
}

#[test]
fn deep_value_teardown_completes() {
    // A 100k-deep value built within the step budget must not
    // abort the process while the interpreter drops it at
    // shutdown (buffered output would be lost without the
    // iterative teardown).
    let dir = TempDir::new("deep-teardown");
    let file = dir.write(
        "prog.magilingua",
        "enum T { Leaf(Int), Node(T) }\nfn main() {\n let mut a = T.Leaf(0)\n let mut i = 0\n while i < 100000 {\n  a = T.Node(a)\n  i = i + 1\n }\n print(\"done\")\n}\n",
    );
    let output = run(&["run", file.to_str().unwrap()], dir.path());
    assert!(
        output.status.success(),
        "deep teardown must complete, got: {} {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "done\n");
}

#[test]
fn sort_builtin_all_engines() {
    // `sort` returns a new ascending list for List<Int>/Float/Str
    // on all three engines; the input list is unchanged.
    let dir = TempDir::new("sort-builtin");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            " let xs = [3, 1, 2, 1]\n",
            " print(str(sort(xs)))\n",
            " print(str(xs))\n",
            " print(str(sort([2.5, 1.5, -0.5])))\n",
            " print(str(sort([\"banana\", \"apple\", \"cherry\"])))\n",
            " let empty: List<Int> = []\n",
            " print(str(sort(empty)))\n",
            " print(str(sort([7])))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(output.status.success(), "{engine}: {}", stdout(&output));
        assert_eq!(
            stdout(&output),
            "[1, 1, 2, 3]\n[3, 1, 2, 1]\n[-0.5, 1.5, 2.5]\n[\"apple\", \"banana\", \"cherry\"]\n[]\n[7]\n",
            "{engine}"
        );
    }
}

#[test]
fn sort_checker_and_nan_errors() {
    let dir = TempDir::new("sort-errors");
    // Element types without an ordering usable by sort, and
    // non-list arguments, are checker errors naming the builtin.
    for (tag, src) in [
        (
            "bool-list",
            "fn main() { print(str(sort([true, false]))) }\n",
        ),
        ("non-list", "fn main() { print(str(sort(3))) }\n"),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(&["check", file.to_str().unwrap()], dir.path());
        assert!(!output.status.success(), "{tag} must not check");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("E0302"), "{tag}: {all}");
        assert!(all.contains("`sort` expects"), "{tag}: {all}");
    }
    // NaN has no partial order: sort traps E0611 on every engine,
    // matching the `<` operator's NaN behavior.
    let file = dir.write(
        "nan.magilingua",
        "fn main() effects(io) {\n let inf = 1e308 * 10.0\n let nan = inf - inf\n print(str(sort([nan, 1.0])))\n}\n",
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{engine} must trap");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("E0611"), "{engine}: {all}");
    }
}

#[test]
fn sort_memory_budget_parity() {
    // Allocation parity is byte-exact across engines (unlike
    // step-trap points): the sort result must be charged exactly
    // once per engine. 5664 is the measured whole-program
    // --max-memory minimum for this program on all three
    // engines; if the allocation model changes, update the pin
    // deliberately. A double charge on tree/VM (the review
    // blocker this pins) raises their minima by charged_size
    // (2416 here) and fails the at-budget arm.
    let dir = TempDir::new("sort-memory-parity");
    let file = dir.write(
        "mem.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            " let mut xs: List<Int> = []\n",
            " let mut i = 100\n",
            " while i > 0 {\n",
            "  push(xs, i)\n",
            "  i = i - 1\n",
            " }\n",
            " print(str(sort(xs)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        for (mem, should_pass) in [("5664", true), ("5663", false)] {
            let output = run(
                &[
                    "run",
                    file.to_str().unwrap(),
                    "--engine",
                    engine,
                    "--allow",
                    "io",
                    "--max-memory",
                    mem,
                ],
                dir.path(),
            );
            if should_pass {
                assert!(
                    output.status.success(),
                    "{engine} at {mem}: {} {}",
                    stdout(&output),
                    String::from_utf8_lossy(&output.stderr)
                );
            } else {
                assert!(!output.status.success(), "{engine} at {mem} must trap");
                let all = format!(
                    "{}{}",
                    stdout(&output),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(all.contains("E0704"), "{engine} at {mem}: {all}");
            }
        }
    }
}

#[test]
fn json_builtins_all_engines() {
    let dir = TempDir::new("json-builtins");
    let file = dir.write("prog.magilingua",
        concat!(
            "fn must(j: Option<Json>) -> Json {\n",
            "    match j {\n",
            "        Option.Some(v) => v,\n",
            "        Option.None => panic(\"missing\"),\n",
            "    }\n",
            "}\n",
            "fn name_of(item: Json) -> Str {\n",
            "    match json_str(must(json_get(item, \"name\"))) {\n",
            "        Option.Some(s) => s,\n",
            "        Option.None => \"?\",\n",
            "    }\n",
            "}\n",
            "fn main() effects(io) {\n",
            "    let doc = parse_json(\"[{\\\"name\\\": \\\"ada\\\", \\\"age\\\": 36}, {\\\"name\\\": \\\"alan\\\", \\\"age\\\": 41.5, \\\"ok\\\": true, \\\"tags\\\": [1, null]}]\")\n",
            "    match doc {\n",
            "        Result.Ok(root) => {\n",
            "            print(json_type(root))\n",
            "            print(str(json_len(root)))\n",
            "            print(name_of(must(json_index(root, 0))))\n",
            "            print(name_of(must(json_index(root, 1))))\n",
            "            let second = must(json_index(root, 1))\n",
            "            print(str(json_float(must(json_get(second, \"age\")))))\n",
            "            print(str(json_bool(must(json_get(second, \"ok\")))))\n",
            "            print(str(json_str(must(json_get(second, \"age\")))))\n",
            "            print(str(json_keys(second)))\n",
            "            print(str(json_index(must(json_get(second, \"tags\")), 1)))\n",
            "            print(to_json(root))\n",
            "            print(str(root))\n",
            "            print(str(json_get(root, \"missing\")))\n",
            "            print(str(json_index(root, 9)))\n",
            "            print(str(parse_json(\"not json\")))\n",
            "            print(str(parse_json(\"{\\\"a\\\":1} trailing\")))\n",
            "            print(str(parse_json(\"[1,]\")))\n",
            "            print(str(parse_json(\"01\")))\n",
            "            print(str(parse_json(\"\\\"\\\\ud83d\\\\ude00\\\"\")))\n",
            "            print(str(parse_json(\"3.5e2\")))\n",
            "            print(str(parse_json(\"9999999999999999999999\")))\n",
            "            print(str(parse_json(\"\\\"a\\\\u0001b\\\"\")))\n",
            "            match parse_json(\"\\\"a\\\\u0001b\\\"\") {\n",
            "                Result.Ok(v) => print(to_json(v)),\n",
            "                Result.Err(e2) => print(e2),\n",
            "            }\n",
            "        },\n",
            "        Result.Err(e) => print(e),\n",
            "    }\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stdout(&output),
            "array\nOption.Some(2)\nada\nalan\nOption.Some(41.5)\nOption.Some(true)\nOption.None\nOption.Some([\"age\", \"name\", \"ok\", \"tags\"])\nOption.Some(null)\n[{\"age\":36,\"name\":\"ada\"},{\"age\":41.5,\"name\":\"alan\",\"ok\":true,\"tags\":[1,null]}]\n[{\"age\":36,\"name\":\"ada\"},{\"age\":41.5,\"name\":\"alan\",\"ok\":true,\"tags\":[1,null]}]\nOption.None\nOption.None\nResult.Err(\"json: invalid literal at offset 0\")\nResult.Err(\"json: trailing characters at offset 8\")\nResult.Err(\"json: expected value at offset 3\")\nResult.Err(\"json: invalid number at offset 1\")\nResult.Ok(\"😀\")\nResult.Ok(350.0)\nResult.Ok(10000000000000000000000.0)\nResult.Ok(\"a\\u0001b\")\n\"a\\u0001b\"\n",
            "{engine}"
        );
    }
}

#[test]
fn json_parse_errors_all_engines() {
    let dir = TempDir::new("json-parse-errors");
    let file = dir.write("prog.magilingua",
        concat!(
            "fn show(r: Result<Json, Str>) -> Str {\n",
            "    match r {\n",
            "        Result.Ok(v) => str(v),\n",
            "        Result.Err(e) => e,\n",
            "    }\n",
            "}\n",
            "fn main() effects(io) {\n",
            "    let a = parse_json(\"{\\\"x\\\": [1, 2.5, \\\"s\\\", null, true], \\\"y\\\": {}}\")\n",
            "    let b = parse_json(\"{\\\"y\\\": {}, \\\"x\\\": [1, 2.5, \\\"s\\\", null, true]}\")\n",
            "    match a {\n",
            "        Result.Ok(ja) => {\n",
            "            print(str(ja == ja))\n",
            "            match b {\n",
            "                Result.Ok(jb) => print(str(ja == jb)),\n",
            "                Result.Err(e) => print(e),\n",
            "            }\n",
            "            match parse_json(\"1\") {\n",
            "                Result.Ok(one) => print(str(ja == one)),\n",
            "                Result.Err(e) => print(e),\n",
            "            }\n",
            "            let mut deep = \"[\"\n",
            "            let mut i = 0\n",
            "            while i < 600 {\n",
            "                deep = deep + \"[\"\n",
            "                i = i + 1\n",
            "            }\n",
            "            print(show(parse_json(deep)))\n",
            "            print(show(parse_json(\"\")))\n",
            "            print(show(parse_json(\"  \")))\n",
            "            print(show(parse_json(\"{\\\"a\\\":1,\\\"a\\\":2}\")))\n",
            "            print(show(parse_json(\"-0.0\")))\n",
            "            print(show(parse_json(\"1e999\")))\n",
            "            print(show(parse_json(\"\\\"bad\\\\x\\\"\")))\n",
            "            print(show(parse_json(\"\\\"\\\\ud83d x\\\"\")))\n",
            "            print(show(parse_json(\"[1 2]\")))\n",
            "            print(show(parse_json(\"[1,2,]\")))\n",
            "            print(show(parse_json(\"{\\\"a\\\" 1}\")))\n",
            "            print(show(parse_json(\"nul\")))\n",
            "            print(show(parse_json(\"9223372036854775807\")))\n",
            "            print(show(parse_json(\"9223372036854775808\")))\n",
            "        },\n",
            "        Result.Err(e) => print(e),\n",
            "    }\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stdout(&output),
            "true\ntrue\nfalse\njson: nesting too deep at offset 512\njson: expected value at offset 0\njson: expected value at offset 2\n{\"a\":2}\n-0.0\njson: number out of range at offset 5\njson: invalid escape at offset 6\njson: unpaired surrogate at offset 7\njson: expected ',' or ']' at offset 3\njson: expected value at offset 5\njson: expected ':' at offset 5\njson: invalid literal at offset 0\n9223372036854775807\n9223372036854776000.0\n",
            "{engine}"
        );
    }
}

#[test]
fn json_equality_and_containers() {
    let dir = TempDir::new("json-equality");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            "    let ja = match parse_json(\"[1, [2, 3]]\") {\n",
            "        Result.Ok(v) => v,\n",
            "        Result.Err(e) => panic(e),\n",
            "    }\n",
            "    let jb = match parse_json(\"[1, [2, 3]]\") {\n",
            "        Result.Ok(v) => v,\n",
            "        Result.Err(e) => panic(e),\n",
            "    }\n",
            "    assert_eq(ja, jb)\n",
            "    print(\"eq-ok\")\n",
            "    print(str(ja != jb))\n",
            "    let xs = [ja, jb]\n",
            "    print(str(xs))\n",
            "    let m: Map<Str, Json> = [\"k\": ja]\n",
            "    print(str(m))\n",
            "    print(type_of(ja))\n",
            "    assert_eq(parse_json(\"1\"), parse_json(\"1\"))\n",
            "    print(\"result-eq-ok\")\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stdout(&output),
            "eq-ok\nfalse\n[[1,[2,3]], [1,[2,3]]]\n[\"k\": [1,[2,3]]]\nJson\nresult-eq-ok\n",
            "{engine}"
        );
    }
}

#[test]
fn json_checker_errors() {
    let dir = TempDir::new("json-checker-errors");
    for (tag, src, needle) in [
        (
            "get-on-str",
            "fn main() { print(str(json_get(\"x\", \"k\"))) }\n",
            "E0302",
        ),
        (
            "parse-non-str",
            "fn main() { print(str(parse_json(42))) }\n",
            "E0302",
        ),
        (
            "accessor-on-int",
            "fn main() { print(str(json_str(3))) }\n",
            "E0302",
        ),
        (
            "for-over-json",
            "fn f(j: Json) -> Int { let mut n = 0\n for x in j { n = n + 1 }\n n }\nfn main() { print(str(f(parse_json(\"1\")))) }\n",
            "E0302",
        ),
        (
            "json-as-map-key",
            "fn main() effects(io) {\n let j = match parse_json(\"1\") { Result.Ok(v) => v, Result.Err(e) => panic(e) }\n let mut m: Map<Json, Int> = [:]\n set(m, j, 2)\n}\n",
            "E0312",
        ),
        (
            "compare-json-str",
            "fn main() effects(io) {\n match parse_json(\"1\") { Result.Ok(v) => print(str(v == \"x\")), Result.Err(e) => print(e) }\n}\n",
            "E0310",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(&["check", file.to_str().unwrap()], dir.path());
        assert!(!output.status.success(), "{tag} must not check");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains(needle), "{tag}: {all}");
    }
}

#[test]
fn json_string_escapes_round_trip() {
    let dir = TempDir::new("json-escapes");
    let file = dir.write(
        "prog.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            "    let src = \"\\\"a\\\\\\\"b\\\\\\\\c\\\\nd\\\\te\\\\u0001f\\\"\"\n",
            "    match parse_json(src) {\n",
            "        Result.Ok(v) => {\n",
            "            print(to_json(v))\n",
            "            print(str(v))\n",
            "            match json_str(v) {\n",
            "                Option.Some(s) => print(s),\n",
            "                Option.None => print(\"none\"),\n",
            "            }\n",
            "            match parse_json(to_json(v)) {\n",
            "                Result.Ok(v2) => print(str(v == v2)),\n",
            "                Result.Err(e) => print(e),\n",
            "            }\n",
            "        },\n",
            "        Result.Err(e) => print(e),\n",
            "    }\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stdout(&output),
            "\"a\\\"b\\\\c\\nd\\te\\u0001f\"\n\"a\\\"b\\\\c\\nd\\te\\u0001f\"\na\"b\\c\nd\te\u{1}f\ntrue\n",
            "{engine}"
        );
    }
}

#[test]
fn json_constructors_all_engines() {
    let dir = TempDir::new("json-constructors");
    let file = dir.write("prog.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            "    let doc = json_object([\n",
            "        \"name\": json_from_str(\"ada\"),\n",
            "        \"age\": json_from_int(36),\n",
            "        \"score\": json_from_float(9.5),\n",
            "        \"ok\": json_from_bool(true),\n",
            "        \"misc\": json_null(),\n",
            "        \"tags\": json_array([json_from_int(1), json_from_str(\"x\"), json_null()]),\n",
            "    ])\n",
            "    print(to_json(doc))\n",
            "    print(str(doc))\n",
            "    print(json_type(doc))\n",
            "    let parsed = match parse_json(\"{\\\"age\\\":36,\\\"misc\\\":null,\\\"name\\\":\\\"ada\\\",\\\"ok\\\":true,\\\"score\\\":9.5,\\\"tags\\\":[1,\\\"x\\\",null]}\") {\n",
            "        Result.Ok(v) => v,\n",
            "        Result.Err(e) => panic(e),\n",
            "    }\n",
            "    print(str(doc == parsed))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stdout(&output),
            "{\"age\":36,\"misc\":null,\"name\":\"ada\",\"ok\":true,\"score\":9.5,\"tags\":[1,\"x\",null]}\n{\"age\":36,\"misc\":null,\"name\":\"ada\",\"ok\":true,\"score\":9.5,\"tags\":[1,\"x\",null]}\nobject\ntrue\n",
            "{engine}"
        );
    }
}

#[test]
fn json_constructor_limits() {
    let dir = TempDir::new("json-constructor-limits");
    // Nesting built by repeated wrapping is capped at the parser
    // bound (512): the 513th level traps E0607 on every engine
    // rather than building a tree whose drop would recurse
    // unboundedly.
    let deep = dir.write(
        "deep.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            " let mut d = json_from_int(0)\n",
            " let mut i = 0\n",
            " while i < 600 {\n",
            "  d = json_array([d])\n",
            "  i = i + 1\n",
            " }\n",
            " print(to_json(d))\n",
            "}\n",
        ),
    );
    // Non-finite floats have no JSON representation: E0611.
    let floaty = dir.write(
        "float.magilingua",
        "fn main() effects(io) {\n let inf = 1e308 * 10.0\n print(to_json(json_from_float(inf)))\n}\n",
    );
    for (file, needle) in [(&deep, "E0607"), (&floaty, "E0611")] {
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &[
                    "run",
                    file.to_str().unwrap(),
                    "--engine",
                    engine,
                    "--allow",
                    "io",
                ],
                dir.path(),
            );
            assert!(!output.status.success(), "{engine} must trap");
            let all = format!(
                "{}{}",
                stdout(&output),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(all.contains(needle), "{engine}: {all}");
        }
    }
}

#[test]
fn json_constructor_checker_errors() {
    let dir = TempDir::new("json-constructor-checker");
    for (tag, src, needle) in [
        (
            "array-of-int",
            "fn main() { print(to_json(json_array([1, 2]))) }\n",
            "E0302",
        ),
        (
            "from-int-str",
            "fn main() { print(to_json(json_from_int(\"x\"))) }\n",
            "E0302",
        ),
        (
            "object-int-value",
            "fn main() { print(to_json(json_object([\"k\": 1]))) }\n",
            "E0302",
        ),
        (
            "null-arity",
            "fn main() { print(to_json(json_null(1))) }\n",
            "E0303",
        ),
    ] {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(&["check", file.to_str().unwrap()], dir.path());
        assert!(!output.status.success(), "{tag} must not check");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains(needle), "{tag}: {all}");
    }
}

#[test]
fn json_constructor_depth_walk_is_charged() {
    // Regression (PR #72 blocker B1): the depth walk behind
    // json_array/json_object ticks per node visited. One shared
    // 5,001-node subtree repeated 2,000 times would otherwise
    // walk ~10M nodes unticked (a CPU bypass within budgets);
    // charged per node, the default step budget traps instead.
    let dir = TempDir::new("json-depth-charged");
    let file = dir.write(
        "walk.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            " let mut text = \"[\"\n",
            " let mut i = 0\n",
            " while i < 5000 {\n",
            "  text = text + \"0,\"\n",
            "  i = i + 1\n",
            " }\n",
            " text = text + \"0]\"\n",
            " match parse_json(text) {\n",
            "  Result.Ok(big) => {\n",
            "   let mut items: List<Json> = []\n",
            "   let mut k = 0\n",
            "   while k < 2000 {\n",
            "    push(items, big)\n",
            "    k = k + 1\n",
            "   }\n",
            "   print(to_json(json_array(items)))\n",
            "  },\n",
            "  Result.Err(e) => print(e),\n",
            " }\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{engine} must trap on steps");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("E0701"), "{engine}: {all}");
    }
}

#[test]
fn sort_by_all_engines() {
    let dir = TempDir::new("sort-by-builtin");
    let file = dir.write("prog.magilingua",
        concat!(
            "type Item = { key: Int, tag: Str }\n",
            "fn main() effects(io) {\n",
            "    let words = [\"banana\", \"fig\", \"cherry\", \"apple\", \"kiwi\", \"plum\"]\n",
            "    print(str(sort_by(words, fn(a: Str, b: Str) -> Bool { if len(a) < len(b) { true } else if len(a) > len(b) { false } else { a < b } })))\n",
            "    print(str(words))\n",
            "    let less_len = fn(a: Str, b: Str) -> Bool { len(a) < len(b) }\n",
            "    print(str(sort_by(words, less_len)))\n",
            "    let items = [Item(key: 2, tag: \"b\"), Item(key: 1, tag: \"a1\"), Item(key: 1, tag: \"a2\"), Item(key: 2, tag: \"b2\")]\n",
            "    print(str(sort_by(items, fn(a: Item, b: Item) -> Bool { a.key < b.key })))\n",
            "    let noisy = fn(a: Int, b: Int) -> Bool {\n",
            "        print(f\"cmp {a} {b}\")\n",
            "        a < b\n",
            "    }\n",
            "    print(str(sort_by([3, 1, 2], noisy)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(
            output.status.success(),
            "{engine}: {} {}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stdout(&output),
            "[\"fig\", \"kiwi\", \"plum\", \"apple\", \"banana\", \"cherry\"]\n[\"banana\", \"fig\", \"cherry\", \"apple\", \"kiwi\", \"plum\"]\n[\"fig\", \"kiwi\", \"plum\", \"apple\", \"banana\", \"cherry\"]\n[{ key: 1, tag: \"a1\" }, { key: 1, tag: \"a2\" }, { key: 2, tag: \"b\" }, { key: 2, tag: \"b2\" }]\ncmp 1 3\ncmp 2 3\ncmp 2 1\ncmp 1 2\n[1, 2, 3]\n",
            "{engine}"
        );
    }
}

#[test]
fn sort_by_comparator_trap() {
    // A trapping comparator propagates its trap (span = the
    // panic site inside the lambda) identically on all engines.
    let dir = TempDir::new("sort-by-trap");
    let file = dir.write(
        "trap.magilingua",
        "fn main() effects(io) {\n print(str(sort_by([1, 2], fn(a: Int, b: Int) -> Bool { panic(\"boom\") })))\n}\n",
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{engine} must trap");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("E0605"), "{engine}: {all}");
        assert!(all.contains("boom"), "{engine}: {all}");
    }
}

#[test]
fn sort_by_checker_effects_and_errors() {
    let dir = TempDir::new("sort-by-effects");
    let cases: &[(&str, &str, &str)] = &[
        (
            "undeclared-fs-comparator",
            "fn main() effects(io) {\n let fsy = fn(a: Int, b: Int) -> Bool {\n  let t = read_file(\"x.txt\")\n  a < b\n }\n print(str(sort_by([2, 1], fsy)))\n}\n",
            "E0403",
        ),
        (
            "contract-effectful",
            "fn f(xs: List<Int>) -> List<Int>\n requires len(sort_by(xs, fn(a: Int, b: Int) -> Bool {\n  print(\"x\")\n  a < b\n })) == len(xs)\n{\n xs\n}\nfn main() effects(io) {\n print(str(f([2, 1])))\n}\n",
            "E0402",
        ),
        (
            "named-fn-comparator",
            "fn cmp(a: Int, b: Int) -> Bool { a < b }\nfn main() { print(str(sort_by([2, 1], cmp))) }\n",
            "E0304",
        ),
        (
            "wrong-param-type",
            "fn main() { print(str(sort_by([2, 1], fn(a: Str, b: Str) -> Bool { a < b }))) }\n",
            "E0302",
        ),
        (
            "one-param-comparator",
            "fn main() { print(str(sort_by([2, 1], fn(a: Int) -> Bool { true }))) }\n",
            "E0302",
        ),
        (
            "non-fn-comparator",
            "fn main() { print(str(sort_by([2, 1], 3))) }\n",
            "E0302",
        ),
        (
            "non-bool-return",
            "fn main() { print(str(sort_by([2, 1], fn(a: Int, b: Int) -> Int { a }))) }\n",
            "E0302",
        ),
    ];
    for (tag, src, needle) in cases {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        let output = run(&["check", file.to_str().unwrap()], dir.path());
        assert!(!output.status.success(), "{tag} must not check");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains(needle), "{tag}: {all}");
    }
}

#[test]
fn sort_by_trap_preserves_comparator_output() {
    // Regression (PR #73 blocker 1): the VM ran each comparator
    // on a child VM and merged its output only on success, so
    // prints from the trapping call vanished on VM only. The
    // merge now happens on the error path too; stdout (incl.
    // the cmp#3 line printed just before panic) must be
    // byte-identical on all engines. The comparison sequence
    // is std sort_by's, identical across engines by design.
    let dir = TempDir::new("sort-by-trap-output");
    let file = dir.write(
        "trap.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            " let mut calls: List<Int> = []\n",
            " let cmp = fn(a: Int, b: Int) -> Bool {\n",
            "  push(calls, len(calls) + 1)\n",
            "  let n = len(calls)\n",
            "  print(f\"cmp#{n} {a} {b}\")\n",
            "  if n == 3 {\n",
            "   panic(\"boom\")\n",
            "  }\n",
            "  a < b\n",
            " }\n",
            " print(str(sort_by([5, 3, 8, 1], cmp)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{engine} must trap");
        // stdout() also carries the trap diagnostic here; the
        // comparator prints are the exact prefix on all engines.
        assert!(
            stdout(&output).starts_with("cmp#1 3 5\ncmp#2 8 5\ncmp#3 5 8\n"),
            "{engine}: {}",
            stdout(&output)
        );
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("E0605"), "{engine}: {all}");
        assert!(all.contains("boom"), "{engine}: {all}");
    }
}

#[test]
fn sort_by_alloc_budget_checked_inside_comparator() {
    // Regression (PR #73 blocker 2): the VM child started its
    // alloc counter at 0, so a comparator crossing --max-memory
    // ran to completion (extra prints/effects) before a merge
    // recheck trapped at the sort_by span with inflated bytes.
    // Counters are now inherited, so the trap fires inside the
    // comparator at the concat span with identical charged
    // bytes on all engines (8633 is the deliberate pin; update
    // it only with an accounting-model change).
    let dir = TempDir::new("sort-by-alloc-budget");
    let file = dir.write(
        "alloc.magilingua",
        concat!(
            "fn main() effects(io) {\n",
            " let mut calls: List<Int> = []\n",
            " let cmp = fn(a: Int, b: Int) -> Bool {\n",
            "  push(calls, len(calls) + 1)\n",
            "  print(f\"cmp#{len(calls)} {a} {b}\")\n",
            "  let mut s = \"x\"\n",
            "  let mut i = 0\n",
            "  while i < 12 {\n",
            "   s = s + s\n",
            "   i = i + 1\n",
            "  }\n",
            "  a < b\n",
            " }\n",
            " print(str(sort_by([5, 3, 8, 1, 9, 2], cmp)))\n",
            "}\n",
        ),
    );
    for engine in ["tree", "vm", "native"] {
        let output = run(
            &[
                "run",
                file.to_str().unwrap(),
                "--engine",
                engine,
                "--allow",
                "io",
                "--max-memory",
                "5000",
            ],
            dir.path(),
        );
        assert!(!output.status.success(), "{engine} must trap");
        let out = stdout(&output);
        assert!(out.starts_with("cmp#1 3 5\n"), "{engine}: {out}");
        assert!(!out.contains("cmp#2"), "{engine}: {out}");
        let all = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(all.contains("E0704"), "{engine}: {all}");
        assert!(
            all.contains("(8633 bytes charged, limit 5000)"),
            "{engine}: {all}"
        );
    }
}
#[test]
fn native_mixed_effect_fn_sigs() {
    // Regression (found in PR #73 review): two `fn` sigs
    // differing only in effects share one params+ret shape.
    // Native identity used to include effects, so both
    // registered and emitted `MgFn_<sig>` (and display/size
    // helpers) twice — rustc E0428 fail-closed as E0705 — and
    // mixed-effect equality failed to unify. STy::Fn no
    // longer carries effects (checker-level only); all
    // three cases must run identically on every engine.
    let dir = TempDir::new("native-mixed-effect-sigs");
    let cases: &[(&str, &str, &str)] = &[
        (
            "mixed-calls",
            concat!(
                "fn main() effects(io) {\n",
                "    let pure = fn(a: Int, b: Int) -> Bool { a < b }\n",
                "    let noisy = fn(a: Int, b: Int) -> Bool effects(io) {\n",
                "        print(\"x\")\n",
                "        a < b\n",
                "    }\n",
                "    print(str(pure(2, 1)))\n",
                "    print(str(noisy(1, 2)))\n",
                "}\n"
            ),
            "false\nx\ntrue\n",
        ),
        (
            "mixed-sort-by",
            concat!(
                "fn main() effects(io) {\n",
                "    let asc = fn(a: Int, b: Int) -> Bool { a < b }\n",
                "    let desc = fn(a: Int, b: Int) -> Bool effects(io) {\n",
                "        print(\"d\")\n",
                "        a > b\n",
                "    }\n",
                "    print(str(sort_by([1, 3, 2], asc)))\n",
                "    print(str(sort_by([1, 3, 2], desc)))\n",
                "}\n"
            ),
            "[1, 2, 3]\nd\nd\nd\nd\n[3, 2, 1]\n",
        ),
        (
            "mixed-display-globals-eq",
            concat!(
                "let gp: fn(Int, Int) -> Bool = fn(a: Int, b: Int) -> Bool { a < b }\n",
                "let gn: fn(Int, Int) -> Bool effects(io) = fn(a: Int, b: Int) -> Bool effects(io) {\n",
                "    print(\"g\")\n",
                "    a > b\n",
                "}\n",
                "fn main() effects(io) {\n",
                "    let pure = fn(a: Int, b: Int) -> Bool { a < b }\n",
                "    let noisy = fn(a: Int, b: Int) -> Bool effects(io) {\n",
                "        print(\"x\")\n",
                "        a < b\n",
                "    }\n",
                "    print(str(pure))\n",
                "    print(str(noisy))\n",
                "    print(str(gp(1, 2)))\n",
                "    print(str(gn(1, 2)))\n",
                "    print(str(pure == noisy))\n",
                "}\n"
            ),
            "fn\nfn\ntrue\ng\nfalse\nfalse\n",
        ),
    ];
    for (tag, src, expected) in cases {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &[
                    "run",
                    file.to_str().unwrap(),
                    "--engine",
                    engine,
                    "--allow",
                    "io",
                ],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag} {engine}: {} {}",
                stdout(&output),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(stdout(&output), *expected, "{tag} {engine}");
        }
    }
}
#[test]
fn native_container_equality() {
    // Regression (PR #74 review follow-up): equality of
    // containers holding `fn` values generated
    // `match (&*x, &*y)` — for iterator reference places
    // that is `&Rc<MgFn<..>>`, so Site patterns mismatched
    // (E0308). And walker/Json element equality embedded
    // `?` inside `.all()` bool closures (E0277). Both
    // arms now normalize with `.as_ref()` and loop
    // instead of `.all()`. Cases must be identical on
    // tree/vm/native.
    let dir = TempDir::new("native-container-equality");
    let cases: &[(&str, &str, &str)] = &[
        (
            "fn-containers",
            concat!(
                "type Holder = { f: fn(Int) -> Int }\n",
                "fn adder(n: Int) -> fn(Int) -> Int {\n",
                "    fn(x: Int) -> Int { x + n }\n",
                "}\n",
                "fn main() effects(io) {\n",
                "    let f = fn(a: Int) -> Int { a + 1 }\n",
                "    let g = fn(a: Int) -> Int { a + 1 }\n",
                "    print(str([f] == [f]))\n",
                "    print(str([f] == [g]))\n",
                "    print(str([[f]] == [[f]]))\n",
                "    let o: Option<fn(Int) -> Int> = Some(f)\n",
                "    print(str(o == Some(f)))\n",
                "    print(str(o == None))\n",
                "    let m: Map<Str, fn(Int) -> Int> = [\"k\": f]\n",
                "    print(str(m == [\"k\": f]))\n",
                "    print(str(m == [\"k\": g]))\n",
                "    print(str(Holder(f: f) == Holder(f: f)))\n",
                "    print(str(Holder(f: f) == Holder(f: g)))\n",
                "    let a1 = adder(1)\n",
                "    let a2 = adder(1)\n",
                "    let a3 = adder(2)\n",
                "    print(str([a1] == [a2]))\n",
                "    print(str([a1] == [a3]))\n",
                "    print(str(f == f))\n",
                "    print(str([f] != [g]))\n",
                "}\n"
            ),
            "true\nfalse\ntrue\ntrue\nfalse\ntrue\nfalse\ntrue\nfalse\ntrue\nfalse\ntrue\ntrue\n",
        ),
        (
            "fn-in-recursive-enum",
            concat!(
                "enum T {\n",
                "    Leaf(fn(Int) -> Int),\n",
                "    Node(T),\n",
                "}\n",
                "fn main() effects(io) {\n",
                "    let f = fn(a: Int) -> Int { a + 1 }\n",
                "    let g = fn(a: Int) -> Int { a + 1 }\n",
                "    let t1 = T.Node(T.Leaf(f))\n",
                "    let t2 = T.Node(T.Leaf(f))\n",
                "    let t3 = T.Node(T.Leaf(g))\n",
                "    print(str(t1 == t2))\n",
                "    print(str(t1 == t3))\n",
                "    print(str([t1] == [t2]))\n",
                "    print(str([t1] == [t3]))\n",
                "}\n"
            ),
            "true\nfalse\ntrue\nfalse\n",
        ),
        (
            "json-and-recursive-enum-containers",
            concat!(
                "enum T {\n",
                "    Leaf(Int),\n",
                "    Node(T),\n",
                "}\n",
                "fn main() effects(io) {\n",
                "    let j1 = match parse_json(\"[1, 2]\") {\n",
                "        Result.Ok(v) => v,\n",
                "        Result.Err(e) => panic(e),\n",
                "    }\n",
                "    print(str([j1] == [j1]))\n",
                "    print(str([T.Leaf(1)] == [T.Leaf(1)]))\n",
                "    print(str([\"k\": j1] == [\"k\": j1]))\n",
                "}\n"
            ),
            "true\ntrue\ntrue\n",
        ),
    ];
    for (tag, src, expected) in cases {
        let file = dir.write(&format!("{tag}.magilingua"), src);
        for engine in ["tree", "vm", "native"] {
            let output = run(
                &[
                    "run",
                    file.to_str().unwrap(),
                    "--engine",
                    engine,
                    "--allow",
                    "io",
                ],
                dir.path(),
            );
            assert!(
                output.status.success(),
                "{tag} {engine}: {} {}",
                stdout(&output),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(stdout(&output), *expected, "{tag} {engine}");
        }
    }
}
