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
pub(crate) mod native;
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

/// One file's text inside the virtual concatenated layout the
/// loader builds: spans in the merged program are byte offsets
/// into the concatenation (segments separated by one newline),
/// and rendering resolves a span to its owning segment.
struct Segment {
    base: usize,
    source: Source,
}

/// Everything learned from loading one source file (and its
/// imports). Fields are private: the ready/error invariant (both
/// `program` and `checked` present exactly when the load pipeline
/// produced them) is encoded by [`Loaded::ready`], so callers
/// never unwrap Options blindly.
pub struct Loaded {
    segments: Vec<Segment>,
    entry_program: Option<ast::Program>,
    program: Option<ast::Program>,
    checked: Option<Checked>,
    diagnostics: Vec<Diagnostic>,
}

impl Loaded {
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.is_error())
    }

    /// The entry file's source (the first segment). For
    /// file-attributed rendering of arbitrary spans use
    /// [`Loaded::locate`].
    pub fn source(&self) -> &Source {
        &self.segments[0].source
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// The entry file's own parsed program (imports unexpanded),
    /// for tools that operate per-file (the formatter).
    pub fn entry_program(&self) -> Option<&ast::Program> {
        self.entry_program.as_ref()
    }

    /// Resolve a virtual-layout span to its owning file source
    /// and the file-local span.
    pub fn locate(&self, span: span::Span) -> (&Source, span::Span) {
        let segment = self
            .segments
            .iter()
            .rev()
            .find(|s| s.base <= span.start)
            .unwrap_or(&self.segments[0]);
        (
            &segment.source,
            span::Span::new(
                span.start.saturating_sub(segment.base),
                span.end.saturating_sub(segment.base),
            ),
        )
    }

    /// One diagnostic as JSON, attributed to its file (see
    /// `Diagnostic::to_json_at`); spanless diagnostics keep the
    /// plain shape.
    pub fn diagnostic_json(&self, diag: &Diagnostic) -> json::Json {
        match diag.span {
            Some(span) => {
                let (source, local) = self.locate(span);
                diag.to_json_at(source, local)
            }
            None => diag.to_json(None),
        }
    }

    /// All diagnostics as a JSON array, file-attributed.
    pub fn diagnostics_json(&self) -> json::Json {
        json::Json::arr(
            self.diagnostics
                .iter()
                .map(|d| self.diagnostic_json(d))
                .collect(),
        )
    }

    /// One diagnostic in human form, attributed to its file.
    pub fn render_diagnostic(&self, diag: &Diagnostic) -> String {
        match diag.span {
            Some(span) => {
                let (source, local) = self.locate(span);
                diag.render_human_at(source, local)
            }
            None => diag.render_human(None),
        }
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

/// Lex, parse, and check `text` attributed to `name`, expanding
/// top-level `import "path"` directives recursively. Imports
/// resolve relative to the importing file, must stay under the
/// entry file's directory tree, may not cycle (diamond imports
/// are included once), and splice their items at the import
/// position into one merged program. Spans in the merged program
/// are byte offsets into a virtual concatenation of the files
/// (see `Loaded::locate`). Never panics on bad input: every
/// failure is a diagnostic with a stable code and span.
pub fn load(name: &str, text: &str) -> Loaded {
    use std::collections::HashSet;
    use std::path::{Component, Path, PathBuf};

    use diag::{E0317, E0318, E0319};
    use span::Span;

    fn normalize_lexical(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for component in path.components() {
            match component {
                Component::RootDir => out.push("/"),
                Component::Prefix(prefix) => out.push(prefix.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                Component::Normal(part) => out.push(part),
            }
        }
        out
    }

    fn absolute_lexical(path: &Path) -> PathBuf {
        if path.is_absolute() {
            normalize_lexical(path)
        } else {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            normalize_lexical(&cwd.join(path))
        }
    }

    fn shift_diags(mut diags: Vec<Diagnostic>, base: usize) -> Vec<Diagnostic> {
        if base > 0 {
            for diag in &mut diags {
                if let Some(span) = &mut diag.span {
                    span.start = span.start.saturating_add(base);
                    span.end = span.end.saturating_add(base);
                }
            }
        }
        diags
    }

    struct Loader {
        root_abs: PathBuf,
        root_canonical: PathBuf,
        segments: Vec<Segment>,
        diagnostics: Vec<Diagnostic>,
        items: Vec<ast::Item>,
        comments: Vec<token::Comment>,
        entry_program: Option<ast::Program>,
        visited: HashSet<PathBuf>,
        failed: bool,
        next_base: usize,
    }

    impl Loader {
        fn process(
            &mut self,
            display: &str,
            abs_path: &Path,
            key: &Path,
            text: &str,
            ancestors: &mut Vec<PathBuf>,
            is_entry: bool,
        ) {
            let base = self.next_base;
            self.segments.push(Segment {
                base,
                source: Source::new(display.to_string(), text.to_string()),
            });
            self.next_base = base + text.len() + 1;
            let lexed = lexer::lex(text);
            if lexed.diagnostics.iter().any(|d| d.is_error()) {
                self.diagnostics
                    .extend(shift_diags(lexed.diagnostics, base));
                self.failed = true;
                return;
            }
            let parsed = parser::parse(lexed.tokens, lexed.comments);
            self.diagnostics
                .extend(shift_diags(parsed.diagnostics, base));
            let Some(mut program) = parsed.program else {
                self.failed = true;
                return;
            };
            if is_entry {
                self.entry_program = Some(ast::Program {
                    items: program.items.clone(),
                    comments: program.comments.clone(),
                });
            }
            ast::shift_program_spans(&mut program, base);
            ancestors.push(key.to_path_buf());
            for item in program.items {
                match item {
                    ast::Item::Import { path, span } => {
                        self.import(&path, span, abs_path, ancestors)
                    }
                    other => self.items.push(other),
                }
            }
            ancestors.pop();
            self.comments.extend(program.comments);
        }

        fn import(
            &mut self,
            raw_path: &str,
            span: Span,
            importing_file_abs: &Path,
            ancestors: &mut Vec<PathBuf>,
        ) {
            let rel = Path::new(raw_path);
            if rel.is_absolute() {
                self.diagnostics.push(Diagnostic::error(
                    E0319,
                    format!("absolute import path `{raw_path}` is not allowed"),
                    span,
                ));
                self.failed = true;
                return;
            }
            let dir = importing_file_abs
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/"));
            let candidate = normalize_lexical(&dir.join(rel));
            if !candidate.starts_with(&self.root_abs) {
                self.diagnostics.push(Diagnostic::error(
                    E0319,
                    format!("import `{raw_path}` escapes the entry file's directory tree"),
                    span,
                ));
                self.failed = true;
                return;
            }
            let canonical = match std::fs::canonicalize(&candidate) {
                Ok(c) => c,
                Err(error) => {
                    self.diagnostics.push(Diagnostic::error(
                        E0318,
                        format!("imported file `{raw_path}` could not be read: {error}"),
                        span,
                    ));
                    self.failed = true;
                    return;
                }
            };
            // Canonical confinement: symlinks inside the tree
            // must not smuggle in files from outside it.
            if !canonical.starts_with(&self.root_canonical) {
                self.diagnostics.push(Diagnostic::error(
                    E0319,
                    format!("import `{raw_path}` escapes the entry file's directory tree"),
                    span,
                ));
                self.failed = true;
                return;
            }
            if canonical.is_dir() {
                self.diagnostics.push(Diagnostic::error(
                    E0318,
                    format!("imported file `{raw_path}` is a directory"),
                    span,
                ));
                self.failed = true;
                return;
            }
            if !canonical.is_file() {
                // FIFOs/devices would block the loader's read
                // forever; imports are regular source files.
                self.diagnostics.push(Diagnostic::error(
                    E0318,
                    format!("imported file `{raw_path}` is not a regular file"),
                    span,
                ));
                self.failed = true;
                return;
            }
            if ancestors.contains(&canonical) {
                self.diagnostics.push(Diagnostic::error(
                    E0317,
                    format!("import cycle through `{raw_path}`"),
                    span,
                ));
                self.failed = true;
                return;
            }
            if self.visited.contains(&canonical) {
                return; // diamond: already included once
            }
            let text = match std::fs::read_to_string(&candidate) {
                Ok(t) => t,
                Err(error) => {
                    self.diagnostics.push(Diagnostic::error(
                        E0318,
                        format!("imported file `{raw_path}` could not be read: {error}"),
                        span,
                    ));
                    self.failed = true;
                    return;
                }
            };
            self.visited.insert(canonical.clone());
            let display = candidate.display().to_string();
            self.process(&display, &candidate, &canonical, &text, ancestors, false);
        }
    }

    let entry_abs = absolute_lexical(Path::new(name));
    let root_abs = entry_abs
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    let entry_key = std::fs::canonicalize(&entry_abs).unwrap_or_else(|_| entry_abs.clone());
    let root_canonical = std::fs::canonicalize(&root_abs).unwrap_or_else(|_| root_abs.clone());
    let mut loader = Loader {
        root_abs,
        root_canonical,
        segments: Vec::new(),
        diagnostics: Vec::new(),
        items: Vec::new(),
        comments: Vec::new(),
        entry_program: None,
        visited: HashSet::from([entry_key.clone()]),
        failed: false,
        next_base: 0,
    };
    let mut ancestors = Vec::new();
    loader.process(name, &entry_abs, &entry_key, text, &mut ancestors, true);
    let Loader {
        segments,
        entry_program,
        items,
        comments,
        diagnostics: mut all_diagnostics,
        failed,
        ..
    } = loader;
    if failed {
        return Loaded {
            segments,
            entry_program,
            program: None,
            checked: None,
            diagnostics: all_diagnostics,
        };
    }
    let program = ast::Program { items, comments };
    let seg_ranges: Vec<(usize, usize)> = segments
        .iter()
        .map(|s| (s.base, s.base + s.source.text.len()))
        .collect();
    let output = check::check_with_segments(&program, &seg_ranges);
    all_diagnostics.extend(output.diagnostics);
    Loaded {
        checked: Some(output.checked),
        program: Some(program),
        segments,
        entry_program,
        diagnostics: all_diagnostics,
    }
}

/// Render diagnostics in human form (used by the CLI default output).
pub fn render_diagnostics(loaded: &Loaded) -> String {
    let mut out = String::new();
    for diag in &loaded.diagnostics {
        out.push_str(&loaded.render_diagnostic(diag));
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
