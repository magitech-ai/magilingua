//! The `magilingua` command line: check, run, test, describe, explain, fmt.
//!
//! Agent-first interface rules:
//! - `--json` on every inspecting command emits one JSON object on stdout;
//!   diagnostics go in-band, never mixed into program output.
//! - Exit codes: 0 = success, 1 = diagnostics/trap/test failure,
//!   2 = usage or I/O error.
//! - Program output (`print`) goes to stdout in human mode and into the
//!   `output` field in JSON mode, so it can never corrupt the protocol.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use magilingua::diag::{diagnostics_json, explain};
use magilingua::fmt::format_program;
use magilingua::json::Json;
use magilingua::runtime::{Engine, Policy, run_main, run_test};
use magilingua::{Loaded, describe_json, interface_hash, load, parse_effects, render_diagnostics};

const VERSION: &str = "0.1.0";

const USAGE: &str = "\
magilingua — an agent-native programming language

usage:
  magilingua run <file.magilingua> [options]        run fn main() under a capability policy
  magilingua check <file.magilingua> [--json]       lex, parse, and type/effect-check
  magilingua test <file.magilingua> [--json]        run every `test` block
  magilingua describe <file.magilingua> [--json]    print the semantic interface
  magilingua explain <CODE> [--json]          explain an error/warning code
  magilingua fmt <file.magilingua> [--check|--write]  format (stdout by default)

run/test options:
  --allow io,fs,time,rand|none          grant effects (run default: io; test default: all)
  --fs-root <dir>                       confine filesystem access (run default: cwd;
                                        test default: the source file's directory)
  --max-steps <n>                       step budget before trapping (default 5000000)
  --max-depth <n>                       call-depth cap (default 256)
  --max-memory <bytes>                  cumulative allocation budget (default 268435456)
  --seed <n>                            deterministic rand seed
  --engine tree|vm                    execution engine (default tree)
  --filter <text>                       test only names containing <text> (test)

exit codes: 0 success, 1 diagnostics/trap/test failure, 2 usage/IO error
";

#[derive(Default)]
struct Options {
    json: bool,
    allow: Option<String>,
    fs_root: Option<PathBuf>,
    max_steps: Option<u64>,
    max_depth: Option<usize>,
    max_memory: Option<u64>,
    seed: Option<u64>,
    engine: Option<Engine>,
    filter: Option<String>,
    check_only: bool,
    write: bool,
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&argv) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("error: {message}");
            eprintln!("run `magilingua --help` for usage");
            ExitCode::from(2)
        }
    }
}

fn dispatch(argv: &[String]) -> Result<u8, String> {
    if argv.is_empty() {
        print!("{USAGE}");
        return Ok(2);
    }
    match argv[0].as_str() {
        "--help" | "-h" | "help" => {
            print!("{USAGE}");
            Ok(0)
        }
        "--version" | "-V" | "version" => {
            println!("magilingua {VERSION}");
            Ok(0)
        }
        "run" => cmd_run(&argv[1..]),
        "check" => cmd_check(&argv[1..]),
        "test" => cmd_test(&argv[1..]),
        "describe" => cmd_describe(&argv[1..]),
        "explain" => cmd_explain(&argv[1..]),
        "fmt" => cmd_fmt(&argv[1..]),
        other => Err(format!("unknown command `{other}`")),
    }
}

