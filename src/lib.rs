//! Magilingua: an agent-native programming language.
//!
//! The library exposes the full pipeline — lexer, parser, checker,
//! interpreter, and formatter — so hosts (including an AI agent harness)
//! can check, run, describe, and format programs without shelling out.

pub mod ast;
mod builtins;
pub mod check;
pub mod diag;
pub mod fmt;
pub(crate) mod fs_sandbox;
pub mod json;
pub mod lexer;
pub mod parser;
pub mod runtime;
pub mod span;
pub mod token;
pub mod types;
pub(crate) mod vm;

use std::collections::BTreeSet;

use diag::Diagnostic;
use span::Source;
use types::{Checked, Effect};

/// Everything learned from loading one source file. Fields are
/// private: the ready/error invariant (both `program` and `checked`
/// present exactly when the load pipeline produced them) is encoded
/// by [`Loaded::ready`], so callers never unwrap Options blindly.
pub struct Loaded {
    source: Source,
    program: Option<ast::Program>,
    checked: Option<Checked>,
    diagnostics: Vec<Diagnostic>,
}

impl Loaded {
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.is_error())
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// The program and its checked form, present exactly when the
    /// load pipeline reached checking. `None` implies diagnostics
    /// containing errors were recorded.
    pub fn ready(&self) -> Option<(&ast::Program, &Checked)> {
        match (&self.program, &self.checked) {
            (Some(program), Some(checked)) => Some((program, checked)),
            _ => None,
        }
    }
}

/// Lex, parse, and check `text` attributed to `name`. Never panics on bad
/// input: every failure is a diagnostic with a stable code and span.
pub fn load(name: &str, text: &str) -> Loaded {
    let source = Source::new(name.to_string(), text.to_string());
    let lexed = lexer::lex(&source.text);
    let mut diagnostics = lexed.diagnostics;
    if diagnostics.iter().any(|d| d.is_error()) {
        return Loaded {
            source,
            program: None,
            checked: None,
            diagnostics,
        };
    }
    let parsed = parser::parse(lexed.tokens, lexed.comments);
    diagnostics.extend(parsed.diagnostics);
    let Some(program) = parsed.program else {
        return Loaded {
            source,
            program: None,
            checked: None,
            diagnostics,
        };
    };
    let output = check::check(&program);
    diagnostics.extend(output.diagnostics);
    Loaded {
        checked: Some(output.checked),
        program: Some(program),
        source,
        diagnostics,
    }
}

/// Render diagnostics in human form (used by the CLI default output).
pub fn render_diagnostics(loaded: &Loaded) -> String {
    let mut out = String::new();
    for diag in &loaded.diagnostics {
        out.push_str(&diag.render_human(Some(&loaded.source)));
    }
    out
}

