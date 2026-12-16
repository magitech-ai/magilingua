//! Static semantics: types, mutability, effect inference, contracts, and
//! exhaustiveness. The checker is deliberately conservative: when it cannot
//! prove a property, it asks the programmer (or agent) to make it explicit.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::*;
use crate::builtins::Builtin;
use crate::diag::{
    Diagnostic, E0204, E0205, E0208, E0301, E0302, E0303, E0304, E0305, E0306, E0307, E0308, E0309,
    E0310, E0311, E0312, E0313, E0314, E0315, E0316, E0402, E0403, E0404, W0001, W0401,
};
use crate::span::Span;
use crate::types::*;

pub struct CheckOutput {
    pub checked: Checked,
    pub diagnostics: Vec<Diagnostic>,
}

impl CheckOutput {
    pub fn ok(&self) -> bool {
        !self.diagnostics.iter().any(|d| d.is_error())
    }
}

pub fn check(program: &Program) -> CheckOutput {
    check_with_segments(program, &[(0, usize::MAX)])
}

/// Like [`check`], but the program's spans live in a virtual
/// multi-file layout: `segments` are (base, end) byte ranges per
/// source file, used to attribute doc comments to the file they
/// came from. The loader passes its segment map; single-file
/// callers get the one-segment default via [`check`].
pub(crate) fn check_with_segments(program: &Program, segments: &[(usize, usize)]) -> CheckOutput {
    // Host-built ASTs bypass parser depth bounds; validate
    // iteratively before any recursive walk can overflow the stack.
    if let Some(span) = depth_excess_span(program) {
        return CheckOutput {
            checked: Checked {
                enums: BTreeMap::new(),
                aliases: BTreeMap::new(),
                functions: BTreeMap::new(),
                globals: BTreeMap::new(),
                tests: Vec::new(),
                docs: BTreeMap::new(),
                effects: BTreeMap::new(),
                startup_effects: BTreeSet::new(),
                main_effects: BTreeSet::new(),
            },
            diagnostics: vec![Diagnostic::error(
                E0208,
                format!("program nested too deeply (limit {MAX_AST_DEPTH})"),
                span,
            )],
        };
    }
    let mut checker = Checker::new(program);
    checker.segments = segments.to_vec();
    checker.run();
    CheckOutput {
        checked: checker.finish(),
        diagnostics: checker.diagnostics,
    }
}

const RESERVED_TYPES: &[&str] = &[
    "Int", "Float", "Bool", "Str", "Nil", "List", "Map", "Option", "Result",
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Context {
    Function,
    Global,
    Test,
    #[default]
    None,
}

struct VarInfo {
    ty: Type,
    mutable: bool,
    span: Span,
    used: bool,
    warn_unused: bool,
}

struct Scope {
    vars: BTreeMap<String, VarInfo>,
    warn_unused: bool,
}

impl Scope {
    fn new(warn_unused: bool) -> Self {
        Scope {
            vars: BTreeMap::new(),
            warn_unused,
        }
    }
}

/// Phase context for body checking: which phase is running, the
/// function and return type it belongs to, and contract/loop state.
/// One value, entered and left only through
/// `Checker::enter_phase`/`leave_phase`, so resets have a single
/// home instead of scattered field assignments at every phase site.
#[derive(Clone, Default)]
struct PhaseCtx {
    context: Context,
    current_fn: Option<String>,
    current_ret: Option<Type>,
    in_contract: bool,
    loop_depth: usize,
}

struct Checker<'a> {
    program: &'a Program,
    diagnostics: Vec<Diagnostic>,
    enums: BTreeMap<String, EnumInfo>,
    aliases: BTreeMap<String, Type>,
    enum_decls: BTreeMap<String, &'a EnumDecl>,
    alias_decls: BTreeMap<String, &'a AliasDecl>,
    functions: BTreeMap<String, FnSig>,
    globals: BTreeMap<String, Type>,
    tests: Vec<TestInfo>,
    docs: BTreeMap<String, String>,
    scopes: Vec<Scope>,
    phase: PhaseCtx,
    direct_effects: BTreeMap<String, BTreeSet<Effect>>,
    call_edges: BTreeMap<String, BTreeSet<String>>,
    startup_effects: BTreeSet<Effect>,
    startup_calls: BTreeSet<String>,
    contract_calls: Vec<(String, Span, String)>,
    /// Lambda sites with declared effects, verified against
    /// the fixed-point inference after checking (keyed by
    /// synthetic lambda name, like `direct_effects` keys).
    lambda_decls: Vec<(String, BTreeSet<Effect>, Span)>,
    segments: Vec<(usize, usize)>,
    resolving_aliases: BTreeSet<String>,
    resolved_aliases: BTreeMap<String, Type>,
    effects: BTreeMap<String, BTreeSet<Effect>>,
    main_effects: BTreeSet<Effect>,
}

impl<'a> Checker<'a> {
    fn new(program: &'a Program) -> Self {
        Checker {
            program,
            diagnostics: Vec::new(),
            enums: BTreeMap::new(),
            aliases: BTreeMap::new(),
            enum_decls: BTreeMap::new(),
            alias_decls: BTreeMap::new(),
            functions: BTreeMap::new(),
            globals: BTreeMap::new(),
            tests: Vec::new(),
            docs: BTreeMap::new(),
            scopes: Vec::new(),
            phase: PhaseCtx::default(),
            direct_effects: BTreeMap::new(),
            call_edges: BTreeMap::new(),
            startup_effects: BTreeSet::new(),
            startup_calls: BTreeSet::new(),
            contract_calls: Vec::new(),
            lambda_decls: Vec::new(),
            segments: vec![(0, usize::MAX)],
            resolving_aliases: BTreeSet::new(),
            resolved_aliases: BTreeMap::new(),
            effects: BTreeMap::new(),
            main_effects: BTreeSet::new(),
        }
    }

    /// Enter a checking phase with a fresh context. This and
    /// `leave_phase` are the only places phase state is reset.
    fn enter_phase(
        &mut self,
        context: Context,
        current_fn: Option<String>,
        current_ret: Option<Type>,
    ) {
        self.phase = PhaseCtx {
            context,
            current_fn,
            current_ret,
            in_contract: false,
            loop_depth: 0,
        };
    }

    /// Return to the idle phase (no function, no contract, no loop).
    fn leave_phase(&mut self) {
        self.phase = PhaseCtx::default();
    }