fn parse_options(args: &[String], start: usize) -> Result<(PathBuf, Options), String> {
    let mut opts = Options::default();
    let mut file: Option<PathBuf> = None;
    let mut i = start;
    while i < args.len() {
        let arg = &args[i];
        let inline_value =
            |name: &str| arg.strip_prefix(&format!("{name}=")).map(|v| v.to_string());
        if arg == "--json" {
            opts.json = true;
        } else if arg == "--check" {
            opts.check_only = true;
        } else if arg == "--write" {
            opts.write = true;
        } else if let Some(value) = inline_value("--allow") {
            opts.allow = Some(value);
        } else if arg == "--allow" {
            i += 1;
            opts.allow = Some(args.get(i).cloned().ok_or("--allow needs a value")?);
        } else if let Some(value) = inline_value("--fs-root") {
            opts.fs_root = Some(PathBuf::from(value));
        } else if arg == "--fs-root" {
            i += 1;
            opts.fs_root = Some(PathBuf::from(
                args.get(i).cloned().ok_or("--fs-root needs a value")?,
            ));
        } else if let Some(value) = inline_value("--max-steps") {
            opts.max_steps = Some(parse_u64(&value)?);
        } else if arg == "--max-steps" {
            i += 1;
            opts.max_steps = Some(parse_u64(args.get(i).ok_or("--max-steps needs a value")?)?);
        } else if let Some(value) = inline_value("--max-depth") {
            opts.max_depth = Some(parse_usize(&value)?);
        } else if arg == "--max-depth" {
            i += 1;
            opts.max_depth = Some(parse_usize(
                args.get(i).ok_or("--max-depth needs a value")?,
            )?);
        } else if let Some(value) = inline_value("--max-memory") {
            opts.max_memory = Some(parse_u64(&value)?);
        } else if arg == "--max-memory" {
            i += 1;
            opts.max_memory = Some(parse_u64(args.get(i).ok_or("--max-memory needs a value")?)?);
        } else if let Some(value) = inline_value("--seed") {
            opts.seed = Some(parse_u64(&value)?);
        } else if arg == "--seed" {
            i += 1;
            opts.seed = Some(parse_u64(args.get(i).ok_or("--seed needs a value")?)?);
        } else if let Some(value) = inline_value("--engine") {
            opts.engine = Some(parse_engine(&value)?);
        } else if arg == "--engine" {
            i += 1;
            opts.engine = Some(parse_engine(args.get(i).ok_or("--engine needs a value")?)?);
        } else if let Some(value) = inline_value("--filter") {
            opts.filter = Some(value);
        } else if arg == "--filter" {
            i += 1;
            opts.filter = Some(args.get(i).cloned().ok_or("--filter needs a value")?);
        } else if arg.starts_with("--") {
            return Err(format!("unknown option `{arg}`"));
        } else if file.is_none() {
            file = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected extra argument `{arg}`"));
        }
        i += 1;
    }
    let file = file.ok_or("missing <file.magilingua> argument")?;
    Ok((file, opts))
}

fn parse_engine(text: &str) -> Result<Engine, String> {
    match text {
        "tree" => Ok(Engine::Tree),
        "vm" => Ok(Engine::Vm),
        other => Err(format!(
            "unknown engine `{other}` (expected `tree` or `vm`)"
        )),
    }
}

fn parse_u64(text: &str) -> Result<u64, String> {
    text.parse::<u64>()
        .map_err(|_| format!("`{text}` is not a non-negative integer"))
}

fn parse_usize(text: &str) -> Result<usize, String> {
    text.parse::<usize>()
        .map_err(|_| format!("`{text}` is not a non-negative integer"))
}

fn read_source(path: &Path) -> Result<(String, String), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok((path.display().to_string(), text))
}