/// The semantic interface of a checked program without its hash:
/// names, types, declared and inferred effects, tests.
fn interface_without_hash(checked: &Checked) -> json::Json {
    let mut functions = Vec::new();
    for (name, sig) in &checked.functions {
        let params: Vec<json::Json> = sig
            .params
            .iter()
            .map(|(param_name, ty, _)| {
                json::Json::obj(vec![
                    ("name", json::Json::str(param_name.clone())),
                    ("type", json::Json::str(ty.render())),
                ])
            })
            .collect();
        let declared: Vec<json::Json> = sig
            .declared_effects
            .as_ref()
            .map(|set| set.iter().map(|e| json::Json::str(e.name())).collect())
            .unwrap_or_default();
        let inferred: Vec<json::Json> = checked
            .effects
            .get(name)
            .map(|set| set.iter().map(|e| json::Json::str(e.name())).collect())
            .unwrap_or_default();
        functions.push(json::Json::obj(vec![
            ("name", json::Json::str(name.clone())),
            ("params", json::Json::arr(params)),
            ("returns", json::Json::str(sig.ret.render())),
            (
                "declared_effects",
                if sig.declared_effects.is_some() {
                    json::Json::arr(declared)
                } else {
                    json::Json::Null
                },
            ),
            ("effects", json::Json::arr(inferred)),
            (
                "doc",
                sig.doc
                    .clone()
                    .map(json::Json::str)
                    .unwrap_or(json::Json::Null),
            ),
            ("requires", json::Json::int(sig.requires_spans.len() as i64)),
            ("ensures", json::Json::int(sig.ensures_spans.len() as i64)),
        ]));
    }

    let mut enums = Vec::new();
    for (name, info) in &checked.enums {
        let variants: Vec<json::Json> = info
            .variants
            .iter()
            .map(|(variant_name, payload, _)| {
                json::Json::obj(vec![
                    ("name", json::Json::str(variant_name.clone())),
                    (
                        "payload",
                        json::Json::arr(
                            payload
                                .iter()
                                .map(|t| json::Json::str(t.render()))
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect();
        enums.push(json::Json::obj(vec![
            ("name", json::Json::str(name.clone())),
            ("variants", json::Json::arr(variants)),
        ]));
    }

    let globals: Vec<json::Json> = checked
        .globals
        .iter()
        .map(|(name, ty)| {
            json::Json::obj(vec![
                ("name", json::Json::str(name.clone())),
                ("type", json::Json::str(ty.render())),
            ])
        })
        .collect();

    let aliases: Vec<json::Json> = checked
        .aliases
        .iter()
        .map(|(name, ty)| {
            json::Json::obj(vec![
                ("name", json::Json::str(name.clone())),
                ("type", json::Json::str(ty.render())),
            ])
        })
        .collect();

    let tests: Vec<json::Json> = checked
        .tests
        .iter()
        .map(|test| json::Json::str(test.name.clone()))
        .collect();

    json::Json::obj(vec![
        ("functions", json::Json::arr(functions)),
        ("enums", json::Json::arr(enums)),
        ("globals", json::Json::arr(globals)),
        ("aliases", json::Json::arr(aliases)),
        ("tests", json::Json::arr(tests)),
        (
            "startup_effects",
            json::Json::arr(
                checked
                    .startup_effects
                    .iter()
                    .map(|e| json::Json::str(e.name()))
                    .collect(),
            ),
        ),
        (
            "main_effects",
            json::Json::arr(
                checked
                    .main_effects
                    .iter()
                    .map(|e| json::Json::str(e.name()))
                    .collect(),
            ),
        ),
    ])
}

/// The interface hash: FNV-1a over the canonical interface JSON
/// *without* the hash field, so its value does not depend on which
/// renderer presents it. This is the only place the hash is computed;
/// every renderer consumes [`interface_hash`].
pub fn interface_hash(checked: &Checked) -> String {
    format!(
        "{:016x}",
        json::fnv1a64(interface_without_hash(checked).render().as_bytes())
    )
}

/// The semantic interface of a checked program, as JSON — the contract
/// an agent programs against: names, types, declared and inferred
/// effects, tests, and the stable [`interface_hash`] that changes iff
/// the interface changes (comment/whitespace edits do not affect it).
pub fn describe_json(checked: &Checked) -> json::Json {
    let hash = interface_hash(checked);
    let mut fields = match interface_without_hash(checked) {
        json::Json::Obj(fields) => fields,
        _ => unreachable!(),
    };
    fields.push(("interface_hash".to_string(), json::Json::str(hash)));
    json::Json::Obj(fields)
}

/// Parse an `--allow` effect list: comma separated, `none` for empty.
pub fn parse_effects(raw: &str) -> Result<BTreeSet<Effect>, String> {
    if raw == "none" {
        return Ok(BTreeSet::new());
    }
    let mut set = BTreeSet::new();
    for part in raw.split(',') {
        let effect = part.trim();
        if effect.is_empty() {
            continue;
        }
        let Some(effect) = Effect::parse(effect) else {
            return Err(format!(
                "unknown effect `{effect}` (known: {})",
                Effect::list(Effect::ALL)
            ));
        };
        set.insert(effect);
    }
    Ok(set)
}