    /// Run `f` under contract checking (`in_contract = true`),
    /// restoring the previous value afterwards.
    fn with_contract<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let previous = self.phase.in_contract;
        self.phase.in_contract = true;
        let result = f(self);
        self.phase.in_contract = previous;
        result
    }

    fn finish(&self) -> Checked {
        Checked {
            enums: self.enums.clone(),
            aliases: self.aliases.clone(),
            functions: self.functions.clone(),
            globals: self.globals.clone(),
            tests: self.tests.clone(),
            docs: self.docs.clone(),
            // Synthetic lambda keys are checking-internal
            // (effect propagation); the published interface
            // lists named functions only.
            effects: self
                .effects
                .iter()
                .filter(|(name, _)| !name.starts_with('\0'))
                .map(|(name, set)| (name.clone(), set.clone()))
                .collect(),
            startup_effects: self.startup_effects.clone(),
            main_effects: self.main_effects.clone(),
        }
    }

    fn error(&mut self, code: &str, message: impl Into<String>, span: Span) {
        self.diagnostics
            .push(Diagnostic::error(code, message, span));
    }

    fn error_help(
        &mut self,
        code: &str,
        message: impl Into<String>,
        span: Span,
        help: impl Into<String>,
    ) {
        self.diagnostics
            .push(Diagnostic::error(code, message, span).help(help.into()));
    }

    fn warning(&mut self, code: &str, message: impl Into<String>, span: Span) {
        self.diagnostics
            .push(Diagnostic::warning(code, message, span));
    }

    fn run(&mut self) {
        // Phase order is load-bearing and lives here only:
        // 1. collect names/docs — duplicate detection needs every
        //    declaration registered before resolution;
        // 2. resolve declarations (enums, aliases) — needs all names;
        // 3. collect function signatures — call-graph nodes;
        // 4. collect globals — checked under the Global phase, where
        //    calls and effectful builtins are rejected;
        // 5. collect tests — names only;
        // 6. check function bodies — records direct effects and call
        //    edges, checks contracts against direct calls;
        // 7. check test bodies;
        // 8. validate `main`'s signature;
        // 9. effect fixpoint over the call graph (needs every edge);
        // 10. contract purity and declared-vs-inferred effects
        //     (need the fixpoint from 9).
        self.collect_names();
        self.collect_docs();
        self.resolve_declarations();
        self.collect_functions();
        self.collect_globals();
        self.collect_tests();
        self.check_functions();
        self.check_tests();
        self.validate_main();
        self.compute_effects();
        self.check_contract_purity();
        self.check_declared_effects();
    }

    // ---------------------------------------------------------------- collect

    fn collect_names(&mut self) {
        let program = self.program;
        let mut type_names: BTreeMap<String, Span> = BTreeMap::new();
        let mut value_names: BTreeMap<String, Span> = BTreeMap::new();
        let mut test_names: BTreeMap<String, Span> = BTreeMap::new();

        for item in &program.items {
            match item {
                Item::Enum(e) => {
                    if RESERVED_TYPES.contains(&e.name.as_str()) {
                        self.error(
                            E0204,
                            format!("type name `{}` is reserved by the language", e.name),
                            e.name_span,
                        );
                    } else if let Some(_prev) = type_names.get(&e.name) {
                        self.error_help(
                            E0204,
                            format!("type `{}` is declared more than once", e.name),
                            e.name_span,
                            "The previous declaration appears earlier in the merged program."
                                .to_string(),
                        );
                    } else {
                        type_names.insert(e.name.clone(), e.name_span);
                        self.enum_decls.insert(e.name.clone(), e);
                    }
                }
                Item::Alias(a) => {
                    if RESERVED_TYPES.contains(&a.name.as_str()) {
                        self.error(
                            E0204,
                            format!("type name `{}` is reserved by the language", a.name),
                            a.name_span,
                        );
                    } else if let Some(_prev) = type_names.get(&a.name) {
                        self.error_help(
                            E0204,
                            format!("type `{}` is declared more than once", a.name),
                            a.name_span,
                            "The previous declaration appears earlier in the merged program."
                                .to_string(),
                        );
                    } else {
                        type_names.insert(a.name.clone(), a.name_span);
                        self.alias_decls.insert(a.name.clone(), a);
                    }
                }
                Item::Fn(f) => {
                    if Builtin::lookup(&f.name).is_some() {
                        self.error(
                            E0204,
                            format!("`{}` is a reserved built-in function", f.name),
                            f.name_span,
                        );
                    } else if let Some(_prev) = value_names.get(&f.name) {
                        self.error_help(
                            E0204,
                            format!("name `{}` is declared more than once", f.name),
                            f.name_span,
                            "The previous declaration appears earlier in the merged program."
                                .to_string(),
                        );
                    } else {
                        value_names.insert(f.name.clone(), f.name_span);
                    }
                }
                Item::Global(g) => {
                    if Builtin::lookup(&g.name).is_some() {
                        self.error(
                            E0204,
                            format!("`{}` is a reserved built-in function", g.name),
                            g.name_span,
                        );
                    } else if let Some(_prev) = value_names.get(&g.name) {
                        self.error_help(
                            E0204,
                            format!("name `{}` is declared more than once", g.name),
                            g.name_span,
                            "The previous declaration appears earlier in the merged program."
                                .to_string(),
                        );
                    } else {
                        value_names.insert(g.name.clone(), g.name_span);
                    }
                }
                Item::Import { span, .. } => {
                    // Raw imports never reach a checked program
                    // through `load()` (the loader expands them);
                    // a hand-built AST carrying one is rejected
                    // fail-closed rather than silently dropped.
                    self.error(
                        E0316,
                        "unresolved `import` (imports are expanded by the loader)".to_string(),
                        *span,
                    );
                }
                Item::Test(t) => {
                    if let Some(_prev) = test_names.get(&t.name) {
                        self.error_help(
                            E0204,
                            format!("test `{}` is declared more than once", t.name),
                            t.name_span,
                            "The previous declaration appears earlier in the merged program."
                                .to_string(),
                        );
                    } else {
                        test_names.insert(t.name.clone(), t.name_span);
                    }
                }
            }
        }
    }

    fn collect_docs(&mut self) {
        // Doc comments attach within their own file segment:
        // merged items alternate between files (splice order),
        // so a single monotonic prev_end would leak one file's
        // trailing comments onto the next file's first item.
        let program = self.program;
        let mut prev_end_by_segment: BTreeMap<usize, usize> = BTreeMap::new();
        for item in &program.items {
            let start = item.span().start;
            let (seg_idx, seg_base) = self
                .segments
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (base, _))| *base <= start)
                .map(|(i, (base, _))| (i, *base))
                .unwrap_or((0, 0));
            let prev_end = prev_end_by_segment
                .get(&seg_idx)
                .copied()
                .unwrap_or(seg_base);
            let mut text = String::new();
            for comment in &program.comments {
                if comment.doc
                    && comment.span.start >= seg_base
                    && comment.span.start >= prev_end
                    && comment.span.end <= start
                {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(comment.text.trim());
                }
            }
            // Only functions surface docs (describe consumes
            // docs[field] for FnDecl sigs only); inserting for
            // same-named non-fn items would let an enum/alias/
            // test doc pollute a same-named fn's doc and hash.
            if !text.is_empty() && matches!(item, Item::Fn(_)) {
                self.docs.insert(item.name().to_string(), text);
            }
            prev_end_by_segment.insert(seg_idx, item.span().end);
        }
    }

    fn resolve_declarations(&mut self) {
        let enum_names: Vec<String> = self.enum_decls.keys().cloned().collect();
        for name in enum_names {
            let decl = self.enum_decls[&name].clone();
            let mut variants = Vec::new();
            let mut seen: BTreeMap<String, Span> = BTreeMap::new();
            for variant in &decl.variants {
                if let Some(_prev) = seen.get(&variant.name) {
                    self.error_help(
                        E0204,
                        format!(
                            "variant `{}.{}` is declared more than once",
                            name, variant.name
                        ),
                        variant.name_span,
                        "The previous declaration appears earlier in the merged program."
                            .to_string(),
                    );
                } else {
                    seen.insert(variant.name.clone(), variant.name_span);
                }
                let payload = variant
                    .payload
                    .iter()
                    .map(|ty| self.resolve_type(ty))
                    .collect();
                variants.push((variant.name.clone(), payload, variant.span));
            }
            self.enums.insert(
                name.clone(),
                EnumInfo {
                    name,
                    variants,
                    span: decl.span,
                },
            );
        }

        let alias_names: Vec<String> = self.alias_decls.keys().cloned().collect();
        for name in alias_names {
            let span = self.alias_decls[&name].name_span;
            let ty = self.resolve_alias(&name, span);
            self.aliases.insert(name, ty);
        }
    }

    fn resolve_alias(&mut self, name: &str, span: Span) -> Type {
        if let Some(ty) = self.resolved_aliases.get(name) {
            return ty.clone();
        }
        if self.resolving_aliases.contains(name) {
            self.error(E0309, format!("type alias `{name}` is recursive"), span);
            return Type::Never;
        }
        let Some(decl) = self.alias_decls.get(name).copied() else {
            return Type::Never;
        };
        let ty_expr = decl.ty.clone();
        self.resolving_aliases.insert(name.to_string());
        let ty = self.resolve_type(&ty_expr);
        self.resolving_aliases.remove(name);
        self.resolved_aliases.insert(name.to_string(), ty.clone());
        ty
    }

    fn resolve_type(&mut self, te: &TypeExpr) -> Type {
        match te {
            TypeExpr::Named { name, args, span } => {
                let builtin = match name.as_str() {
                    "Int" | "Float" | "Bool" | "Str" | "Nil" | "Json" => Some((
                        match name.as_str() {
                            "Int" => Type::Int,
                            "Float" => Type::Float,
                            "Bool" => Type::Bool,
                            "Str" => Type::Str,
                            "Json" => Type::Json,
                            _ => Type::Nil,
                        },
                        0,
                    )),
                    "List" | "Option" => Some((Type::Never, 1)),
                    "Map" | "Result" => Some((Type::Never, 2)),
                    _ => None,
                };
                if let Some((base, arity)) = builtin {
                    if args.len() != arity {
                        self.error(
                            E0309,
                            format!(
                                "type `{name}` expects {arity} type argument(s), found {}",
                                args.len()
                            ),
                            *span,
                        );
                        return base;
                    }
                    let resolved: Vec<Type> = args.iter().map(|a| self.resolve_type(a)).collect();
                    return match name.as_str() {
                        "Int" => Type::Int,
                        "Float" => Type::Float,
                        "Bool" => Type::Bool,
                        "Str" => Type::Str,
                        "Json" => Type::Json,
                        "Nil" => Type::Nil,
                        "List" => Type::List(Box::new(resolved[0].clone())),
                        "Option" => Type::Option(Box::new(resolved[0].clone())),
                        "Map" => {
                            Type::Map(Box::new(resolved[0].clone()), Box::new(resolved[1].clone()))
                        }
                        _ => Type::Result(
                            Box::new(resolved[0].clone()),
                            Box::new(resolved[1].clone()),
                        ),
                    };
                }
                if self.alias_decls.contains_key(name) {
                    if !args.is_empty() {
                        self.error(
                            E0309,
                            format!("type alias `{name}` does not take type arguments"),
                            *span,
                        );
                    }
                    return self.resolve_alias(name, *span);
                }
                if self.enum_decls.contains_key(name) {
                    if !args.is_empty() {
                        self.error(
                            E0309,
                            format!("enum `{name}` does not take type arguments"),
                            *span,
                        );
                    }
                    return Type::Enum(name.clone());
                }
                self.error(E0309, format!("unknown type `{name}`"), *span);
                Type::Never
            }
            TypeExpr::Record { fields, .. } => {
                let mut out = BTreeMap::new();
                for field in fields {
                    if out.contains_key(&field.name) {
                        self.error(
                            E0204,
                            format!("record field `{}` is declared more than once", field.name),
                            field.name_span,
                        );
                    }
                    let ty = self.resolve_type(&field.ty);
                    out.insert(field.name.clone(), ty);
                }
                Type::Record(out)
            }
            TypeExpr::Fn {
                params,
                ret,
                effects,
                effect_spans,
                span,
            } => {
                let params: Vec<Type> = params.iter().map(|p| self.resolve_type(p)).collect();
                let ret = self.resolve_type(ret);
                let effects = self.parse_effect_set(effects, effect_spans, *span);
                Type::Fn {
                    params,
                    ret: Box::new(ret),
                    effects,
                }
            }
        }
    }

    /// Parse a declared `effects(...)` name list (unknown
    /// names are E0404, duplicates E0204), shared by function
    /// declarations, lambda literals, and `fn` types.
    fn parse_effect_set(
        &mut self,
        effects: &[String],
        spans: &[Span],
        fallback: Span,
    ) -> BTreeSet<Effect> {
        let mut set = BTreeSet::new();
        for (i, name) in effects.iter().enumerate() {
            let span = spans.get(i).copied().unwrap_or(fallback);
            let Some(effect) = Effect::parse(name) else {
                self.error_help(
                    E0404,
                    format!("unknown effect `{name}`"),
                    span,
                    format!("Known effects: {}.", Effect::list(Effect::ALL)),
                );
                continue;
            };
            if !set.insert(effect) {
                self.error(
                    E0204,
                    format!("effect `{name}` is listed more than once"),
                    span,
                );
            }
        }
        set
    }

    fn collect_functions(&mut self) {
        let program = self.program;
        for item in &program.items {
            let Item::Fn(decl) = item else {
                continue;
            };
            let mut params = Vec::new();
            let mut seen = BTreeSet::new();
            for param in &decl.params {
                if !seen.insert(param.name.clone()) {
                    self.error(
                        E0204,
                        format!("parameter `{}` is declared more than once", param.name),
                        param.name_span,
                    );
                }
                let ty = self.resolve_type(&param.ty);
                params.push((param.name.clone(), ty, param.name_span));
            }
            let ret = decl
                .ret
                .as_ref()
                .map(|t| self.resolve_type(t))
                .unwrap_or(Type::Nil);

            let declared_effects = decl
                .effects
                .as_ref()
                .map(|effects| self.parse_effect_set(effects, &decl.effect_spans, decl.name_span));

            let sig = FnSig {
                name: decl.name.clone(),
                params,
                ret,
                declared_effects,
                effect_spans: decl.effect_spans.clone(),
                requires_spans: decl.requires.iter().map(|e| e.span).collect(),
                ensures_spans: decl.ensures.iter().map(|e| e.span).collect(),
                span: decl.span,
                name_span: decl.name_span,
                doc: self.docs.get(&decl.name).cloned(),
            };
            self.functions.insert(decl.name.clone(), sig);
        }
    }

    fn collect_globals(&mut self) {
        let program = self.program;
        for item in &program.items {
            let Item::Global(decl) = item else {
                continue;
            };
            self.enter_phase(Context::Global, None, None);
            let annotated = decl.ty.as_ref().map(|t| self.resolve_type(t));
            let actual = match &annotated {
                Some(expected) => {
                    self.check_expr_against(&decl.value, expected);
                    expected.clone()
                }
                None => {
                    let ty = self.infer_expr(&decl.value);
                    if needs_annotation(&ty) {
                        self.error_help(
                            E0311,
                            "cannot infer the element type of this constant",
                            decl.value.span,
                            "Add a type annotation, for example `let xs: List<Int> = []`.",
                        );
                    }
                    ty
                }
            };
            self.globals.insert(decl.name.clone(), actual);
            self.leave_phase();
        }
    }

    fn collect_tests(&mut self) {
        let program = self.program;
        for item in &program.items {
            if let Item::Test(decl) = item {
                self.tests.push(TestInfo {
                    name: decl.name.clone(),
                    span: decl.span,
                });
            }
        }
    }

    fn check_functions(&mut self) {
        let program = self.program;
        for item in &program.items {
            let Item::Fn(decl) = item else {
                continue;
            };
            let Some(sig) = self.functions.get(&decl.name).cloned() else {
                continue;
            };
            self.enter_phase(
                Context::Function,
                Some(decl.name.clone()),
                Some(sig.ret.clone()),
            );

            for expr in &decl.requires {
                self.with_contract(|this| {
                    this.enter_scope(false);
                    for (name, ty, _) in &sig.params {
                        this.bind(name, ty.clone(), false, sig.span, false);
                    }
                    this.check_expr_against(expr, &Type::Bool);
                    this.exit_scope();
                });
            }
            for expr in &decl.ensures {
                self.with_contract(|this| {
                    this.enter_scope(false);
                    for (name, ty, _) in &sig.params {
                        this.bind(name, ty.clone(), false, sig.span, false);
                    }
                    this.bind("result", sig.ret.clone(), false, sig.span, false);
                    this.check_expr_against(expr, &Type::Bool);
                    this.exit_scope();
                });
            }

            self.enter_scope(false);
            for (name, ty, span) in &sig.params {
                self.bind(name, ty.clone(), false, *span, false);
            }
            let body_ty = self.check_block(&decl.body);
            if !compatible(&body_ty, &sig.ret) {
                self.error_help(
                    E0308,
                    format!(
                        "function `{}` returns `{}` but its body produces `{}`",
                        decl.name,
                        sig.ret.render(),
                        body_ty.render()
                    ),
                    decl.body.span,
                    "Every path through the body must produce the declared return type.",
                );
            }
            self.exit_scope();
            self.leave_phase();
        }
    }

    fn check_tests(&mut self) {
        let program = self.program;
        for item in &program.items {
            let Item::Test(decl) = item else {
                continue;
            };
            self.enter_phase(Context::Test, None, None);
            self.enter_scope(false);
            self.check_block(&decl.body);
            self.exit_scope();
            self.leave_phase();
        }
    }

    fn validate_main(&mut self) {
        if let Some(sig) = self.functions.get("main").cloned() {
            if !sig.params.is_empty() {
                self.error_help(
                    E0303,
                    "`main` must not take parameters",
                    sig.name_span,
                    "Use `read_file` or constants for startup inputs.",
                );
            }
            if sig.ret != Type::Nil {
                self.error_help(
                    E0308,
                    format!("`main` must return Nil, found `{}`", sig.ret.render()),
                    sig.name_span,
                    "Process exit codes are not part of Magilingua v0.1; a trap exits non-zero.",
                );
            }
        }
    }

    fn compute_effects(&mut self) {
        let mut effects = self.direct_effects.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for (caller, callees) in &self.call_edges {
                let mut found = BTreeSet::new();
                for callee in callees {
                    if let Some(set) = effects.get(callee) {
                        found.extend(set.iter().copied());
                    }
                }
                if found.is_empty() {
                    continue;
                }
                let entry = effects.entry(caller.clone()).or_default();
                let before = entry.len();
                entry.extend(found);
                if entry.len() != before {
                    changed = true;
                }
            }
        }

        // Startup constants must not perform effects; report if one slipped
        // through (the checker rejects direct effectful builtins there).
        if let Some(main) = effects.get("main") {
            self.startup_effects.extend(main.iter().copied());
        }
        for callee in &self.startup_calls {
            if let Some(set) = effects.get(callee) {
                self.startup_effects.extend(set.iter().copied());
            }
        }

        let mut main_effects = BTreeSet::new();
        if let Some(set) = effects.get("main") {
            main_effects.extend(set.iter().copied());
        }
        main_effects.extend(self.startup_effects.iter().copied());

        self.effects = effects;
        self.main_effects = main_effects;
    }

    fn check_contract_purity(&mut self) {
        let effects = self.effects.clone();
        for (caller, span, callee) in self.contract_calls.clone() {
            if effects.get(&callee).is_some_and(|s| !s.is_empty()) {
                self.error_help(
                    E0402,
                    format!(
                        "contract of `{caller}` calls `{callee}`, which performs effects: {}",
                        Effect::list(&effects[&callee])
                    ),
                    span,
                    "Contracts must be pure predicates so they can be checked before and after any call.",
                );
            }
        }
    }

    fn check_declared_effects(&mut self) {
        let effects = self.effects.clone();
        let names: Vec<String> = self.functions.keys().cloned().collect();
        for name in names {
            let sig = self.functions[&name].clone();
            let Some(declared) = &sig.declared_effects else {
                continue;
            };
            let inferred = effects.get(&name).cloned().unwrap_or_default();
            let missing = Effect::list(inferred.difference(declared));
            if !missing.is_empty() {
                self.error_help(
                    E0403,
                    format!(
                        "`{}` declares effects({}) but also performs: {}",
                        name,
                        Effect::list(declared),
                        missing
                    ),
                    sig.name_span,
                    "Either declare the missing effects or remove the effectful calls.",
                );
            }
            for effect in declared.iter() {
                if !inferred.contains(effect) {
                    self.warning(
                        W0401,
                        format!("declared effect `{effect}` is never used by `{name}`"),
                        sig.name_span,
                    );
                }
            }
        }
        // Lambdas with declared effects verify against the
        // fixed-point inference (their synthetic keys carry
        // direct effects + call edges like named functions).
        let lambda_decls = self.lambda_decls.clone();
        for (key, declared, span) in lambda_decls {
            let inferred = effects.get(&key).cloned().unwrap_or_default();
            let missing = Effect::list(inferred.difference(&declared));
            if !missing.is_empty() {
                self.error_help(
                    E0403,
                    format!(
                        "lambda declares effects({}) but also performs: {}",
                        Effect::list(&declared),
                        missing
                    ),
                    span,
                    "Either declare the missing effects or remove the effectful calls.",
                );
            }
        }
    }

    // --------------------------------------------------------------- scoping

    fn enter_scope(&mut self, warn_unused: bool) {
        self.scopes.push(Scope::new(warn_unused));
    }

    fn exit_scope(&mut self) {
        let Some(scope) = self.scopes.pop() else {
            return;
        };
        if scope.warn_unused {
            for (name, var) in scope.vars {
                if !var.used && var.warn_unused && !name.starts_with('_') {
                    self.warning(W0001, format!("unused binding `{name}`"), var.span);
                }
            }
        }
    }

    fn bind(&mut self, name: &str, ty: Type, mutable: bool, span: Span, warn_unused: bool) {
        let Some(scope) = self.scopes.last_mut() else {
            return;
        };
        if scope.vars.contains_key(name) {
            self.diagnostics.push(
                Diagnostic::error(
                    E0204,
                    format!("binding `{name}` is declared more than once in this scope"),
                    span,
                )
                .help("Rename the binding or wrap it in an inner block."),
            );
            return;
        }
        scope.vars.insert(
            name.to_string(),
            VarInfo {
                ty,
                mutable,
                span,
                used: false,
                warn_unused,
            },
        );
    }

    fn lookup_var(&mut self, name: &str) -> Option<(Type, bool)> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(var) = scope.vars.get_mut(name) {
                var.used = true;
                return Some((var.ty.clone(), var.mutable));
            }
        }
        None
    }

    fn var_mutable(&mut self, name: &str) -> Option<bool> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(var) = scope.vars.get_mut(name) {
                var.used = true;
                return Some(var.mutable);
            }
        }
        None
    }

    // ------------------------------------------------------------- statements

    fn check_block(&mut self, block: &Block) -> Type {
        self.enter_scope(true);
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
        let ty = if let Some(tail) = &block.tail {
            self.infer_expr(tail)
        } else if block.stmts.last().is_some_and(stmt_diverges) {
            Type::Never
        } else {
            Type::Nil
        };
        self.exit_scope();
        ty
    }

    fn check_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let {
                name,
                name_span,
                mutable,
                ty,
                value,
                ..
            } => {
                let actual = if let Some(te) = ty {
                    let expected = self.resolve_type(te);
                    self.check_expr_against(value, &expected);
                    expected
                } else {
                    let actual = self.infer_expr(value);
                    if needs_annotation(&actual) {
                        self.error_help(
                            E0311,
                            "cannot infer the element type of this binding",
                            value.span,
                            format!(
                                "Add a type annotation, for example `let {name}: List<Int> = []`."
                            ),
                        );
                    }
                    actual
                };
                self.bind(name, actual, *mutable, *name_span, true);
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                let (target_ty, mutable) = self.infer_place(target);
                self.check_expr_against(value, &target_ty);
                if !mutable {
                    self.error_help(
                        E0307,
                        "cannot assign to an immutable place",
                        *span,
                        "Declare the binding with `let mut` before reassigning it.",
                    );
                }
            }
            Stmt::Expr(expr) => {
                self.infer_expr(expr);
            }
            Stmt::Return { value, span } => {
                let Some(ret) = self.phase.current_ret.clone() else {
                    self.error_help(
                        E0308,
                        "`return` is only valid inside a function",
                        *span,
                        "Test blocks end with their last expression; use `assert` for checks.",
                    );
                    return;
                };
                match value {
                    Some(expr) => self.check_expr_against(expr, &ret),
                    None => {
                        if ret != Type::Nil {
                            self.error(
                                E0308,
                                format!(
                                    "this function must return `{}`, but `return` has no value",
                                    ret.render()
                                ),
                                *span,
                            );
                        }
                    }
                }
            }
            Stmt::While { cond, body, .. } => {
                self.check_expr_against(cond, &Type::Bool);
                self.phase.loop_depth += 1;
                self.check_block(body);
                self.phase.loop_depth -= 1;
            }
            Stmt::For {
                name,
                name_span,
                iter,
                body,
                ..
            } => {
                let iter_ty = self.infer_expr(iter);
                let element = match iter_ty {
                    Type::List(inner) => *inner,
                    Type::Never => Type::Never,
                    other => {
                        self.error_help(
                            E0302,
                            format!("`for` iterates over List, found `{}`", other.render()),
                            iter.span,
                            "Use `range(a, b)` for integer loops, or iterate over a List.",
                        );
                        Type::Never
                    }
                };
                self.enter_scope(true);
                self.bind(name, element, false, *name_span, true);
                self.phase.loop_depth += 1;
                self.check_block(body);
                self.phase.loop_depth -= 1;
                self.exit_scope();
            }
            Stmt::Break(span) | Stmt::Continue(span) => {
                if self.phase.loop_depth == 0 {
                    self.error(E0313, "`break`/`continue` outside a loop", *span);
                }
            }
        }
    }

    fn infer_place(&mut self, expr: &Expr) -> (Type, bool) {
        match &expr.kind {
            ExprKind::Path(path) if matches!(classify_path(path), PathClass::Single(_)) => {
                if let Some((ty, mutable)) = self.lookup_var(&path[0]) {
                    (ty, mutable)
                } else if let Some(ty) = self.globals.get(&path[0]).cloned() {
                    (ty, false)
                } else {
                    self.error(E0301, format!("unknown name `{}`", path[0]), expr.span);
                    (Type::Never, false)
                }
            }
            ExprKind::Index(base, index) => {
                let base_ty = self.infer_expr(base);
                match base_ty {
                    Type::List(inner) => {
                        self.check_expr_against(index, &Type::Int);
                        let mutable = self.is_mutable_place(base);
                        (*inner, mutable)
                    }
                    Type::Map(key, value) => {
                        self.check_expr_against(index, &key);
                        let mutable = self.is_mutable_place(base);
                        (*value, mutable)
                    }
                    Type::Never => (Type::Never, false),
                    other => {
                        self.error(
                            E0302,
                            format!("cannot index a value of type `{}`", other.render()),
                            base.span,
                        );
                        (Type::Never, false)
                    }
                }
            }
            ExprKind::Field(base, field, field_span) => {
                let base_ty = self.infer_expr(base);
                let ty = self.field_type(&base_ty, field, *field_span);
                (ty, false)
            }
            _ => {
                self.error_help(
                    E0205,
                    "this expression is not an assignment target",
                    expr.span,
                    "Assign to a variable, a list element, or a map entry.",
                );
                (Type::Never, false)
            }
        }
    }

    fn is_mutable_place(&mut self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Path(path) if matches!(classify_path(path), PathClass::Single(_)) => {
                self.var_mutable(&path[0]).unwrap_or_default()
            }
            ExprKind::Index(base, _) => self.is_mutable_place(base),
            _ => false,
        }
    }

    // ------------------------------------------------------------ expressions

    fn check_expr_against(&mut self, expr: &Expr, expected: &Type) {
        let actual = self.infer_expr(expr);
        if !compatible(&actual, expected) {
            self.type_mismatch(expected, &actual, expr.span);
        }
    }

    fn type_mismatch(&mut self, expected: &Type, actual: &Type, span: Span) {
        self.error_help(
            E0302,
            format!(
                "type mismatch: expected `{}`, found `{}`",
                expected.render(),
                actual.render()
            ),
            span,
            "Magilingua performs no implicit numeric conversions; use `float(x)` or `int(x)` explicitly.",
        );
    }

    fn infer_expr(&mut self, expr: &Expr) -> Type {
        match &expr.kind {
            ExprKind::Int(_) => Type::Int,
            ExprKind::Float(_) => Type::Float,
            ExprKind::Bool(_) => Type::Bool,
            ExprKind::Str(_) => Type::Str,
            ExprKind::Nil => Type::Nil,
            ExprKind::Interp(parts) => {
                for part in parts {
                    if let StrPart::Expr(e) = part {
                        self.infer_expr(e);
                    }
                }
                Type::Str
            }
            ExprKind::Path(path) => self.resolve_path_value(path, expr.span),
            ExprKind::List(items) => {
                if items.is_empty() {
                    return Type::List(Box::new(Type::Never));
                }
                let mut element = self.infer_expr(&items[0]);
                for item in &items[1..] {
                    let next = self.infer_expr(item);
                    match join(&element, &next) {
                        Some(joined) => element = joined,
                        None => {
                            self.type_mismatch(&element, &next, item.span);
                            element = Type::Never;
                        }
                    }
                }
                Type::List(Box::new(element))
            }
            ExprKind::MapLit(entries) => {
                if entries.is_empty() {
                    return Type::Map(Box::new(Type::Never), Box::new(Type::Never));
                }
                let mut key_ty = self.infer_expr(&entries[0].0);
                let mut val_ty = self.infer_expr(&entries[0].1);
                if !key_ty.is_map_key() && key_ty != Type::Never {
                    self.error_help(
                        E0312,
                        format!("map key type `{}` is not allowed", key_ty.render()),
                        entries[0].0.span,
                        "Map keys must be Int, Bool, or Str.",
                    );
                }
                for (key, value) in &entries[1..] {
                    let next_key = self.infer_expr(key);
                    let next_val = self.infer_expr(value);
                    match join(&key_ty, &next_key) {
                        Some(joined) => key_ty = joined,
                        None => {
                            self.type_mismatch(&key_ty, &next_key, key.span);
                            key_ty = Type::Never;
                        }
                    }
                    match join(&val_ty, &next_val) {
                        Some(joined) => val_ty = joined,
                        None => {
                            self.type_mismatch(&val_ty, &next_val, value.span);
                            val_ty = Type::Never;
                        }
                    }
                }
                Type::Map(Box::new(key_ty), Box::new(val_ty))
            }
            ExprKind::Field(base, field, field_span) => {
                let base_ty = self.infer_expr(base);
                self.field_type(&base_ty, field, *field_span)
            }
            ExprKind::Index(base, index) => {
                let base_ty = self.infer_expr(base);
                match base_ty {
                    Type::List(inner) => {
                        self.check_expr_against(index, &Type::Int);
                        *inner
                    }
                    Type::Map(key, value) => {
                        self.check_expr_against(index, &key);
                        *value
                    }
                    Type::Never => Type::Never,
                    other => {
                        self.error(
                            E0302,
                            format!("cannot index a value of type `{}`", other.render()),
                            base.span,
                        );
                        Type::Never
                    }
                }
            }
            ExprKind::Call(callee, args) => self.infer_call(callee, args, expr.span),
            ExprKind::Unary(op, operand) => {
                let ty = self.infer_expr(operand);
                match (op, &ty) {
                    (UnOp::Not, Type::Bool) => Type::Bool,
                    (UnOp::Neg, Type::Int) => Type::Int,
                    (UnOp::Neg, Type::Float) => Type::Float,
                    (_, Type::Never) => Type::Never,
                    _ => {
                        self.error(
                            E0310,
                            format!(
                                "operator `{}` cannot be applied to `{}`",
                                match op {
                                    UnOp::Neg => "-",
                                    UnOp::Not => "not",
                                },
                                ty.render()
                            ),
                            expr.span,
                        );
                        Type::Never
                    }
                }
            }
            ExprKind::Binary(op, lhs, rhs) => self.infer_binary(*op, lhs, rhs, expr.span),
            ExprKind::If(cond, then_block, else_block) => {
                self.check_expr_against(cond, &Type::Bool);
                let then_ty = self.check_block(then_block);
                let else_ty = match else_block {
                    Some(block) => self.check_block(block),
                    None => Type::Nil,
                };
                match join(&then_ty, &else_ty) {
                    Some(ty) => ty,
                    None => {
                        self.error_help(
                            E0302,
                            format!(
                                "`if` branches have incompatible types: `{}` and `{}`",
                                then_ty.render(),
                                else_ty.render()
                            ),
                            expr.span,
                            "Make both branches produce the same type, or discard both values.",
                        );
                        Type::Never
                    }
                }
            }
            ExprKind::Match(scrutinee, arms) => self.infer_match(scrutinee, arms, expr.span),
            ExprKind::Lambda(decl) => self.infer_lambda(decl, expr.span),
            ExprKind::Block(block) => self.check_block(block),
            ExprKind::Try(inner) => {
                let inner_ty = self.infer_expr(inner);
                let Some(ret) = self.phase.current_ret.clone() else {
                    self.error(E0314, "`?` is only valid inside a function", expr.span);
                    return Type::Never;
                };
                match (&inner_ty, &ret) {
                    (Type::Result(ok, err), Type::Result(ret_ok, ret_err)) => {
                        if !compatible(err, ret_err) {
                            self.error(
                                E0314,
                                format!(
                                    "`?` propagates `{}` but the function returns `{}`",
                                    err.render(),
                                    ret_err.render()
                                ),
                                expr.span,
                            );
                        }
                        let _ = ret_ok;
                        (**ok).clone()
                    }
                    (Type::Option(inner), Type::Option(_)) => (**inner).clone(),
                    (Type::Never, _) => Type::Never,
                    _ => {
                        self.error_help(
                            E0314,
                            format!(
                                "`?` requires the function to return Result or Option, but this function returns `{}`",
                                ret.render()
                            ),
                            expr.span,
                            "Make the function return `Result<T, E>` / `Option<T>` or match the value explicitly.",
                        );
                        Type::Never
                    }
                }
            }
        }
    }

    fn infer_binary(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr, span: Span) -> Type {
        let left = self.infer_expr(lhs);
        let right = self.infer_expr(rhs);
        if left == Type::Never || right == Type::Never {
            return Type::Never;
        }
        match op {
            BinOp::And | BinOp::Or => {
                if left != Type::Bool {
                    self.error(
                        E0310,
                        format!("`{}` requires Bool operands", op.symbol()),
                        lhs.span,
                    );
                }
                if right != Type::Bool {
                    self.error(
                        E0310,
                        format!("`{}` requires Bool operands", op.symbol()),
                        rhs.span,
                    );
                }
                Type::Bool
            }
            BinOp::Eq | BinOp::Ne => {
                if join(&left, &right).is_none()
                    && !compatible(&left, &right)
                    && !compatible(&right, &left)
                {
                    self.error(
                        E0310,
                        format!(
                            "cannot compare `{}` with `{}`",
                            left.render(),
                            right.render()
                        ),
                        span,
                    );
                }
                Type::Bool
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let ok = left == right && matches!(left, Type::Int | Type::Float | Type::Str);
                if !ok {
                    self.error(
                        E0310,
                        format!(
                            "`{}` cannot compare `{}` with `{}`",
                            op.symbol(),
                            left.render(),
                            right.render()
                        ),
                        span,
                    );
                }
                Type::Bool
            }
            BinOp::Add => match (&left, &right) {
                (Type::Int, Type::Int) => Type::Int,
                (Type::Float, Type::Float) => Type::Float,
                (Type::Str, Type::Str) => Type::Str,
                (Type::List(a), Type::List(b)) if compatible(a, b) => {
                    Type::List(Box::new((**a).clone()))
                }
                _ => {
                    self.error(
                        E0310,
                        format!(
                            "`+` cannot combine `{}` and `{}`",
                            left.render(),
                            right.render()
                        ),
                        span,
                    );
                    Type::Never
                }
            },
            BinOp::Sub | BinOp::Mul | BinOp::Div => match (&left, &right) {
                (Type::Int, Type::Int) => Type::Int,
                (Type::Float, Type::Float) => Type::Float,
                _ => {
                    self.error(
                        E0310,
                        format!(
                            "`{}` cannot combine `{}` and `{}`",
                            op.symbol(),
                            left.render(),
                            right.render()
                        ),
                        span,
                    );
                    Type::Never
                }
            },
            BinOp::Rem => match (&left, &right) {
                (Type::Int, Type::Int) => Type::Int,
                _ => {
                    self.error_help(
                        E0310,
                        format!(
                            "`%` is integer-only, found `{}` and `{}`",
                            left.render(),
                            right.render()
                        ),
                        span,
                        "Use `a - (a / b) * b` for float remainders.",
                    );
                    Type::Never
                }
            },
        }
    }

    fn infer_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], span: Span) -> Type {
        let scrutinee_ty = self.infer_expr(scrutinee);
        if arms.is_empty() {
            self.error(E0306, "`match` has no arms", span);
            return Type::Never;
        }
        let mut result: Option<Type> = None;
        for arm in arms {
            self.enter_scope(true);
            self.check_pattern(&arm.pattern, &scrutinee_ty);
            if let Some(guard) = &arm.guard {
                self.check_expr_against(guard, &Type::Bool);
            }
            let body_ty = self.infer_expr(&arm.body);
            self.exit_scope();
            result = Some(match result {
                None => body_ty,
                Some(previous) => match join(&previous, &body_ty) {
                    Some(joined) => joined,
                    None => {
                        self.error(
                            E0302,
                            format!(
                                "match arms produce incompatible types: `{}` and `{}`",
                                previous.render(),
                                body_ty.render()
                            ),
                            arm.body.span,
                        );
                        Type::Never
                    }
                },
            });
        }
        self.check_exhaustive(&scrutinee_ty, arms, span);
        result.unwrap_or(Type::Never)
    }

    fn check_pattern(&mut self, pattern: &Pattern, expected: &Type) {
        match pattern {
            Pattern::Wild(_) => {}
            Pattern::Bind(name, span) => {
                self.bind(name, expected.clone(), false, *span, false);
            }
            Pattern::Int(_, span) => self.pattern_type(expected, &Type::Int, *span, "integer"),
            Pattern::Float(_, span) => self.pattern_type(expected, &Type::Float, *span, "float"),
            Pattern::Str(_, span) => self.pattern_type(expected, &Type::Str, *span, "string"),
            Pattern::Bool(_, span) => self.pattern_type(expected, &Type::Bool, *span, "Bool"),
            Pattern::Nil(span) => self.pattern_type(expected, &Type::Nil, *span, "Nil"),
            Pattern::Variant { path, args, span } => {
                let payload = self.variant_pattern_payload(path, expected, *span);
                if payload.len() != args.len() {
                    self.error(
                        E0303,
                        format!(
                            "pattern `{}` expects {} argument(s), found {}",
                            path.join("."),
                            payload.len(),
                            args.len()
                        ),
                        *span,
                    );
                    return;
                }
                for (arg, ty) in args.iter().zip(payload.iter()) {
                    self.check_pattern(arg, ty);
                }
            }
        }
    }

    fn pattern_type(&mut self, expected: &Type, actual: &Type, span: Span, what: &str) {
        if expected == actual || matches!(expected, Type::Never) {
            return;
        }
        self.error(
            E0302,
            format!(
                "{what} pattern cannot match a value of type `{}`",
                expected.render()
            ),
            span,
        );
    }

    fn variant_pattern_payload(
        &mut self,
        path: &[String],
        expected: &Type,
        span: Span,
    ) -> Vec<Type> {
        let last = path.last().map(String::as_str).unwrap_or("");
        match expected {
            Type::Option(inner) => match BuiltinCtor::from_single(last) {
                Some(BuiltinCtor::Some) if !matches!(classify_path(path), PathClass::Chain(_)) => {
                    vec![(**inner).clone()]
                }
                Some(BuiltinCtor::None) if !matches!(classify_path(path), PathClass::Chain(_)) => {
                    Vec::new()
                }
                _ => {
                    self.error(
                        E0302,
                        format!("pattern `{}` cannot match `Option`", path.join(".")),
                        span,
                    );
                    Vec::new()
                }
            },
            Type::Result(ok, err) => match BuiltinCtor::from_single(last) {
                Some(BuiltinCtor::Ok) if !matches!(classify_path(path), PathClass::Chain(_)) => {
                    vec![(**ok).clone()]
                }
                Some(BuiltinCtor::Err) if !matches!(classify_path(path), PathClass::Chain(_)) => {
                    vec![(**err).clone()]
                }
                _ => {
                    self.error(
                        E0302,
                        format!("pattern `{}` cannot match `Result`", path.join(".")),
                        span,
                    );
                    Vec::new()
                }
            },
            Type::Enum(name) => {
                if matches!(classify_path(path), PathClass::Single(_)) {
                    self.error_help(
                        E0301,
                        format!(
                            "enum variant `{}` must be qualified as `{}.{}`",
                            last, name, last
                        ),
                        span,
                        "Qualified variants keep pattern matching unambiguous across enums.",
                    );
                    return Vec::new();
                }
                if !matches!(classify_path(path), PathClass::Pair(ns, _) if ns == name.as_str()) {
                    self.error(
                        E0302,
                        format!(
                            "pattern `{}` cannot match `{}`",
                            path.join("."),
                            expected.render()
                        ),
                        span,
                    );
                    return Vec::new();
                }
                match self.enums.get(name).and_then(|e| e.variant(last)) {
                    Some((_, payload, _)) => payload.clone(),
                    None => {
                        self.error(
                            E0305,
                            format!("enum `{name}` has no variant `{last}`"),
                            span,
                        );
                        Vec::new()
                    }
                }
            }
            Type::Never => Vec::new(),
            other => {
                self.error(
                    E0302,
                    format!(
                        "pattern `{}` cannot match a value of type `{}`",
                        path.join("."),
                        other.render()
                    ),
                    span,
                );
                Vec::new()
            }
        }
    }

    fn check_exhaustive(&mut self, scrutinee: &Type, arms: &[MatchArm], span: Span) {
        if matches!(scrutinee, Type::Never) {
            return;
        }
        #[derive(Default)]
        struct Cover {
            wildcard: bool,
            bools: [bool; 2],
            variants: BTreeSet<String>,
            some: bool,
            none: bool,
            ok: bool,
            err: bool,
            nil: bool,
        }
        let mut cover = Cover::default();
        for arm in arms {
            if arm.guard.is_some() {
                continue;
            }
            match &arm.pattern {
                Pattern::Wild(_) | Pattern::Bind(_, _) => cover.wildcard = true,
                Pattern::Bool(value, _) => cover.bools[usize::from(*value)] = true,
                Pattern::Nil(_) => cover.nil = true,
                Pattern::Variant { path, .. } => {
                    let last = path.last().map(String::as_str).unwrap_or("");
                    let ctor = BuiltinCtor::from_single(last);
                    match scrutinee {
                        Type::Enum(name)
                            if matches!(
                                classify_path(path),
                                PathClass::Pair(ns, _) if ns == name.as_str()
                            ) =>
                        {
                            cover.variants.insert(last.to_string());
                        }
                        Type::Option(_) if ctor == Some(BuiltinCtor::Some) => cover.some = true,
                        Type::Option(_) if ctor == Some(BuiltinCtor::None) => cover.none = true,
                        Type::Result(_, _) if ctor == Some(BuiltinCtor::Ok) => cover.ok = true,
                        Type::Result(_, _) if ctor == Some(BuiltinCtor::Err) => cover.err = true,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if cover.wildcard {
            return;
        }
        let missing: Vec<String> = match scrutinee {
            Type::Bool => {
                let mut missing = Vec::new();
                if !cover.bools[0] {
                    missing.push("false".into());
                }
                if !cover.bools[1] {
                    missing.push("true".into());
                }
                missing
            }
            Type::Option(_) => {
                let mut missing = Vec::new();
                if !cover.some {
                    missing.push("Some(_)".into());
                }
                if !cover.none {
                    missing.push("None".into());
                }
                missing
            }
            Type::Result(_, _) => {
                let mut missing = Vec::new();
                if !cover.ok {
                    missing.push("Ok(_)".into());
                }
                if !cover.err {
                    missing.push("Err(_)".into());
                }
                missing
            }
            Type::Enum(name) => {
                let mut missing = Vec::new();
                if let Some(info) = self.enums.get(name) {
                    for (variant, _, _) in &info.variants {
                        if !cover.variants.contains(variant) {
                            missing.push(format!("{name}.{variant}"));
                        }
                    }
                }
                missing
            }
            Type::Nil => {
                if cover.nil {
                    Vec::new()
                } else {
                    vec!["nil".into()]
                }
            }
            Type::Int
            | Type::Float
            | Type::Str
            | Type::Json
            | Type::List(_)
            | Type::Map(_, _)
            | Type::Record(_)
            | Type::Fn { .. } => {
                // Literal patterns cannot exhaust these; require `_`.
                vec!["_".into()]
            }
            Type::Never => Vec::new(),
        };
        if !missing.is_empty() {
            let list = missing.join(", ");
            self.diagnostics.push(
                Diagnostic::error(E0306, format!("non-exhaustive match; missing {list}"), span)
                    .help("Add the missing pattern(s) or a final `_ => ...` arm."),
            );
        }
    }

    // ------------------------------------------------------------------ names

    fn resolve_path_value(&mut self, path: &[String], span: Span) -> Type {
        if path.is_empty() {
            return Type::Never;
        }
        match classify_path(path) {
            PathClass::Single(name) => {
                if let Some((ty, _)) = self.lookup_var(name) {
                    return ty;
                }
                if let Some(ty) = self.globals.get(name).cloned() {
                    return ty;
                }
                if self.functions.contains_key(name) {
                    self.error_help(
                        E0304,
                        format!("function `{name}` is not a first-class value"),
                        span,
                        "Call it directly, or pass its result as an argument.",
                    );
                    return Type::Never;
                }
                if Builtin::lookup(name).is_some() {
                    self.error_help(
                        E0304,
                        format!("builtin `{name}` is not a first-class value"),
                        span,
                        "Call it directly, or pass its result as an argument.",
                    );
                    return Type::Never;
                }
                match BuiltinCtor::from_single(name) {
                    Some(BuiltinCtor::None) => {
                        return Type::Option(Box::new(Type::Never));
                    }
                    Some(ctor) => {
                        self.error(
                            E0303,
                            format!("constructor `{name}` requires an argument"),
                            span,
                        );
                        let _ = ctor;
                        return Type::Never;
                    }
                    None => {}
                }
                if let Some(info) = self.enums.values().find(|e| e.variant(name).is_some()) {
                    self.error_help(
                        E0301,
                        format!(
                            "enum variant `{name}` must be qualified as `{}.{}`",
                            info.name, name
                        ),
                        span,
                        "Qualified variants avoid ambiguity when two enums share a variant name.",
                    );
                    return Type::Never;
                }
                self.error(E0301, format!("unknown name `{name}`"), span);
                Type::Never
            }
            class => {
                // First segment may be a value with fields, an enum
                // namespace, or a built-in Option/Result namespace.
                let root: &str = match class {
                    PathClass::Pair(namespace, _) => namespace,
                    PathClass::Chain(segments) => &segments[0],
                    PathClass::Single(_) => unreachable!("handled above"),
                };
                if let Some((mut ty, _)) = self.lookup_var(root) {
                    for segment in &path[1..] {
                        ty = self.field_type(&ty, segment, span);
                    }
                    return ty;
                }
                if let Some(mut ty) = self.globals.get(root).cloned() {
                    for segment in &path[1..] {
                        ty = self.field_type(&ty, segment, span);
                    }
                    return ty;
                }
                if let PathClass::Pair(namespace, member) = class {
                    match BuiltinCtor::from_qualified(namespace, member) {
                        Some(BuiltinCtor::None) => {
                            return Type::Option(Box::new(Type::Never));
                        }
                        Some(BuiltinCtor::Some) => {
                            self.error(
                                E0303,
                                "constructor `Option.Some` requires an argument",
                                span,
                            );
                            return Type::Never;
                        }
                        Some(BuiltinCtor::Ok) | Some(BuiltinCtor::Err) => {
                            self.error(
                                E0303,
                                format!("constructor `Result.{member}` requires an argument"),
                                span,
                            );
                            return Type::Never;
                        }
                        None if namespace == "Option" => {
                            self.error(
                                E0305,
                                format!("Option has no constructor `{member}`"),
                                span,
                            );
                            return Type::Never;
                        }
                        None if namespace == "Result" => {
                            self.error(
                                E0303,
                                format!("constructor `Result.{member}` requires an argument"),
                                span,
                            );
                            return Type::Never;
                        }
                        None => {}
                    }
                }
                if let Some(info) = self.enums.get(root) {
                    match class {
                        PathClass::Pair(_, variant) => match info.variant(variant) {
                            Some((_, payload, _)) if payload.is_empty() => {
                                Type::Enum(info.name.clone())
                            }
                            Some((_, payload, _)) => {
                                self.error(
                                    E0303,
                                    format!(
                                        "constructor `{}.{}` requires {} argument(s)",
                                        info.name,
                                        variant,
                                        payload.len()
                                    ),
                                    span,
                                );
                                Type::Never
                            }
                            None => {
                                self.error(
                                    E0305,
                                    format!("enum `{}` has no variant `{variant}`", info.name),
                                    span,
                                );
                                Type::Never
                            }
                        },
                        _ => {
                            self.error(E0305, format!("`{root}` has no nested variant path"), span);
                            Type::Never
                        }
                    }
                } else if self.functions.contains_key(root) {
                    self.error_help(
                        E0304,
                        format!("function `{root}` is not a first-class value"),
                        span,
                        "Call it directly, or pass its result as an argument.",
                    );
                    Type::Never
                } else if Builtin::lookup(root).is_some() {
                    self.error_help(
                        E0304,
                        format!("builtin `{root}` is not a first-class value"),
                        span,
                        "Call it directly, or pass its result as an argument.",
                    );
                    Type::Never
                } else {
                    self.error(E0301, format!("unknown name `{root}`"), span);
                    Type::Never
                }
            }
        }
    }

    fn field_type(&mut self, base: &Type, field: &str, span: Span) -> Type {
        match base {
            Type::Record(fields) => match fields.get(field) {
                Some(ty) => ty.clone(),
                None => {
                    self.error(E0305, format!("record has no field `{field}`"), span);
                    Type::Never
                }
            },
            Type::Never => Type::Never,
            other => {
                self.error(
                    E0305,
                    format!("type `{}` has no field `{field}`", other.render()),
                    span,
                );
                Type::Never
            }
        }
    }

    // ------------------------------------------------------------------ calls

    /// Synthetic checking key for a lambda site. NUL-prefixed
    /// so it can never collide with a source identifier;
    /// filtered out of the published interface in `finish`.
    fn lambda_key(span: Span) -> String {
        format!("\0lambda:{}:{}", span.start, span.end)
    }

    /// Infer a lambda literal's `fn` type. The body is
    /// checked in its own function phase (synthetic key) so
    /// its direct effects and call edges attribute to the
    /// lambda site, not the enclosing function; the enclosing
    /// phase is restored afterwards. The resulting effect
    /// set is the declared set when present, else a snapshot
    /// of what the body recorded directly (builtins, closure
    /// calls through annotated types, declared sets of named
    /// callees). Exact transitive verification of declared
    /// lambda effects happens post-fixed-point in
    /// `check_declared_effects`; the runtime gate remains
    /// the authority for enforcement.
    fn infer_lambda(&mut self, decl: &LambdaDecl, span: Span) -> Type {
        let mut params: Vec<Type> = Vec::new();
        let mut seen = BTreeSet::new();
        for param in &decl.params {
            if !seen.insert(param.name.clone()) {
                self.error(
                    E0204,
                    format!("parameter `{}` is declared more than once", param.name),
                    param.name_span,
                );
            }
            params.push(self.resolve_type(&param.ty));
        }
        let declared = decl
            .effects
            .as_ref()
            .map(|effects| self.parse_effect_set(effects, &decl.effect_spans, span));
        let ret = decl
            .ret
            .as_ref()
            .map(|t| self.resolve_type(t))
            .unwrap_or(Type::Nil);
        let key = Self::lambda_key(span);
        if let Some(declared_set) = &declared {
            self.lambda_decls
                .push((key.clone(), declared_set.clone(), span));
        }
        let saved_phase = std::mem::replace(
            &mut self.phase,
            PhaseCtx {
                context: Context::Function,
                current_fn: Some(key.clone()),
                current_ret: Some(ret.clone()),
                in_contract: false,
                loop_depth: 0,
            },
        );
        self.enter_scope(false);
        for (param, ty) in decl.params.iter().zip(params.iter()) {
            self.bind(&param.name, ty.clone(), false, param.name_span, false);
        }
        let body_ty = self.check_block(&decl.body);
        self.exit_scope();
        self.phase = saved_phase;
        if !compatible(&body_ty, &ret) {
            self.error_help(
                E0308,
                format!(
                    "lambda returns `{}` but its body produces `{}`",
                    ret.render(),
                    body_ty.render()
                ),
                decl.body.span,
                "Every path through the body must produce the declared return type.",
            );
        }
        let effects = match declared {
            Some(set) => set,
            None => {
                let mut set = self.direct_effects.get(&key).cloned().unwrap_or_default();
                if let Some(callees) = self.call_edges.get(&key).cloned() {
                    for callee in callees {
                        if let Some(sig) = self.functions.get(&callee)
                            && let Some(d) = &sig.declared_effects
                        {
                            set.extend(d.iter().copied());
                        }
                    }
                }
                set
            }
        };
        Type::Fn {
            params,
            ret: Box::new(ret),
            effects,
        }
    }

    /// Check a call through an `fn`-typed callee. `site` is
    /// the synthetic lambda key when the callee is a lambda
    /// literal (exact edge to the fixed-point graph);
    /// variable callees record their type's effect set
    /// directly (the snapshot approximation documented on
    /// `infer_lambda`).
    fn check_closure_call(
        &mut self,
        params: &[Type],
        ret: &Type,
        effects: &BTreeSet<Effect>,
        site: Option<String>,
        args: &[Arg],
        span: Span,
    ) -> Type {
        if args.len() != params.len() {
            self.error(
                E0303,
                format!(
                    "closure expects {} argument(s), found {}",
                    params.len(),
                    args.len()
                ),
                span,
            );
            return ret.clone();
        }
        for (arg, expected) in args.iter().zip(params.iter()) {
            self.reject_named(arg, "closures");
            self.check_expr_against(&arg.value, expected);
        }
        self.propagate_call_effects(effects, &site, span);
        ret.clone()
    }

    /// Record a closure invocation's effects at the current
    /// site: contract purity, call-graph edges for literal
    /// callees, direct effects otherwise, startup effects in
    /// global initializers. Shared by closure calls and by
    /// `sort_by`'s comparator invocation.
    fn propagate_call_effects(
        &mut self,
        effects: &BTreeSet<Effect>,
        site: &Option<String>,
        span: Span,
    ) {
        if self.phase.in_contract {
            match &site {
                Some(key) => {
                    if let Some(current) = &self.phase.current_fn {
                        self.contract_calls
                            .push((current.clone(), span, key.clone()));
                    }
                }
                None if !effects.is_empty() => {
                    self.error(
                        E0402,
                        format!(
                            "contracts cannot call effectful closures (effects: {})",
                            Effect::list(effects)
                        ),
                        span,
                    );
                }
                None => {}
            }
        } else if let Some(current) = &self.phase.current_fn {
            match &site {
                Some(key) => {
                    self.call_edges
                        .entry(current.clone())
                        .or_default()
                        .insert(key.clone());
                }
                None => {
                    self.direct_effects
                        .entry(current.clone())
                        .or_default()
                        .extend(effects.iter().copied());
                }
            }
        } else if self.phase.context == Context::Global {
            match &site {
                Some(key) => {
                    self.startup_calls.insert(key.clone());
                }
                None => {
                    self.startup_effects.extend(effects.iter().copied());
                }
            }
        }
    }

    fn infer_call(&mut self, callee: &Expr, args: &[Arg], span: Span) -> Type {
        let ExprKind::Path(path) = &callee.kind else {
            let ty = self.infer_expr(callee);
            if let Type::Fn {
                params,
                ret,
                effects,
            } = ty
            {
                let site = match &callee.kind {
                    ExprKind::Lambda(_) => Some(Self::lambda_key(callee.span)),
                    _ => None,
                };
                return self.check_closure_call(&params, &ret, &effects, site, args, span);
            }
            self.error_help(
                E0304,
                "this expression is not callable",
                callee.span,
                "Call a top-level function or a closure value.",
            );
            return Type::Never;
        };

        if matches!(classify_path(path), PathClass::Single(_)) {
            let name = &path[0];
            if let Some(builtin) = Builtin::lookup(name) {
                return self.check_builtin(builtin, args, span);
            }
            if let Some(sig) = self.functions.get(name).cloned() {
                if self.phase.context == Context::Global {
                    self.error_help(
                        E0315,
                        format!("global constant calls function `{name}`"),
                        span,
                        "Global constants are evaluated before functions; use only literals, constructors, and pure built-ins.",
                    );
                    return Type::Never;
                }
                return self.check_user_call(&sig, args, span);
            }
            if let Some(ty) = self.aliases.get(name).cloned() {
                if let Type::Record(fields) = ty {
                    return self.check_record_constructor(name, &fields, args, span);
                }
                self.error(
                    E0304,
                    format!("type alias `{name}` is not a constructor"),
                    span,
                );
                return Type::Never;
            }
            match BuiltinCtor::from_single(name) {
                Some(BuiltinCtor::Some) => {
                    self.require_positional(args, BuiltinCtor::Some.name(), span);
                    let inner = self.single_arg_type(args, BuiltinCtor::Some.name(), span);
                    return Type::Option(Box::new(inner));
                }
                Some(BuiltinCtor::Ok) => {
                    self.require_positional(args, BuiltinCtor::Ok.name(), span);
                    let inner = self.single_arg_type(args, BuiltinCtor::Ok.name(), span);
                    return Type::Result(Box::new(inner), Box::new(Type::Never));
                }
                Some(BuiltinCtor::Err) => {
                    self.require_positional(args, BuiltinCtor::Err.name(), span);
                    let inner = self.single_arg_type(args, BuiltinCtor::Err.name(), span);
                    return Type::Result(Box::new(Type::Never), Box::new(inner));
                }
                _ => {}
            }
            if self.enums.contains_key(name) {
                self.error_help(
                    E0303,
                    format!("enum constructor `{name}` must be qualified"),
                    span,
                    format!("Write `{name}.Variant(...)`."),
                );
                return Type::Never;
            }
            // A known value that is not a function: this is the
            // documented no-function-values rejection, not an
            // unknown name (lookup_var also marks the binding
            // used, so no spurious unused warning follows).
            let value_ty = match self.lookup_var(name) {
                Some((ty, _)) => Some(ty),
                None => self.globals.get(name).cloned(),
            };
            if let Some(ty) = value_ty {
                if let Type::Fn {
                    params,
                    ret,
                    effects,
                } = ty
                {
                    return self.check_closure_call(&params, &ret, &effects, None, args, span);
                }
                self.error_help(
                    E0304,
                    format!("`{name}` has type {}, not a function", ty.render()),
                    span,
                    "Magilingua has no function values for named functions; call a top-level function by name or a closure value.",
                );
                return Type::Never;
            }
            self.error(E0301, format!("unknown function `{name}`"), span);
            return Type::Never;
        }

        if let PathClass::Pair(namespace, member) = classify_path(path) {
            if let Some(info) = self.enums.get(namespace).cloned() {
                let variant = member;
                let Some((_, payload, _)) = info.variant(variant) else {
                    self.error(
                        E0305,
                        format!("enum `{}` has no variant `{variant}`", info.name),
                        span,
                    );
                    return Type::Never;
                };
                if args.len() != payload.len() {
                    self.error(
                        E0303,
                        format!(
                            "constructor `{}.{}` expects {} argument(s), found {}",
                            info.name,
                            variant,
                            payload.len(),
                            args.len()
                        ),
                        span,
                    );
                    return Type::Enum(info.name.clone());
                }
                for (arg, expected) in args.iter().zip(payload.iter()) {
                    self.reject_named(arg, "enum constructors");
                    self.check_expr_against(&arg.value, expected);
                }
                return Type::Enum(info.name.clone());
            }
            match BuiltinCtor::from_qualified(namespace, member) {
                Some(BuiltinCtor::None) => {
                    if !args.is_empty() {
                        self.error(E0303, "`Option.None` takes no arguments", span);
                    }
                    return Type::Option(Box::new(Type::Never));
                }
                Some(BuiltinCtor::Some) => {
                    self.require_positional(args, BuiltinCtor::Some.qualified_name(), span);
                    let inner =
                        self.single_arg_type(args, BuiltinCtor::Some.qualified_name(), span);
                    return Type::Option(Box::new(inner));
                }
                Some(BuiltinCtor::Ok) => {
                    self.require_positional(args, BuiltinCtor::Ok.qualified_name(), span);
                    let inner = self.single_arg_type(args, BuiltinCtor::Ok.qualified_name(), span);
                    return Type::Result(Box::new(inner), Box::new(Type::Never));
                }
                Some(BuiltinCtor::Err) => {
                    self.require_positional(args, BuiltinCtor::Err.qualified_name(), span);
                    let inner = self.single_arg_type(args, BuiltinCtor::Err.qualified_name(), span);
                    return Type::Result(Box::new(Type::Never), Box::new(inner));
                }
                None => {}
            }
            if self.lookup_var(namespace).is_some() || self.globals.contains_key(namespace) {
                self.error_help(
                    E0304,
                    format!("method call `{namespace}.{member}` is not supported"),
                    span,
                    "Call a function and pass the value explicitly, for example `push(xs, 1)`.",
                );
                return Type::Never;
            }
        }

        // Dotted calls: a chain rooted at a known value is a
        // method call (checked first, so locals shadowing a
        // builtin/fn name read as values here — matching the
        // Pair branch above); fn/builtin roots are the same
        // documented not-first-class rejection as values.
        let root: &str = match classify_path(path) {
            PathClass::Pair(namespace, _) => namespace,
            PathClass::Chain(segments) => &segments[0],
            PathClass::Single(_) => unreachable!("handled above"),
        };
        if matches!(classify_path(path), PathClass::Chain(_))
            && (self.lookup_var(root).is_some() || self.globals.contains_key(root))
        {
            self.error_help(
                E0304,
                format!("method call `{}` is not supported", path.join(".")),
                span,
                "Call a function and pass the value explicitly, for example `push(xs, 1)`.",
            );
            return Type::Never;
        }
        if self.functions.contains_key(root) {
            self.error_help(
                E0304,
                format!("function `{root}` is not a first-class value"),
                span,
                "Call it directly, or pass its result as an argument.",
            );
            return Type::Never;
        }
        if Builtin::lookup(root).is_some() {
            self.error_help(
                E0304,
                format!("builtin `{root}` is not a first-class value"),
                span,
                "Call it directly, or pass its result as an argument.",
            );
            return Type::Never;
        }
        self.error(
            E0301,
            format!("unknown function `{}`", path.join(".")),
            span,
        );
        Type::Never
    }

    fn check_user_call(&mut self, sig: &FnSig, args: &[Arg], span: Span) -> Type {
        if args.len() != sig.params.len() {
            self.error(
                E0303,
                format!(
                    "function `{}` expects {} argument(s), found {}",
                    sig.name,
                    sig.params.len(),
                    args.len()
                ),
                span,
            );
            return sig.ret.clone();
        }
        for (arg, (_, expected, _)) in args.iter().zip(sig.params.iter()) {
            self.reject_named(arg, "functions");
            self.check_expr_against(&arg.value, expected);
        }
        if self.phase.in_contract {
            if let Some(current) = &self.phase.current_fn {
                self.contract_calls
                    .push((current.clone(), span, sig.name.clone()));
            }
        } else if let Some(current) = &self.phase.current_fn {
            self.call_edges
                .entry(current.clone())
                .or_default()
                .insert(sig.name.clone());
        } else if self.phase.context == Context::Global {
            self.startup_calls.insert(sig.name.clone());
        }
        sig.ret.clone()
    }

    fn check_record_constructor(
        &mut self,
        name: &str,
        fields: &BTreeMap<String, Type>,
        args: &[Arg],
        span: Span,
    ) -> Type {
        let mut seen = BTreeSet::new();
        for arg in args {
            let Some(field_name) = &arg.name else {
                self.error_help(
                    E0303,
                    format!("constructor `{name}` requires named arguments"),
                    arg.value.span,
                    format!("Write `{name}(field: value, ...)`."),
                );
                continue;
            };
            if !seen.insert(field_name.clone()) {
                self.error(
                    E0204,
                    format!("field `{field_name}` is initialized more than once"),
                    arg.name_span.unwrap_or(arg.value.span),
                );
                continue;
            }
            match fields.get(field_name) {
                Some(expected) => self.check_expr_against(&arg.value, expected),
                None => {
                    self.error(
                        E0305,
                        format!("record `{name}` has no field `{field_name}`"),
                        arg.name_span.unwrap_or(arg.value.span),
                    );
                }
            }
        }
        for field in fields.keys() {
            if !seen.contains(field) {
                self.error_help(
                    E0303,
                    format!("missing field `{field}` in `{name}` constructor"),
                    span,
                    "Record constructors must initialize every field exactly once.",
                );
            }
        }
        Type::Record(fields.clone())
    }

    fn reject_named(&mut self, arg: &Arg, what: &str) {
        if let Some(name) = &arg.name {
            self.error(
                E0303,
                format!("{what} use positional arguments, not `{name}:`"),
                arg.name_span.unwrap_or(arg.value.span),
            );
        }
    }

    fn require_positional(&mut self, args: &[Arg], what: &str, span: Span) {
        if !args.is_empty() && args.iter().any(|a| a.name.is_some()) {
            self.error(E0303, format!("`{what}` uses a positional argument"), span);
        }
    }

    fn single_arg_type(&mut self, args: &[Arg], what: &str, span: Span) -> Type {
        if args.len() != 1 {
            self.error(
                E0303,
                format!("`{what}` expects exactly 1 argument, found {}", args.len()),
                span,
            );
            return Type::Never;
        }
        self.infer_expr(&args[0].value)
    }

    fn check_builtin(&mut self, builtin: Builtin, args: &[Arg], span: Span) -> Type {
        let name = builtin.name();
        if let Some(effect) = builtin.effect() {
            if self.phase.in_contract {
                self.error(
                    E0402,
                    format!("contracts cannot call effectful builtin `{name}`"),
                    span,
                );
            } else if self.phase.context == Context::Global {
                self.error(
                    E0315,
                    format!("global constant calls effectful builtin `{name}`"),
                    span,
                );
            } else if let Some(current) = &self.phase.current_fn {
                self.direct_effects
                    .entry(current.clone())
                    .or_default()
                    .insert(effect);
            } else if self.phase.context == Context::Test {
                // Tests run under an explicit policy; no function effect to
                // propagate, and the runtime still enforces the policy.
            }
        }

        let arity = |checker: &mut Self, n: usize| -> bool {
            if args.len() != n {
                checker.error(
                    E0303,
                    format!("`{name}` expects {n} argument(s), found {}", args.len()),
                    span,
                );
                false
            } else {
                true
            }
        };

        match builtin {
            Builtin::Print => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Nil
            }
            Builtin::Str | Builtin::TypeOf => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.infer_expr(&args[0].value);
                }
                Type::Str
            }
            Builtin::Len => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    let ty = self.infer_expr(&args[0].value);
                    if !matches!(ty, Type::Str | Type::List(_) | Type::Map(_, _)) {
                        self.error(
                            E0302,
                            format!("`len` expects Str, List, or Map, found `{}`", ty.render()),
                            args[0].value.span,
                        );
                    }
                }
                Type::Int
            }
            Builtin::Push => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    let list_ty = self.infer_expr(&args[0].value);
                    if let Type::List(inner) = list_ty {
                        self.check_expr_against(&args[1].value, &inner);
                    } else if list_ty != Type::Never {
                        self.error(
                            E0302,
                            format!("`push` expects a List, found `{}`", list_ty.render()),
                            args[0].value.span,
                        );
                    }
                    self.require_mutable_arg(&args[0].value, name);
                }
                Type::Nil
            }
            Builtin::Pop => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    let list_ty = self.infer_expr(&args[0].value);
                    self.require_mutable_arg(&args[0].value, name);
                    return match list_ty {
                        Type::List(inner) => Type::Option(inner),
                        Type::Never => Type::Option(Box::new(Type::Never)),
                        other => {
                            self.error(
                                E0302,
                                format!("`pop` expects a List, found `{}`", other.render()),
                                args[0].value.span,
                            );
                            Type::Option(Box::new(Type::Never))
                        }
                    };
                }
                Type::Option(Box::new(Type::Never))
            }
            Builtin::Get => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    let map_ty = self.infer_expr(&args[0].value);
                    match map_ty {
                        Type::Map(key, value) => {
                            self.check_expr_against(&args[1].value, &key);
                            return Type::Option(value);
                        }
                        Type::Never => return Type::Option(Box::new(Type::Never)),
                        other => {
                            self.error(
                                E0302,
                                format!("`get` expects a Map, found `{}`", other.render()),
                                args[0].value.span,
                            );
                        }
                    }
                }
                Type::Option(Box::new(Type::Never))
            }
            Builtin::Set => {
                if arity(self, 3) {
                    for arg in args {
                        self.reject_named(arg, "built-in functions");
                    }
                    let map_ty = self.infer_expr(&args[0].value);
                    if let Type::Map(key, value) = map_ty {
                        if !key.is_map_key() {
                            self.error(
                                E0312,
                                format!("map key type `{}` is not allowed", key.render()),
                                span,
                            );
                        }
                        self.check_expr_against(&args[1].value, &key);
                        self.check_expr_against(&args[2].value, &value);
                    } else if map_ty != Type::Never {
                        self.error(
                            E0302,
                            format!("`set` expects a Map, found `{}`", map_ty.render()),
                            args[0].value.span,
                        );
                    }
                    self.require_mutable_arg(&args[0].value, name);
                }
                Type::Nil
            }
            Builtin::Keys => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    let map_ty = self.infer_expr(&args[0].value);
                    if let Type::Map(key, _) = map_ty {
                        return Type::List(key);
                    }
                    if map_ty != Type::Never {
                        self.error(
                            E0302,
                            format!("`keys` expects a Map, found `{}`", map_ty.render()),
                            args[0].value.span,
                        );
                    }
                }
                Type::List(Box::new(Type::Never))
            }
            Builtin::Has => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    let map_ty = self.infer_expr(&args[0].value);
                    if let Type::Map(key, _) = map_ty {
                        self.check_expr_against(&args[1].value, &key);
                    } else if map_ty != Type::Never {
                        self.error(
                            E0302,
                            format!("`has` expects a Map, found `{}`", map_ty.render()),
                            args[0].value.span,
                        );
                    }
                }
                Type::Bool
            }
            Builtin::Join => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::List(Box::new(Type::Str)));
                    self.check_expr_against(&args[1].value, &Type::Str);
                }
                Type::Str
            }
            Builtin::Split => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                    self.check_expr_against(&args[1].value, &Type::Str);
                }
                Type::List(Box::new(Type::Str))
            }
            Builtin::Trim => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Str
            }
            Builtin::Contains | Builtin::StartsWith | Builtin::EndsWith => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                    self.check_expr_against(&args[1].value, &Type::Str);
                }
                Type::Bool
            }
            Builtin::Chars => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::List(Box::new(Type::Str))
            }
            Builtin::ParseInt => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Option(Box::new(Type::Int))
            }
            Builtin::ParseFloat => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Option(Box::new(Type::Float))
            }
            Builtin::Abs => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    let ty = self.infer_expr(&args[0].value);
                    return match ty {
                        Type::Int => Type::Int,
                        Type::Float => Type::Float,
                        Type::Never => Type::Never,
                        other => {
                            self.error(
                                E0302,
                                format!("`abs` expects Int or Float, found `{}`", other.render()),
                                args[0].value.span,
                            );
                            Type::Never
                        }
                    };
                }
                Type::Int
            }
            Builtin::Min | Builtin::Max => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    let first = self.infer_expr(&args[0].value);
                    self.check_expr_against(&args[1].value, &first);
                    if !matches!(&first, Type::Int | Type::Float) {
                        if first != Type::Never {
                            self.error(
                                E0302,
                                format!(
                                    "`{name}` expects Int or Float, found `{}`",
                                    first.render()
                                ),
                                args[0].value.span,
                            );
                        }
                        return Type::Never;
                    }
                    return first;
                }
                Type::Int
            }
            Builtin::Sort => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    let ty = self.infer_expr(&args[0].value);
                    match &ty {
                        Type::List(inner)
                            if matches!(**inner, Type::Int | Type::Float | Type::Str) =>
                        {
                            return ty;
                        }
                        Type::Never => return Type::Never,
                        _ => {
                            self.error(
                                E0302,
                                format!(
                                    "`{name}` expects List<Int>, List<Float>, or List<Str>, found `{}`",
                                    ty.render()
                                ),
                                args[0].value.span,
                            );
                            return Type::Never;
                        }
                    }
                }
                Type::Never
            }
            Builtin::SortBy => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    let list_ty = self.infer_expr(&args[0].value);
                    let elem = match &list_ty {
                        Type::List(e) => (**e).clone(),
                        Type::Never => Type::Never,
                        other => {
                            self.error(
                                E0302,
                                format!("`{name}` expects a List, found `{}`", other.render()),
                                args[0].value.span,
                            );
                            Type::Never
                        }
                    };
                    let less_ty = self.infer_expr(&args[1].value);
                    match &less_ty {
                        Type::Fn {
                            params,
                            ret,
                            effects,
                        } => {
                            if params.len() != 2 {
                                self.error(
                                    E0302,
                                    format!(
                                        "`{name}` comparator expects 2 parameters, found {}",
                                        params.len()
                                    ),
                                    args[1].value.span,
                                );
                            } else {
                                for param in params {
                                    if !compatible(&elem, param) || !compatible(param, &elem) {
                                        self.error(
                                            E0302,
                                            format!(
                                                "`{name}` comparator parameter `{}` does not match element type `{}`",
                                                param.render(),
                                                elem.render()
                                            ),
                                            args[1].value.span,
                                        );
                                    }
                                }
                                if !compatible(ret, &Type::Bool) || !compatible(&Type::Bool, ret) {
                                    self.error(
                                        E0302,
                                        format!(
                                            "`{name}` comparator must return Bool, found `{}`",
                                            ret.render()
                                        ),
                                        args[1].value.span,
                                    );
                                }
                                // Mirror closure calls: an arity
                                // error above skips propagation (no
                                // E0403 pile-on); signature type
                                // errors do not.
                                let site = match &args[1].value.kind {
                                    ExprKind::Lambda(_) => {
                                        Some(Self::lambda_key(args[1].value.span))
                                    }
                                    _ => None,
                                };
                                self.propagate_call_effects(effects, &site, args[1].value.span);
                            }
                        }
                        Type::Never => {}
                        other => {
                            self.error(
                                E0302,
                                format!(
                                    "`{name}` expects a fn(T, T) -> Bool comparator, found `{}`",
                                    other.render()
                                ),
                                args[1].value.span,
                            );
                        }
                    }
                    if matches!(list_ty, Type::List(_)) {
                        return list_ty;
                    }
                }
                Type::Never
            }
            Builtin::ParseJson => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Result(Box::new(Type::Json), Box::new(Type::Str))
            }
            Builtin::ToJson | Builtin::JsonType => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                }
                Type::Str
            }
            Builtin::JsonGet => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                    self.check_expr_against(&args[1].value, &Type::Str);
                }
                Type::Option(Box::new(Type::Json))
            }
            Builtin::JsonIndex => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                    self.check_expr_against(&args[1].value, &Type::Int);
                }
                Type::Option(Box::new(Type::Json))
            }
            Builtin::JsonStr => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                }
                Type::Option(Box::new(Type::Str))
            }
            Builtin::JsonInt | Builtin::JsonLen => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                }
                Type::Option(Box::new(Type::Int))
            }
            Builtin::JsonFloat => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                }
                Type::Option(Box::new(Type::Float))
            }
            Builtin::JsonBool => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                }
                Type::Option(Box::new(Type::Bool))
            }
            Builtin::JsonKeys => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Json);
                }
                Type::Option(Box::new(Type::List(Box::new(Type::Str))))
            }
            Builtin::JsonNull => {
                arity(self, 0);
                Type::Json
            }
            Builtin::JsonFromBool => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Bool);
                }
                Type::Json
            }
            Builtin::JsonFromInt => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Int);
                }
                Type::Json
            }
            Builtin::JsonFromFloat => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Float);
                }
                Type::Json
            }
            Builtin::JsonFromStr => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Json
            }
            Builtin::JsonArray => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::List(Box::new(Type::Json)));
                }
                Type::Json
            }
            Builtin::JsonObject => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(
                        &args[0].value,
                        &Type::Map(Box::new(Type::Str), Box::new(Type::Json)),
                    );
                }
                Type::Json
            }
            Builtin::Range => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Int);
                    self.check_expr_against(&args[1].value, &Type::Int);
                }
                Type::List(Box::new(Type::Int))
            }
            Builtin::Assert => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Bool);
                }
                Type::Nil
            }
            Builtin::AssertEq => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    let first = self.infer_expr(&args[0].value);
                    let second = self.infer_expr(&args[1].value);
                    if join(&first, &second).is_none() {
                        self.error(
                            E0302,
                            format!(
                                "`assert_eq` compares incompatible types `{}` and `{}`",
                                first.render(),
                                second.render()
                            ),
                            span,
                        );
                    }
                }
                Type::Nil
            }
            Builtin::Panic => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Never
            }
            Builtin::Float => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Int);
                }
                Type::Float
            }
            Builtin::Int => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Float);
                }
                Type::Int
            }
            Builtin::ClockMs => {
                arity(self, 0);
                Type::Int
            }
            Builtin::RandInt => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Int);
                    self.check_expr_against(&args[1].value, &Type::Int);
                }
                Type::Int
            }
            Builtin::ReadFile => {
                if arity(self, 1) {
                    self.reject_named(&args[0], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                }
                Type::Result(Box::new(Type::Str), Box::new(Type::Str))
            }
            Builtin::WriteFile => {
                if arity(self, 2) {
                    self.reject_named(&args[0], "built-in functions");
                    self.reject_named(&args[1], "built-in functions");
                    self.check_expr_against(&args[0].value, &Type::Str);
                    self.check_expr_against(&args[1].value, &Type::Str);
                }
                Type::Result(Box::new(Type::Nil), Box::new(Type::Str))
            }
        }
    }

    fn require_mutable_arg(&mut self, expr: &Expr, builtin: &str) {
        if !self.is_mutable_place(expr) {
            self.error_help(
                E0307,
                format!("`{builtin}` mutates its argument, which is not a mutable place"),
                expr.span,
                "Bind the collection with `let mut` and pass the variable itself.",
            );
        }
    }
}

fn stmt_diverges(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Return { .. } | Stmt::Break(_) | Stmt::Continue(_)
    )
}

fn needs_annotation(ty: &Type) -> bool {
    match ty {
        Type::List(inner) => matches!(**inner, Type::Never),
        Type::Option(inner) => matches!(**inner, Type::Never),
        Type::Map(key, value) => matches!(**key, Type::Never) || matches!(**value, Type::Never),
        _ => false,
    }
}