fn source_dir(path: &Path) -> PathBuf {
    path.parent()
        .map(|p| p.to_path_buf())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn build_policy(opts: &Options, file: &Path, is_test: bool) -> Result<Policy, String> {
    let fs_root = opts.fs_root.clone().unwrap_or_else(|| {
        if is_test {
            source_dir(file)
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        }
    });
    // The single home for capability-policy defaults: start from
    // Policy::default() (io-only, cwd root, budgets, seed), then apply
    // the mode choice (test grants every effect) and CLI overrides.
    let mut policy = Policy {
        fs_root,
        ..Policy::default()
    };
    if is_test {
        policy.allowed_effects = magilingua::types::Effect::ALL.iter().copied().collect();
    }
    if let Some(raw) = &opts.allow {
        policy.allowed_effects = parse_effects(raw)?;
    }
    if let Some(steps) = opts.max_steps {
        policy.max_steps = steps;
    }
    if let Some(depth) = opts.max_depth {
        policy.max_depth = depth;
    }
    if let Some(bytes) = opts.max_memory {
        policy.max_alloc_bytes = bytes;
    }
    if let Some(seed) = opts.seed {
        policy.seed = seed;
    }
    if let Some(engine) = opts.engine {
        policy.engine = engine;
    }
    Ok(policy)
}

fn diag_json(loaded: &Loaded) -> Json {
    diagnostics_json(loaded.diagnostics(), Some(loaded.source()))
}

fn cmd_check(args: &[String]) -> Result<u8, String> {
    let (file, opts) = parse_options(args, 0)?;
    let (name, text) = read_source(&file)?;
    let loaded = load(&name, &text);
    let ok = !loaded.has_errors();
    if opts.json {
        println!(
            "{}",
            Json::obj(vec![
                ("ok", Json::Bool(ok)),
                ("diagnostics", diag_json(&loaded)),
            ])
            .render()
        );
    } else {
        print!("{}", render_diagnostics(&loaded));
        if ok {
            eprintln!("check passed: {}", name);
        }
    }
    Ok(if ok { 0 } else { 1 })
}

fn cmd_run(args: &[String]) -> Result<u8, String> {
    let (file, opts) = parse_options(args, 0)?;
    let (name, text) = read_source(&file)?;
    let loaded = load(&name, &text);
    if loaded.has_errors() {
        if opts.json {
            println!(
                "{}",
                Json::obj(vec![
                    ("ok", Json::Bool(false)),
                    ("output", Json::str("")),
                    ("trap", Json::Null),
                    ("diagnostics", diag_json(&loaded)),
                ])
                .render()
            );
        } else {
            print!("{}", render_diagnostics(&loaded));
        }
        return Ok(1);
    }
    let Some((program, checked)) = loaded.ready() else {
        return Ok(1);
    };
    let policy = build_policy(&opts, &file, false)?;
    let result = run_main(program, checked, policy);
    match (&result.trap, opts.json) {
        (_, true) => {
            let trap_json = result
                .trap
                .as_ref()
                .map(|t| t.to_diagnostic().to_json(Some(loaded.source())))
                .unwrap_or(Json::Null);
            println!(
                "{}",
                Json::obj(vec![
                    ("ok", Json::Bool(result.trap.is_none())),
                    ("output", Json::str(result.output.clone())),
                    ("trap", trap_json),
                    ("diagnostics", diag_json(&loaded)),
                ])
                .render()
            );
            Ok(if result.trap.is_none() { 0 } else { 1 })
        }
        (Some(trap), false) => {
            print!("{}", result.output);
            print!(
                "{}",
                trap.to_diagnostic().render_human(Some(loaded.source()))
            );
            Ok(1)
        }
        (None, false) => {
            print!("{}", result.output);
            Ok(0)
        }
    }
}

fn cmd_test(args: &[String]) -> Result<u8, String> {
    let (file, opts) = parse_options(args, 0)?;
    let (name, text) = read_source(&file)?;
    let loaded = load(&name, &text);
    if loaded.has_errors() {
        if opts.json {
            println!(
                "{}",
                Json::obj(vec![
                    ("ok", Json::Bool(false)),
                    ("tests", Json::arr(vec![])),
                    ("diagnostics", diag_json(&loaded)),
                ])
                .render()
            );
        } else {
            print!("{}", render_diagnostics(&loaded));
        }
        return Ok(1);
    }
    let Some((program, checked)) = loaded.ready() else {
        return Ok(1);
    };
    let policy = build_policy(&opts, &file, true)?;
    let filter = opts.filter.as_deref().unwrap_or("");
    let mut results = Vec::new();
    let mut all_ok = true;
    for test in &checked.tests {
        if !filter.is_empty() && !test.name.contains(filter) {
            continue;
        }
        let result = run_test(program, checked, policy.clone(), &test.name);
        let ok = result.trap.is_none();
        all_ok = all_ok && ok;
        if opts.json {
            let trap_json = result
                .trap
                .as_ref()
                .map(|t| t.to_diagnostic().to_json(Some(loaded.source())))
                .unwrap_or(Json::Null);
            results.push(Json::obj(vec![
                ("name", Json::str(test.name.clone())),
                ("ok", Json::Bool(ok)),
                ("output", Json::str(result.output.clone())),
                ("trap", trap_json),
            ]));
        } else if ok {
            println!("PASS {}", test.name);
        } else {
            println!("FAIL {}", test.name);
            print!("{}", result.output);
            if let Some(trap) = &result.trap {
                print!(
                    "{}",
                    trap.to_diagnostic().render_human(Some(loaded.source()))
                );
            }
        }
    }
    if opts.json {
        println!(
            "{}",
            Json::obj(vec![
                ("ok", Json::Bool(all_ok)),
                ("tests", Json::arr(results)),
                ("diagnostics", diag_json(&loaded)),
            ])
            .render()
        );
    } else if all_ok {
        println!("all tests passed");
    }
    Ok(if all_ok { 0 } else { 1 })
}

fn cmd_describe(args: &[String]) -> Result<u8, String> {
    let (file, opts) = parse_options(args, 0)?;
    let (name, text) = read_source(&file)?;
    let loaded = load(&name, &text);
    if loaded.has_errors() {
        if opts.json {
            println!(
                "{}",
                Json::obj(vec![
                    ("ok", Json::Bool(false)),
                    ("diagnostics", diag_json(&loaded)),
                ])
                .render()
            );
        } else {
            print!("{}", render_diagnostics(&loaded));
        }
        return Ok(1);
    }
    let Some((_, checked)) = loaded.ready() else {
        return Ok(1);
    };
    let interface = describe_json(checked);
    if opts.json {
        println!("{}", interface.render());
    } else {
        println!("{}", describe_human(checked));
    }
    Ok(0)
}

fn describe_human(checked: &magilingua::types::Checked) -> String {
    let mut out = String::new();
    if !checked.functions.is_empty() {
        out.push_str("functions:\n");
        for (name, sig) in &checked.functions {
            let params: Vec<String> = sig
                .params
                .iter()
                .map(|(n, t, _)| format!("{n}: {}", t.render()))
                .collect();
            let effects = checked
                .effects
                .get(name)
                .map(magilingua::types::Effect::list)
                .unwrap_or_default();
            out.push_str(&format!(
                "  fn {name}({}) -> {}  effects: [{}]\n",
                params.join(", "),
                sig.ret.render(),
                effects
            ));
            if let Some(doc) = &sig.doc {
                for line in doc.lines() {
                    out.push_str(&format!("    // {line}\n"));
                }
            }
        }
    }
    if !checked.enums.is_empty() {
        out.push_str("enums:\n");
        for (name, info) in &checked.enums {
            let variants: Vec<String> = info
                .variants
                .iter()
                .map(|(variant, payload, _)| {
                    if payload.is_empty() {
                        variant.clone()
                    } else {
                        let rendered: Vec<String> = payload.iter().map(|t| t.render()).collect();
                        format!("{variant}({})", rendered.join(", "))
                    }
                })
                .collect();
            out.push_str(&format!("  enum {name} {{ {} }}\n", variants.join(", ")));
        }
    }
    if !checked.globals.is_empty() {
        out.push_str("globals:\n");
        for (name, ty) in &checked.globals {
            out.push_str(&format!("  let {name}: {}\n", ty.render()));
        }
    }
    if !checked.aliases.is_empty() {
        out.push_str("aliases:\n");
        for (name, ty) in &checked.aliases {
            out.push_str(&format!("  type {name} = {}\n", ty.render()));
        }
    }
    if !checked.tests.is_empty() {
        out.push_str("tests:\n");
        for test in &checked.tests {
            out.push_str(&format!("  test \"{}\"\n", test.name));
        }
    }
    let startup = magilingua::types::Effect::list(&checked.startup_effects);
    out.push_str(&format!("startup_effects: [{startup}]\n"));
    let main_effects = magilingua::types::Effect::list(&checked.main_effects);
    out.push_str(&format!("main_effects: [{main_effects}]\n"));
    out.push_str(&format!("interface_hash: {}\n", interface_hash(checked)));
    out
}

fn cmd_explain(args: &[String]) -> Result<u8, String> {
    let mut json_mode = false;
    let mut code: Option<String> = None;
    for arg in args {
        if arg == "--json" {
            json_mode = true;
        } else if code.is_none() {
            code = Some(arg.clone());
        } else {
            return Err(format!("unexpected argument `{arg}`"));
        }
    }
    let code = code.ok_or("missing <CODE> argument")?;
    match explain(&code) {
        Some(text) => {
            if json_mode {
                println!(
                    "{}",
                    Json::obj(vec![
                        ("code", Json::str(code)),
                        ("explanation", Json::str(text)),
                    ])
                    .render()
                );
            } else {
                println!("{code}: {text}");
            }
            Ok(0)
        }
        None => {
            if json_mode {
                println!(
                    "{}",
                    Json::obj(vec![
                        ("code", Json::str(code.clone())),
                        ("explanation", Json::Null),
                        ("error", Json::str(format!("unknown code `{code}`"))),
                    ])
                    .render()
                );
            } else {
                eprintln!("unknown code `{code}`");
            }
            Err(format!("unknown code `{code}`"))
        }
    }
}

fn cmd_fmt(args: &[String]) -> Result<u8, String> {
    let (file, opts) = parse_options(args, 0)?;
    let (name, text) = read_source(&file)?;
    let loaded = load(&name, &text);
    if loaded.has_errors() {
        if opts.json {
            println!(
                "{}",
                Json::obj(vec![
                    ("ok", Json::Bool(false)),
                    ("diagnostics", diag_json(&loaded)),
                ])
                .render()
            );
        } else {
            print!("{}", render_diagnostics(&loaded));
        }
        return Ok(1);
    }
    let Some((program, _)) = loaded.ready() else {
        return Ok(1);
    };
    let formatted = format_program(program);
    if opts.check_only {
        let differs = formatted != text;
        if opts.json {
            println!(
                "{}",
                Json::obj(vec![
                    ("ok", Json::Bool(!differs)),
                    ("formatted", Json::Bool(!differs)),
                    ("path", Json::str(name.clone())),
                ])
                .render()
            );
        } else if differs {
            eprintln!(
                "{name}: not formatted (run `magilingua fmt {}` or `magilingua fmt --write {}`)",
                name, name
            );
        }
        return Ok(if differs { 1 } else { 0 });
    }
    if opts.write {
        std::fs::write(&file, &formatted)
            .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
        if opts.json {
            println!(
                "{}",
                Json::obj(vec![("ok", Json::Bool(true)), ("path", Json::str(name)),]).render()
            );
        }
        return Ok(0);
    }
    if opts.json {
        println!(
            "{}",
            Json::obj(vec![
                ("ok", Json::Bool(true)),
                ("formatted", Json::str(formatted)),
                ("path", Json::str(name)),
            ])
            .render()
        );
    } else {
        print!("{formatted}");
    }
    Ok(0)
}
