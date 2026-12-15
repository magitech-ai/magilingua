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
        /// Diamond dedupe keys: (canonical path, namespace
        /// prefix). The same file plain-imported and
        /// `as`-imported loads as two segments (spliced and
        /// namespaced copies coexist); same (path, prefix)
        /// loads once.
        visited: HashSet<(PathBuf, Option<String>)>,
        failed: bool,
        next_base: usize,
    }

    impl Loader {
        fn process(
            &mut self,
            display: &str,
            abs_path: &Path,
            key: &(PathBuf, Option<String>),
            text: &str,
            ancestors: &mut Vec<PathBuf>,
            is_entry: bool,
        ) {
            let (canonical_key, prefix) = key;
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
            // Namespace qualification (see `namespace_rewrite`
            // below): this segment's own declarations take the
            // `import ... as alias` prefix (if any), and
            // qualified references through this file's import
            // aliases resolve to the same dotted names. The
            // entry-file clone above keeps the original source
            // for the formatter.
            {
                let aliases: std::collections::BTreeSet<String> = program
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ast::Item::Import { alias: Some(a), .. } => Some(a.clone()),
                        _ => None,
                    })
                    .collect();
                if prefix.is_some() || !aliases.is_empty() {
                    namespace_rewrite(&mut program.items, prefix.as_deref(), &aliases);
                }
            }
            ast::shift_program_spans(&mut program, base);
            ancestors.push(canonical_key.clone());
            for item in program.items {
                match item {
                    ast::Item::Import { path, alias, span } => {
                        self.import(&path, alias.as_deref(), span, abs_path, ancestors)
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
            alias: Option<&str>,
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
            let visited_key = (canonical.clone(), alias.map(str::to_string));
            if self.visited.contains(&visited_key) {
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
            self.visited.insert(visited_key);
            let display = candidate.display().to_string();
            self.process(
                &display,
                &candidate,
                &(canonical.clone(), alias.map(str::to_string)),
                &text,
                ancestors,
                false,
            );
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
        visited: HashSet::from([(entry_key.clone(), None)]),
        failed: false,
        next_base: 0,
    };
    let mut ancestors = Vec::new();
    loader.process(
        name,
        &entry_abs,
        &(entry_key.clone(), None),
        text,
        &mut ancestors,
        true,
    );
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

/// Namespace qualification for one loaded file segment.
///
/// When the file was imported `as <prefix>`, its top-level
/// declarations are renamed `<prefix>.<name>` (dotted names
/// cannot collide with source identifiers, which contain no
/// dots, and every downstream map — checker, VM, describe —
/// keys on the same strings). References through this file's
/// own import aliases (`lib.helper()`, `lib.Enum.Variant`,
/// `lib.Point` in type position) resolve to the same dotted
/// names. Unqualified references to the segment's own
/// declarations are qualified when a prefix applies. The
/// rewrite is scope-aware: a local binding (parameter, `let`,
/// `for` variable, match binder) shadows declaration and
/// alias heads alike. Spans are untouched (names only), so
/// file-attributed diagnostics still resolve through the
/// segment map. Test declaration *names* (string literals,
/// not identifiers) are not renamed.
fn namespace_rewrite(
    items: &mut [ast::Item],
    prefix: Option<&str>,
    aliases: &std::collections::BTreeSet<String>,
) {
    use std::collections::BTreeSet;

    let own: BTreeSet<String> = items
        .iter()
        .filter_map(|item| match item {
            ast::Item::Fn(decl) => Some(decl.name.clone()),
            ast::Item::Enum(decl) => Some(decl.name.clone()),
            ast::Item::Alias(decl) => Some(decl.name.clone()),
            ast::Item::Global(decl) => Some(decl.name.clone()),
            _ => None,
        })
        .collect();

    fn qualify(prefix: Option<&str>, name: &str) -> String {
        match prefix {
            Some(p) => format!("{p}.{name}"),
            None => name.to_string(),
        }
    }

    fn shadowed(scopes: &[BTreeSet<String>], name: &str) -> bool {
        scopes.iter().any(|frame| frame.contains(name))
    }

    fn rewrite_path(
        path: &mut Vec<String>,
        prefix: Option<&str>,
        aliases: &BTreeSet<String>,
        own: &BTreeSet<String>,
        scopes: &[BTreeSet<String>],
    ) {
        if path.is_empty() {
            return;
        }
        let head = path[0].clone();
        if shadowed(scopes, &head) {
            return;
        }
        if path.len() >= 2 && aliases.contains(&head) {
            path[0] = format!("{head}.{}", path[1]);
            path.remove(1);
            return;
        }
        if prefix.is_some() && own.contains(&head) {
            path[0] = qualify(prefix, &head);
        }
    }

    fn rewrite_type(ty: &mut ast::TypeExpr, prefix: Option<&str>, own: &BTreeSet<String>) {
        match ty {
            ast::TypeExpr::Named { name, args, .. } => {
                // `alias.Type` is already the qualified
                // internal name; leave dotted names alone.
                if !name.contains('.') && own.contains(name.as_str()) {
                    *name = qualify(prefix, name);
                }
                for arg in args {
                    rewrite_type(arg, prefix, own);
                }
            }
            ast::TypeExpr::Record { fields, .. } => {
                for field in fields {
                    rewrite_type(&mut field.ty, prefix, own);
                }
            }
            ast::TypeExpr::Fn { params, ret, .. } => {
                for param in params {
                    rewrite_type(param, prefix, own);
                }
                rewrite_type(ret, prefix, own);
            }
        }
    }

    fn rewrite_pattern(
        pattern: &mut ast::Pattern,
        prefix: Option<&str>,
        aliases: &BTreeSet<String>,
        own: &BTreeSet<String>,
        binders: &mut BTreeSet<String>,
    ) {
        match pattern {
            ast::Pattern::Variant { path, args, .. } => {
                if path.len() >= 2 && aliases.contains(&path[0]) {
                    path[0] = format!("{}.{}", path[0], path[1]);
                    path.remove(1);
                } else if prefix.is_some() && own.contains(&path[0]) {
                    path[0] = qualify(prefix, &path[0].clone());
                }
                for arg in args {
                    rewrite_pattern(arg, prefix, aliases, own, binders);
                }
            }
            ast::Pattern::Bind(name, _) => {
                binders.insert(name.clone());
            }
            _ => {}
        }
    }

    fn rewrite_block(
        block: &mut ast::Block,
        prefix: Option<&str>,
        aliases: &BTreeSet<String>,
        own: &BTreeSet<String>,
        scopes: &mut Vec<BTreeSet<String>>,
        preseed: &[String],
    ) {
        scopes.push(preseed.iter().cloned().collect());
        for stmt in &mut block.stmts {
            rewrite_stmt(stmt, prefix, aliases, own, scopes);
        }
        if let Some(tail) = &mut block.tail {
            rewrite_expr(tail, prefix, aliases, own, scopes);
        }
        scopes.pop();
    }

    fn rewrite_stmt(
        stmt: &mut ast::Stmt,
        prefix: Option<&str>,
        aliases: &BTreeSet<String>,
        own: &BTreeSet<String>,
        scopes: &mut Vec<BTreeSet<String>>,
    ) {
        match stmt {
            ast::Stmt::Let {
                name, ty, value, ..
            } => {
                if let Some(ty) = ty {
                    rewrite_type(ty, prefix, own);
                }
                rewrite_expr(value, prefix, aliases, own, scopes);
                scopes.last_mut().expect("block frame").insert(name.clone());
            }
            ast::Stmt::Assign { target, value, .. } => {
                rewrite_expr(target, prefix, aliases, own, scopes);
                rewrite_expr(value, prefix, aliases, own, scopes);
            }
            ast::Stmt::Expr(expr) => rewrite_expr(expr, prefix, aliases, own, scopes),
            ast::Stmt::Return { value, .. } => {
                if let Some(value) = value {
                    rewrite_expr(value, prefix, aliases, own, scopes);
                }
            }
            ast::Stmt::While { cond, body, .. } => {
                rewrite_expr(cond, prefix, aliases, own, scopes);
                rewrite_block(body, prefix, aliases, own, scopes, &[]);
            }
            ast::Stmt::For {
                name, iter, body, ..
            } => {
                rewrite_expr(iter, prefix, aliases, own, scopes);
                rewrite_block(
                    body,
                    prefix,
                    aliases,
                    own,
                    scopes,
                    std::slice::from_ref(name),
                );
            }
            ast::Stmt::Break(_) | ast::Stmt::Continue(_) => {}
        }
    }

    fn rewrite_expr(
        expr: &mut ast::Expr,
        prefix: Option<&str>,
        aliases: &BTreeSet<String>,
        own: &BTreeSet<String>,
        scopes: &mut Vec<BTreeSet<String>>,
    ) {
        match &mut expr.kind {
            ast::ExprKind::Interp(parts) => {
                for part in parts {
                    if let ast::StrPart::Expr(inner) = part {
                        rewrite_expr(inner, prefix, aliases, own, scopes);
                    }
                }
            }
            ast::ExprKind::Path(path) => {
                rewrite_path(path, prefix, aliases, own, scopes);
            }
            ast::ExprKind::List(items) => {
                for item in items {
                    rewrite_expr(item, prefix, aliases, own, scopes);
                }
            }
            ast::ExprKind::MapLit(entries) => {
                for (key, value) in entries {
                    rewrite_expr(key, prefix, aliases, own, scopes);
                    rewrite_expr(value, prefix, aliases, own, scopes);
                }
            }
            ast::ExprKind::Field(base, ..) => {
                rewrite_expr(base, prefix, aliases, own, scopes);
            }
            ast::ExprKind::Index(base, index) => {
                rewrite_expr(base, prefix, aliases, own, scopes);
                rewrite_expr(index, prefix, aliases, own, scopes);
            }
            ast::ExprKind::Call(callee, args) => {
                rewrite_expr(callee, prefix, aliases, own, scopes);
                for arg in args {
                    rewrite_expr(&mut arg.value, prefix, aliases, own, scopes);
                }
            }
            ast::ExprKind::Unary(_, operand) => {
                rewrite_expr(operand, prefix, aliases, own, scopes);
            }
            ast::ExprKind::Binary(_, lhs, rhs) => {
                rewrite_expr(lhs, prefix, aliases, own, scopes);
                rewrite_expr(rhs, prefix, aliases, own, scopes);
            }
            ast::ExprKind::If(cond, then_block, else_block) => {
                rewrite_expr(cond, prefix, aliases, own, scopes);
                rewrite_block(then_block, prefix, aliases, own, scopes, &[]);
                if let Some(block) = else_block {
                    rewrite_block(block, prefix, aliases, own, scopes, &[]);
                }
            }
            ast::ExprKind::Match(scrutinee, arms) => {
                rewrite_expr(scrutinee, prefix, aliases, own, scopes);
                for arm in arms {
                    let mut binders = BTreeSet::new();
                    rewrite_pattern(&mut arm.pattern, prefix, aliases, own, &mut binders);
                    scopes.push(binders);
                    if let Some(guard) = &mut arm.guard {
                        rewrite_expr(guard, prefix, aliases, own, scopes);
                    }
                    rewrite_expr(&mut arm.body, prefix, aliases, own, scopes);
                    scopes.pop();
                }
            }
            ast::ExprKind::Block(block) => {
                rewrite_block(block, prefix, aliases, own, scopes, &[]);
            }
            ast::ExprKind::Lambda(decl) => {
                for param in &mut decl.params {
                    rewrite_type(&mut param.ty, prefix, own);
                }
                if let Some(ret) = &mut decl.ret {
                    rewrite_type(ret, prefix, own);
                }
                let param_names: Vec<String> = decl.params.iter().map(|p| p.name.clone()).collect();
                rewrite_block(&mut decl.body, prefix, aliases, own, scopes, &param_names);
            }
            ast::ExprKind::Try(inner) => {
                rewrite_expr(inner, prefix, aliases, own, scopes);
            }
            _ => {}
        }
    }

    for item in items.iter_mut() {
        match item {
            ast::Item::Fn(decl) => {
                if prefix.is_some() {
                    decl.name = qualify(prefix, &decl.name.clone());
                }
                for param in &mut decl.params {
                    rewrite_type(&mut param.ty, prefix, &own);
                }
                if let Some(ret) = &mut decl.ret {
                    rewrite_type(ret, prefix, &own);
                }
                let mut scopes: Vec<BTreeSet<String>> =
                    vec![decl.params.iter().map(|p| p.name.clone()).collect()];
                for condition in &mut decl.requires {
                    rewrite_expr(condition, prefix, aliases, &own, &mut scopes);
                }
                for condition in &mut decl.ensures {
                    rewrite_expr(condition, prefix, aliases, &own, &mut scopes);
                }
                rewrite_block(&mut decl.body, prefix, aliases, &own, &mut scopes, &[]);
            }
            ast::Item::Test(decl) => {
                let mut scopes: Vec<BTreeSet<String>> = Vec::new();
                rewrite_block(&mut decl.body, prefix, aliases, &own, &mut scopes, &[]);
            }
            ast::Item::Enum(decl) => {
                if prefix.is_some() {
                    decl.name = qualify(prefix, &decl.name.clone());
                }
                for variant in &mut decl.variants {
                    for payload in &mut variant.payload {
                        rewrite_type(payload, prefix, &own);
                    }
                }
            }
            ast::Item::Alias(decl) => {
                if prefix.is_some() {
                    decl.name = qualify(prefix, &decl.name.clone());
                }
                rewrite_type(&mut decl.ty, prefix, &own);
            }
            ast::Item::Global(decl) => {
                if prefix.is_some() {
                    decl.name = qualify(prefix, &decl.name.clone());
                }
                if let Some(ty) = &mut decl.ty {
                    rewrite_type(ty, prefix, &own);
                }
                let mut scopes: Vec<BTreeSet<String>> = Vec::new();
                rewrite_expr(&mut decl.value, prefix, aliases, &own, &mut scopes);
            }
            ast::Item::Import { .. } => {}
        }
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
