//! Native (AOT) backend prototype: compiles the checked program
//! to a self-contained Rust source file (std only), builds it
//! with `rustc -O`, and runs the resulting binary as a
//! subprocess, mapping its trap protocol back to `RunResult`.
//!
//! Bounded subset (fail-closed outside it, E0705; a
//! `Policy::host_effects` host is also rejected E0705 — the
//! generated binary cannot consult a library host):
//! `Int`/`Bool`/
//! `Nil`/`Str`/`Float` values (owned `String`s; reads clone,
//! since Magilingua values are shared), lists of
//! scalars/lists/records/enums/options/maps (container
//! nesting depth capped at 100 — see MAX_CONTAINER_DEPTH)
//! (on-demand display and recursive charged-size helpers
//! mirror the tree walker's `charged_size` incl.
//! `Rc`-identity dedup), maps with scalar/container values
//! (nested maps included, scalar keys only; Float keys trap
//! E0312 at runtime like tree), records with
//! scalar/container fields,
//! enums with scalar/container payloads
//! (generated enums behind `Rc`, mirroring the tree walker's
//! payload sharing), and `Result` with scalar/container/
//! `Never`/nested sides plus container `Option`
//! values (`Rc<RefCell<...>>`/generated structs mirroring
//! aliasing; snapshot `for`), user function calls,
//! while/for-range loops, if/match on scalars (including
//! string-literal patterns via synthetic bindings + guards),
//! `print`/`str`/
//! `len`/`type_of`/`float`/`int`/`push`/`pop`/`range`/`get`/
//! `has`/`set`/`keys`/`split`/`join`/`assert`/`assert_eq`/
//! `read_file`/`write_file`/`trim`/`contains`/`starts_with`/
//! `ends_with`/`chars`/`parse_int`/`parse_float`/`abs`/
//! `min`/`max`/`panic`/`clock_ms`/`rand_int` builtins (fs via
//! a generated port of the tree walker's dirfd-anchored
//! sandbox; the full builtin surface),
//! string interpolation, contracts, and `?`
//! propagation following the checker's Err-side compatibility
//! (escape values are rebuilt at the enclosing function's
//! return type, so Ok payloads may convert; body escapes are
//! consumed at the function's boundary with `ensures` still
//! running; contract escapes bypass their function's boundary
//! structurally and are consumed at the first matching caller
//! boundary — a statically detected type-changing consumption
//! fails closed E0705).
//! Float
//! rendering is a byte-exact port of the runtime's
//! `format_float`; NaN ordering traps E0611 like the tree
//! walker's `compare_values`. The tree walker and VM remain the
//! differential oracles; generated-code trap *points* for the
//! step budget follow the native tick policy (per arithmetic
//! op, per call, per loop iteration), the same documented
//! divergence class as the VM's per-instruction ticks. All
//! other trap codes/messages/spans are constructed identically.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;

use crate::ast::*;
use crate::builtins::Builtin;
use crate::diag::{
    E0208, E0301, E0308, E0312, E0401, E0501, E0502, E0503, E0601, E0602, E0603, E0604, E0605,
    E0606, E0607, E0611, E0701, E0702, E0703, E0704, E0705,
};
use crate::runtime::{Policy, RunResult, Trap, Value};
use crate::span::Span;
use crate::types::{Checked, Effect, Type};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum STy {
    Int,
    Float,
    Bool,
    Nil,
    /// Diverging expression (return/break-terminated block);
    /// unifies with any expected type, binds without annotation.
    Never,
    /// Owned string values (literals, `str()` results,
    /// concatenation). Reads clone (generated code is owned;
    /// Magilingua values are shared/immutable).
    Str,
    /// Shared list (`Rc<RefCell<Vec<_>>>`, mirroring the tree
    /// walker's aliasing); elements are scalars only.
    List(Box<STy>),
    /// `Option` of a scalar (arises from `pop`); matched with
    /// `Some`/`None` patterns in the subset.
    Option(Box<STy>),
    /// Shared ordered map (scalar keys/values), mirroring the
    /// tree walker's BTreeMap + MapKey (Bool < Int < Str).
    Map(Box<STy>, Box<STy>),
    /// Record value: sorted fields of any subset type.
    /// Identity is the
    /// field shape (tree records are structural); the generated
    /// struct name derives from the shape (see record_name).
    Record(Vec<(String, STy)>),
    /// Enum value by declaration name (variants/payloads live
    /// in the Gen registry; payloads are scalars).
    Enum(String),
    /// JSON tree value (`Rc<MgJson>` in generated code):
    /// produced by `parse_json`, consumed by `json_*`/`to_json`.
    Json,
    /// `Result<Ok, Err>` with scalar payloads (Never allowed
    /// on either side from unannotated ctor expressions).
    Result(Box<STy>, Box<STy>),
    /// Closure value: `Rc<MgFn_<sig>>` dispatching to the
    /// per-site generated functions (see `lambda_text`).
    /// Identity is params+ret only: effect sets are a
    /// checker-level contract (gating in generated code is
    /// per-body-builtin at identical spans), so sigs differing
    /// only in effects share one dispatch enum — representing
    /// effects here made them distinct registry/walker types
    /// and double-emitted `MgFn_<sig>` (E0428, PR #73 review
    /// follow-up).
    Fn {
        params: Vec<STy>,
        ret: Box<STy>,
    },
}

impl STy {
    fn rust(&self) -> String {
        match self {
            STy::Int => "i64".to_string(),
            STy::Float => "f64".to_string(),
            STy::Bool => "bool".to_string(),
            STy::Nil => "()".to_string(),
            STy::Never => "!".to_string(),
            STy::Str => "String".to_string(),
            STy::List(elem) => {
                format!("std::rc::Rc<std::cell::RefCell<Vec<{}>>>", elem.rust())
            }
            STy::Option(inner) => format!("Option<{}>", inner.rust()),
            STy::Map(_, v) => format!(
                "std::rc::Rc<std::cell::RefCell<std::collections::BTreeMap<MgKey, {}>>>",
                v.rust()
            ),
            STy::Record(fields) => format!("std::rc::Rc<{}>", record_name(fields)),
            STy::Enum(name) => format!("std::rc::Rc<MgEnum_{}>", rust_ident(name)),
            STy::Json => "std::rc::Rc<MgJson>".to_string(),
            STy::Result(ok, err) => format!("Result<{}, {}>", ok.rust(), err.rust()),
            STy::Fn { .. } => format!("std::rc::Rc<MgFn_{}>", helper_tag(self)),
        }
    }
    fn default_expr_with(
        &self,
        enums: &BTreeMap<String, Vec<(String, Vec<STy>)>>,
        fn_dummies: &BTreeMap<String, String>,
    ) -> String {
        self.default_expr_inner(enums, &mut BTreeSet::new(), fn_dummies)
    }

    /// Whether `default_expr` can produce a finite value for
    /// this type without a cycle placeholder. Containers
    /// default empty/`None` without touching element types;
    /// an enum needs one variant whose payloads all have
    /// defaults off the current descent path (`visiting`).
    /// Globals without one are rejected E0705 before
    /// emission: the generated `State` literal evaluates
    /// every global's default at startup, so a placeholder
    /// there would panic before the real initializer runs.
    fn has_default(
        &self,
        enums: &BTreeMap<String, Vec<(String, Vec<STy>)>>,
        visiting: &mut BTreeSet<String>,
    ) -> bool {
        match self {
            STy::Int | STy::Float | STy::Bool | STy::Nil | STy::Never | STy::Str | STy::Json => {
                true
            }
            STy::List(_) | STy::Option(_) | STy::Map(_, _) => true,
            STy::Record(fields) => fields.iter().all(|(_, t)| t.has_default(enums, visiting)),
            STy::Result(ok, err) => {
                (**ok != STy::Never && ok.has_default(enums, visiting))
                    || (**err != STy::Never && err.has_default(enums, visiting))
            }
            STy::Enum(name) => {
                if !visiting.insert(name.clone()) {
                    return false;
                }
                let found = enums.get(name).is_some_and(|variants| {
                    variants
                        .iter()
                        .any(|(_, payload)| payload.iter().all(|t| t.has_default(enums, visiting)))
                });
                visiting.remove(name);
                found
            }
            // `fn` types always have a finite default: a
            // registered dummy closure site (see
            // `Gen::fn_dummies`) whose body panics if ever
            // called — unreachable before initializers run.
            STy::Fn { .. } => true,
        }
    }

    /// `visiting` holds enum names on the current default
    /// descent path: re-entering one (a recursive enum) yields
    /// `unreachable!()` instead of recursing forever when
    /// generating host code. Variant choice prefers a
    /// terminating base case (see `has_default`), so the
    /// placeholder only remains as a typecheck-only fallback
    /// on paths emission rejects for globals.
    fn default_expr_inner(
        &self,
        enums: &BTreeMap<String, Vec<(String, Vec<STy>)>>,
        visiting: &mut BTreeSet<String>,
        fn_dummies: &BTreeMap<String, String>,
    ) -> String {
        match self {
            STy::Int => "0".to_string(),
            STy::Float => "0.0".to_string(),
            STy::Str => "String::new()".to_string(),
            STy::Bool => "false".to_string(),
            STy::Nil | STy::Never => "()".to_string(),
            STy::Json => "std::rc::Rc::new(MgJson::Null)".to_string(),
            STy::List(elem) => format!(
                "std::rc::Rc::new(std::cell::RefCell::new(Vec::<{}>::new()))",
                elem.rust()
            ),
            STy::Option(_) => "None".to_string(),
            STy::Map(_, _) => {
                "std::rc::Rc::new(std::cell::RefCell::new(std::collections::BTreeMap::new()))"
                    .to_string()
            }
            STy::Record(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(name, ty)| {
                        format!(
                            "f_{name}: {}",
                            ty.default_expr_inner(enums, visiting, fn_dummies)
                        )
                    })
                    .collect();
                format!(
                    "std::rc::Rc::new({} {{ {} }})",
                    record_name(fields),
                    parts.join(", ")
                )
            }
            // Globals are overwritten by their initializers in
            // `mg_program`, but Rust evaluates the State
            // literal (with these defaults) first — so the
            // chosen variant must terminate: first variant
            // with all-terminating payload defaults (base
            // case), else the first variant as a typecheck
            // fallback (emission rejects such globals E0705).
            STy::Enum(name) => {
                if !visiting.insert(name.clone()) {
                    return "unreachable!()".to_string();
                }
                let variants = enums.get(name).cloned().unwrap_or_default();
                let chosen = variants
                    .iter()
                    .find(|(_, payload)| payload.iter().all(|t| t.has_default(enums, visiting)))
                    .or_else(|| variants.first())
                    .map(|(v, p)| (v.clone(), p.clone()));
                let rendered = match chosen {
                    Some((variant, payload)) => {
                        if payload.is_empty() {
                            format!(
                                "std::rc::Rc::new(MgEnum_{}::{})",
                                rust_ident(name),
                                enum_variant_rust(&variant)
                            )
                        } else {
                            let defs: Vec<String> = payload
                                .iter()
                                .map(|t| t.default_expr_inner(enums, visiting, fn_dummies))
                                .collect();
                            format!(
                                "std::rc::Rc::new(MgEnum_{}::{}({}))",
                                rust_ident(name),
                                enum_variant_rust(&variant),
                                defs.join(", ")
                            )
                        }
                    }
                    None => "unreachable!()".to_string(),
                };
                visiting.remove(name);
                rendered
            }
            // Registered dummy closure for this signature
            // (see `Gen::fn_dummies`); the placeholder only
            // remains if no dummy was built (rejected paths).
            STy::Fn { .. } => fn_dummies
                .get(&helper_tag(self))
                .cloned()
                .unwrap_or_else(|| "unreachable!()".to_string()),
            STy::Result(ok, err) => {
                if **ok != STy::Never && ok.has_default(enums, visiting) {
                    format!("Ok({})", ok.default_expr_inner(enums, visiting, fn_dummies))
                } else if **err != STy::Never && err.has_default(enums, visiting) {
                    format!(
                        "Err({})",
                        err.default_expr_inner(enums, visiting, fn_dummies)
                    )
                } else if **ok != STy::Never {
                    format!("Ok({})", ok.default_expr_inner(enums, visiting, fn_dummies))
                } else if **err != STy::Never {
                    format!(
                        "Err({})",
                        err.default_expr_inner(enums, visiting, fn_dummies)
                    )
                } else {
                    "unreachable!()".to_string()
                }
            }
        }
    }
    /// Static label for `type_of` (lists are dynamic: only the
    /// empty label is static; see TypeOf codegen).
    fn label(&self) -> &'static str {
        match self {
            STy::Int => "Int",
            STy::Float => "Float",
            STy::Bool => "Bool",
            STy::Str => "Str",
            STy::Nil => "Nil",
            STy::Never => "Never",
            STy::Option(_) => "Option",
            STy::List(_) => "List",
            STy::Map(_, _) => "Map",
            STy::Record(_) => "Record",
            STy::Enum(_) => "Enum",
            STy::Json => "Json",
            STy::Result(_, _) => "Result",
            STy::Fn { .. } => "Fn",
        }
    }
}

/// Values whose generated representation is owned and must be
/// cloned on read (Magilingua reads share; generated reads of
/// locals would otherwise move out of the binding).
fn needs_clone_read(ty: &STy) -> bool {
    matches!(
        ty,
        STy::Str
            | STy::List(_)
            | STy::Option(_)
            | STy::Map(_, _)
            | STy::Record(_)
            | STy::Enum(_)
            | STy::Json
            | STy::Result(_, _)
            | STy::Fn { .. }
    )
}

/// Recursive tag naming generated helper functions for a
/// subset type (`list_list_int`, `option_rec<hash>`, …).
/// Injective by construction: each container constructor
/// prefixes its components' tags.
/// Encode a Magilingua declaration name as a Rust identifier
/// fragment. Source identifiers contain no dots; namespace
/// qualification introduces them (`lib.helper`), and `_`
/// doubles so the encoding stays injective (`_d` arises only
/// from `.`, never from a literal `_d`, which encodes `__d`).
fn rust_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '_' => out.push_str("__"),
            '.' => out.push_str("_d"),
            c => out.push(c),
        }
    }
    out
}

fn helper_tag(ty: &STy) -> String {
    match ty {
        STy::Int => "int".to_string(),
        STy::Bool => "bool".to_string(),
        STy::Str => "str".to_string(),
        STy::Float => "float".to_string(),
        STy::Nil => "nil".to_string(),
        STy::Never => "never".to_string(),
        STy::Json => "json".to_string(),
        STy::List(e) => format!("list_{}", helper_tag(e)),
        STy::Option(i) => format!("option_{}", helper_tag(i)),
        STy::Map(k, v) => format!("map_{}{}", helper_tag(k), helper_tag(v)),
        STy::Record(f) => format!("rec_{}", record_name(f)),
        STy::Enum(n) => format!("enum_{}", rust_ident(n)),
        STy::Result(o, e) => format!("result_{}{}", helper_tag(o), helper_tag(e)),
        STy::Fn { params, ret, .. } => {
            let params: Vec<String> = params.iter().map(helper_tag).collect();
            format!("fn_{}__{}", params.join("_"), helper_tag(ret))
        }
    }
}

fn expr_is_empty_coll(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::List(items) if items.is_empty())
        || matches!(&e.kind, ExprKind::MapLit(entries) if entries.is_empty())
}

/// Whether widening `from` -> `to` preserves `Rc` identity
/// of every shared container in the value. Conversions
/// rebuild `List`/`Map` nodes whose type changed, severing
/// aliasing — sound only at read-only sites (Eq/assert_eq).
/// Result/Option/Record/Enum wrappers rebuild freely: their
/// payloads keep Rc identity when their own conversions
/// preserve it. Escaping sites (if/match/literal assembly)
/// require this predicate.
fn widen_preserves_rc(from: &STy, to: &STy) -> bool {
    if from == to {
        return true;
    }
    match (from, to) {
        (STy::List(_), STy::List(_)) | (STy::Map(_, _), STy::Map(_, _)) => false,
        (STy::Option(a), STy::Option(b)) => widen_preserves_rc(a, b),
        (STy::Result(oa, ea), STy::Result(ob, eb)) => {
            widen_preserves_rc(oa, ob) && widen_preserves_rc(ea, eb)
        }
        (STy::Record(fa), STy::Record(fb)) => fa
            .iter()
            .zip(fb.iter())
            .all(|((_, ta), (_, tb))| widen_preserves_rc(ta, tb)),
        (STy::Enum(_), STy::Enum(_)) => true,
        (STy::Never, _) => true,
        _ => false,
    }
}

fn widen_name(from: &STy, to: &STy) -> String {
    let ft = helper_tag(from);
    format!("mgh_widen_{}_{}__to__{}", ft.len(), ft, helper_tag(to))
}

fn size_fn_name(ty: &STy) -> String {
    format!("mgh_size_{}", helper_tag(ty))
}

/// Maximum container nesting depth admitted by
/// `nested_elem_ok`. Generated Rust types nest one
/// `Rc<RefCell<...>>` layer per container level along a
/// type path. rustc's drop-check overflows (E0320) at
/// syntactic depth ~33 under the default recursion limit
/// (measured: depth 32 compiles, 34 overflows; boxing
/// elements is worse, overflowing at 28). The generated
/// crate pins `#![recursion_limit = "1024"]` (PRELUDE_HEAD),
/// under which depth 100 compiles (measured; depth 200
/// needs 4096). The cap sits at the parser's own depth
/// bound (E0208 beyond ~90 nested literals): deeper types
/// fail closed E0705 cleanly for host-built ASTs that
/// bypass the parser.
const MAX_CONTAINER_DEPTH: usize = 100;

/// Element/inner types admitted inside containers:
/// recursive over admitted contents; depth is
/// parser-bounded (E0208).
fn nested_elem_ok(ty: &STy) -> bool {
    nested_elem_ok_depth(ty, 0)
}

fn nested_elem_ok_depth(ty: &STy, depth: usize) -> bool {
    if depth > MAX_CONTAINER_DEPTH {
        return false;
    }
    match ty {
        STy::Int | STy::Float | STy::Bool | STy::Str => true,
        STy::List(inner) => nested_elem_ok_depth(inner, depth + 1),
        // Option wrappers recurse: pop results (Option<List>,
        // Option<Record>) are first-class contents; a `Never`
        // inner (`[None]` literals) is admitted too.
        STy::Option(inner) => **inner == STy::Never || nested_elem_ok_depth(inner, depth + 1),
        // Maps nest anywhere scalar keys hold (values are
        // themselves nested_elem_ok types).
        STy::Map(k, v) => {
            matches!(**k, STy::Int | STy::Bool | STy::Str | STy::Float)
                && nested_elem_ok_depth(v, depth + 1)
        }
        STy::Record(fields) => fields
            .iter()
            .all(|(_, f)| nested_elem_ok_depth(f, depth + 1)),
        STy::Enum(_) => true,
        STy::Json => true,
        // Results nest as contents when both sides are
        // themselves admissible contents (or `Never`).
        STy::Result(ok, err) => {
            let side = |t: &STy| *t == STy::Never || nested_elem_ok_depth(t, depth + 1);
            side(ok) && side(err)
        }
        // Closure types nest as contents when their
        // parameter/result types are themselves admissible.
        STy::Fn { params, ret, .. } => {
            params.iter().all(|p| nested_elem_ok_depth(p, depth + 1))
                && (**ret == STy::Never || nested_elem_ok_depth(ret, depth + 1))
        }
        _ => false,
    }
}

/// Deterministic generated struct name for a record shape
/// (FNV-1a over the canonical "field:Type;" rendering).
fn record_name(fields: &[(String, STy)]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut mix = |bytes: &[u8]| {
        for b in bytes {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    for (name, ty) in fields {
        mix(name.as_bytes());
        mix(b":");
        mix(ty.rust().as_bytes());
        mix(b";");
    }
    format!("MgRec{:x}", hash)
}

/// Generated Rust name for an enum variant. Magilingua
/// identifiers may collide with Rust keywords (`Self`, `crate`,
/// …), so generated variants carry a `V_` prefix; display text
/// always uses the original Magilingua name.
fn enum_variant_rust(name: &str) -> String {
    format!("V_{name}")
}

fn subset_ty(ty: &Type) -> Option<STy> {
    match ty {
        Type::Int => Some(STy::Int),
        Type::Float => Some(STy::Float),
        Type::Bool => Some(STy::Bool),
        Type::Nil => Some(STy::Nil),
        Type::Str => Some(STy::Str),
        Type::List(elem) => match subset_ty(elem) {
            Some(e) if nested_elem_ok(&e) => Some(STy::List(Box::new(e))),
            _ => None,
        },
        Type::Map(k, v) => {
            // Keys: Int/Bool/Str/Float. Float keys can never
            // be inserted (tree traps E0312 at key conversion),
            // but empty Float-keyed maps from signatures are
            // representable and run; operations trap E0312.
            let key_ok = |t: &STy| matches!(t, STy::Int | STy::Bool | STy::Str | STy::Float);
            match (subset_ty(k), subset_ty(v)) {
                (Some(kk), Some(vv)) if key_ok(&kk) && nested_elem_ok(&vv) => {
                    Some(STy::Map(Box::new(kk), Box::new(vv)))
                }
                _ => None,
            }
        }
        Type::Json => Some(STy::Json),
        Type::Enum(name) => Some(STy::Enum(name.clone())),
        Type::Result(ok, err) => {
            // Payloads inferred from a lone ctor (`Ok(7)` in a
            // global) carry `Never` on the uninferred side;
            // other sides may be any nested_elem_ok type.
            let scalar_or_never = |t: &Type| match t {
                Type::Never => Some(STy::Never),
                _ => match subset_ty(t) {
                    Some(s) if nested_elem_ok(&s) => Some(s),
                    _ => None,
                },
            };
            match (scalar_or_never(ok), scalar_or_never(err)) {
                (Some(ok), Some(err)) => Some(STy::Result(Box::new(ok), Box::new(err))),
                _ => None,
            }
        }
        // Record fields may be any subset type (scalars,
        // scalar lists/maps, nested records, enums): inner
        // container element restrictions are enforced by the
        // recursive subset_ty calls.
        Type::Record(fields) => {
            let mut out: Vec<(String, STy)> = Vec::new();
            for (name, fty) in fields {
                out.push((name.clone(), subset_ty(fty)?));
            }
            Some(STy::Record(out))
        }
        Type::Option(inner) => match subset_ty(inner) {
            Some(e) if nested_elem_ok(&e) => Some(STy::Option(Box::new(e))),
            _ => None,
        },
        Type::Fn { params, ret, .. } => {
            let mut sty_params = Vec::with_capacity(params.len());
            for param in params {
                sty_params.push(subset_ty(param)?);
            }
            Some(STy::Fn {
                params: sty_params,
                ret: Box::new(subset_ty(ret)?),
            })
        }
        _ => None,
    }
}

/// Resolve a declared annotation to a subset type (`List<Int>`
/// hints for empty literals; aliases resolved via `Checked`).
fn typeexpr_to_sty(te: &TypeExpr, checked: &Checked) -> Option<STy> {
    match te {
        TypeExpr::Named { name, args, .. } => match name.as_str() {
            "Int" => Some(STy::Int),
            "Float" => Some(STy::Float),
            "Bool" => Some(STy::Bool),
            "Str" => Some(STy::Str),
            "Nil" => Some(STy::Nil),
            "Json" => Some(STy::Json),
            "List" if args.len() == 1 => match typeexpr_to_sty(&args[0], checked) {
                Some(e) if nested_elem_ok(&e) => Some(STy::List(Box::new(e))),
                _ => None,
            },
            "Result" if args.len() == 2 => {
                let ok = typeexpr_to_sty(&args[0], checked);
                let err = typeexpr_to_sty(&args[1], checked);
                match (ok, err) {
                    (Some(o), Some(e))
                        if (nested_elem_ok(&o) || o == STy::Never)
                            && (nested_elem_ok(&e) || e == STy::Never) =>
                    {
                        Some(STy::Result(Box::new(o), Box::new(e)))
                    }
                    _ => None,
                }
            }
            "Map" if args.len() == 2 => {
                let kk = typeexpr_to_sty(&args[0], checked);
                let vv = typeexpr_to_sty(&args[1], checked);
                match (kk, vv) {
                    (Some(k @ (STy::Int | STy::Bool | STy::Str | STy::Float)), Some(v))
                        if nested_elem_ok(&v) =>
                    {
                        Some(STy::Map(Box::new(k), Box::new(v)))
                    }
                    _ => None,
                }
            }
            "Option" if args.len() == 1 => match typeexpr_to_sty(&args[0], checked) {
                Some(e) if nested_elem_ok(&e) => Some(STy::Option(Box::new(e))),
                _ => None,
            },
            _ if args.is_empty() && checked.enums.contains_key(name) => {
                Some(STy::Enum(name.clone()))
            }
            _ => checked.aliases.get(name).and_then(subset_ty),
        },
        TypeExpr::Record { fields, .. } => {
            let mut out: Vec<(String, STy)> = Vec::new();
            for field in fields {
                out.push((field.name.clone(), typeexpr_to_sty(&field.ty, checked)?));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Some(STy::Record(out))
        }
        TypeExpr::Fn { params, ret, .. } => {
            let mut sty_params = Vec::with_capacity(params.len());
            for param in params {
                sty_params.push(typeexpr_to_sty(param, checked)?);
            }
            Some(STy::Fn {
                params: sty_params,
                ret: Box::new(typeexpr_to_sty(ret, checked)?),
            })
        }
    }
}

#[derive(Clone, Copy)]
enum Ctor {
    Some,
    Ok,
    Err,
}

impl Ctor {
    fn name(self) -> &'static str {
        match self {
            Ctor::Some => "Some",
            Ctor::Ok => "Ok",
            Ctor::Err => "Err",
        }
    }
}

fn e0705(message: String, span: Span) -> Trap {
    Trap::new(E0705, message, span)
}

enum Entry {
    Main,
    Test(String),
    BootOnly {
        code: &'static str,
        message: String,
        help: Option<String>,
    },
}

fn depth_gate(program: &Program) -> Option<RunResult> {
    depth_excess_span(program).map(|span| RunResult {
        output: String::new(),
        value: None,
        trap: Some(Trap::new(
            E0208,
            format!("program nested too deeply (limit {MAX_AST_DEPTH})"),
            span,
        )),
    })
}

pub(crate) fn run_main_native(program: &Program, checked: &Checked, policy: Policy) -> RunResult {
    if let Some(gated) = depth_gate(program) {
        return gated;
    }
    let entry = if checked.functions.contains_key("main") {
        Entry::Main
    } else {
        Entry::BootOnly {
            code: E0308,
            message: "`main` is not defined".to_string(),
            help: Some("Add `fn main() { ... }` or use `magilingua test`.".to_string()),
        }
    };
    run_native(program, checked, &policy, &entry)
}

pub(crate) fn run_test_native(
    program: &Program,
    checked: &Checked,
    policy: Policy,
    test_name: &str,
) -> RunResult {
    if let Some(gated) = depth_gate(program) {
        return gated;
    }
    let entry = if checked.tests.iter().any(|t| t.name == test_name) {
        Entry::Test(test_name.to_string())
    } else {
        Entry::BootOnly {
            code: E0301,
            message: format!("test `{test_name}` does not exist"),
            help: None,
        }
    };
    let mut result = run_native(program, checked, &policy, &entry);
    if result.trap.is_none() {
        result.value = Some(Value::Nil);
    }
    result
}

fn run_native(program: &Program, checked: &Checked, policy: &Policy, entry: &Entry) -> RunResult {
    // The generated binary performs its own sandboxed fs; it
    // cannot consult a library host. Fail closed rather than
    // silently bypass the host seam. BootOnly never runs user
    // code, so its diagnostic keeps priority.
    if policy.host_effects.is_some() && !matches!(entry, Entry::BootOnly { .. }) {
        return RunResult {
            output: String::new(),
            value: None,
            trap: Some(Trap::new(
                E0705,
                "native backend does not support host effects".to_string(),
                Span::point(0),
            )),
        };
    }
    let source = match compile_to_rust(program, checked, policy, entry) {
        Ok(source) => source,
        Err(trap) => {
            return RunResult {
                output: String::new(),
                value: None,
                trap: Some(trap),
            };
        }
    };
    run_native_source(&source)
}

/// Inverse of the generated trap protocol's field escaping
/// (`\\`, `\n`, `\r`, `\x1f`): generated messages may carry raw
/// newlines/quotes (e.g. assert_eq renderings), which the
/// line-based protocol must not pass through literally.
fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('x') => {
                // Consume the "1f" of \x1f when present.
                let mut peeked = String::new();
                for _ in 0..2 {
                    if let Some(n) = chars.next() {
                        peeked.push(n);
                    }
                }
                if peeked == "1f" {
                    out.push('\u{1f}');
                } else {
                    out.push('x');
                    out.push_str(&peeked);
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn run_native_source(source: &str) -> RunResult {
    // Unique temp dir per invocation: pid + timestamp + a
    // process-local counter (parallel test threads share a pid
    // and can share a coarse clock tick).
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "magilingua-native-{}-{nanos}-{n}",
        std::process::id()
    ));
    let finish = |result: RunResult| -> RunResult {
        let _ = std::fs::remove_dir_all(&dir);
        result
    };
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return finish(RunResult {
            output: String::new(),
            value: None,
            trap: Some(Trap::new(
                E0705,
                format!("native backend could not create a temp directory: {error}"),
                Span::point(0),
            )),
        });
    }
    let src_path = dir.join("main.rs");
    let bin_path = dir.join("prog");
    if let Err(error) = std::fs::write(&src_path, source) {
        return finish(RunResult {
            output: String::new(),
            value: None,
            trap: Some(Trap::new(
                E0705,
                format!("native backend could not write generated source: {error}"),
                Span::point(0),
            )),
        });
    }
    // One retry: parallel hosts (test suites invoking many
    // native runs at once) can transiently fail rustc's linker
    // step under resource contention; deterministic codegen
    // errors simply fail twice.
    let mut compiled = Command::new("rustc")
        .args(["-O", "--edition", "2021", "-o"])
        .arg(&bin_path)
        .arg(&src_path)
        .output();
    if let Ok(out) = &compiled
        && !out.status.success()
    {
        std::thread::sleep(std::time::Duration::from_millis(200));
        compiled = Command::new("rustc")
            .args(["-O", "--edition", "2021", "-o"])
            .arg(&bin_path)
            .arg(&src_path)
            .output();
    }
    let compiled = match compiled {
        Ok(out) if out.status.success() => out,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let excerpt: String = stderr.chars().take(4000).collect();
            return finish(RunResult {
                output: String::new(),
                value: None,
                trap: Some(Trap::new(
                    E0705,
                    format!("rustc failed to compile the native program: {excerpt}"),
                    Span::point(0),
                )),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return finish(RunResult {
                output: String::new(),
                value: None,
                trap: Some(Trap::new(
                    E0705,
                    "rustc was not found on PATH; the native backend requires a Rust toolchain",
                    Span::point(0),
                )),
            });
        }
        Err(error) => {
            return finish(RunResult {
                output: String::new(),
                value: None,
                trap: Some(Trap::new(
                    E0705,
                    format!("rustc could not be started: {error}"),
                    Span::point(0),
                )),
            });
        }
    };
    let _ = compiled;
    let ran = match Command::new(&bin_path).output() {
        Ok(out) => out,
        Err(error) => {
            return finish(RunResult {
                output: String::new(),
                value: None,
                trap: Some(Trap::new(
                    E0705,
                    format!("native binary could not be run: {error}"),
                    Span::point(0),
                )),
            });
        }
    };
    let stdout = String::from_utf8_lossy(&ran.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("MAGILINGUA_TRAP\u{1f}") {
            let fields: Vec<&str> = rest.split('\u{1f}').collect();
            if fields.len() == 5 {
                let start: usize = fields[2].parse().unwrap_or(0);
                let end: usize = fields[3].parse().unwrap_or(0);
                let span = if start == usize::MAX {
                    None
                } else {
                    Some(Span::new(start, end))
                };
                return finish(RunResult {
                    output: stdout,
                    value: None,
                    trap: Some(Trap {
                        code: fields[0].to_string(),
                        message: unescape_field(fields[1]),
                        span,
                        help: if fields[4].is_empty() {
                            None
                        } else {
                            Some(unescape_field(fields[4]))
                        },
                    }),
                });
            }
        }
        if let Some(rest) = line.strip_prefix("MAGILINGUA_OK\u{1f}") {
            let fields: Vec<&str> = rest.split('\u{1f}').collect();
            let value = match fields.first().copied() {
                Some("Int") => fields
                    .get(1)
                    .and_then(|s| s.parse::<i64>().ok())
                    .map(Value::Int),
                Some("Bool") => fields.get(1).map(|s| Value::Bool(*s == "true")),
                _ => Some(Value::Nil),
            };
            return finish(RunResult {
                output: stdout,
                value,
                trap: None,
            });
        }
    }
    let message = match ran.status.code() {
        Some(code) => format!("native binary ended without a result report (exit {code})"),
        None => "native binary terminated by a signal without a result report".to_string(),
    };
    finish(RunResult {
        output: stdout,
        value: None,
        trap: Some(Trap::new(E0705, message, Span::point(0))),
    })
}

// ------------------------------------------------------------------ codegen

/// One lambda literal site: declaration, resolved `fn`
/// signature (None when a parameter/result type is outside
/// the subset — creation then fails E0705), and captures
/// resolved during body generation.
#[derive(Clone)]
struct LambdaSite {
    decl: LambdaDecl,
    sig: Option<STy>,
    captures: Option<Vec<(String, STy)>>,
}

impl LambdaSite {
    fn captures_list(&self) -> Vec<(String, STy)> {
        self.captures.clone().unwrap_or_default()
    }
}

fn cap_struct_name(site_idx: usize) -> String {
    format!("MgCap{site_idx}")
}

/// Synthetic panic-bodied site giving a `fn` signature a
/// finite default value for the startup State literal.
/// Never called before initializers overwrite it (and
/// unreachable from checked programs otherwise).
fn dummy_lambda_site(sig: STy) -> LambdaSite {
    let params = match &sig {
        STy::Fn { params, .. } => params.clone(),
        _ => unreachable!("dummy site built only for fn sigs"),
    };
    let span = Span::point(usize::MAX);
    let decl = LambdaDecl {
        params: (0..params.len())
            .map(|i| Param {
                name: format!("mg_p{i}"),
                name_span: span,
                ty: TypeExpr::Named {
                    name: "Int".to_string(),
                    args: Vec::new(),
                    span,
                },
                span,
            })
            .collect(),
        ret: None,
        effects: Some(Vec::new()),
        effect_spans: Vec::new(),
        body: Block {
            stmts: Vec::new(),
            tail: Some(Box::new(Expr::new(
                ExprKind::Call(
                    Box::new(Expr::new(ExprKind::Path(vec!["panic".to_string()]), span)),
                    vec![Arg {
                        name: None,
                        name_span: None,
                        value: Expr::new(
                            ExprKind::Str("unreachable dummy closure".to_string()),
                            span,
                        ),
                    }],
                ),
                span,
            ))),
            span,
        },
        span,
    };
    LambdaSite {
        decl,
        sig: Some(sig),
        captures: Some(Vec::new()),
    }
}

/// Pre-collect every lambda literal in the program (stable
/// site indices in source encounter order), so early
/// emissions (eq/size walker arms generated mid-body) can
/// reference later sites by name.
fn collect_lambda_sites(program: &Program, checked: &Checked) -> Vec<LambdaSite> {
    fn walk_block(block: &Block, out: &mut Vec<LambdaDecl>) {
        for stmt in &block.stmts {
            walk_stmt(stmt, out);
        }
        if let Some(tail) = &block.tail {
            walk_expr(tail, out);
        }
    }
    fn walk_stmt(stmt: &Stmt, out: &mut Vec<LambdaDecl>) {
        match stmt {
            Stmt::Let { value, .. } => walk_expr(value, out),
            Stmt::Assign { target, value, .. } => {
                walk_expr(target, out);
                walk_expr(value, out);
            }
            Stmt::Expr(expr) => walk_expr(expr, out),
            Stmt::Return { value, .. } => {
                if let Some(value) = value {
                    walk_expr(value, out);
                }
            }
            Stmt::While { cond, body, .. } => {
                walk_expr(cond, out);
                walk_block(body, out);
            }
            Stmt::For { iter, body, .. } => {
                walk_expr(iter, out);
                walk_block(body, out);
            }
            Stmt::Break(_) | Stmt::Continue(_) => {}
        }
    }
    fn walk_expr(expr: &Expr, out: &mut Vec<LambdaDecl>) {
        match &expr.kind {
            ExprKind::Lambda(decl) => {
                out.push((**decl).clone());
                walk_block(&decl.body, out);
            }
            ExprKind::Interp(parts) => {
                for part in parts {
                    if let StrPart::Expr(inner) = part {
                        walk_expr(inner, out);
                    }
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    walk_expr(item, out);
                }
            }
            ExprKind::MapLit(entries) => {
                for (key, value) in entries {
                    walk_expr(key, out);
                    walk_expr(value, out);
                }
            }
            ExprKind::Field(base, ..) => walk_expr(base, out),
            ExprKind::Index(base, index) => {
                walk_expr(base, out);
                walk_expr(index, out);
            }
            ExprKind::Call(callee, args) => {
                walk_expr(callee, out);
                for arg in args {
                    walk_expr(&arg.value, out);
                }
            }
            ExprKind::Unary(_, operand) => walk_expr(operand, out),
            ExprKind::Binary(_, lhs, rhs) => {
                walk_expr(lhs, out);
                walk_expr(rhs, out);
            }
            ExprKind::If(cond, then_block, else_block) => {
                walk_expr(cond, out);
                walk_block(then_block, out);
                if let Some(block) = else_block {
                    walk_block(block, out);
                }
            }
            ExprKind::Match(scrutinee, arms) => {
                walk_expr(scrutinee, out);
                for arm in arms {
                    if let Some(guard) = &arm.guard {
                        walk_expr(guard, out);
                    }
                    walk_expr(&arm.body, out);
                }
            }
            ExprKind::Block(block) => walk_block(block, out),
            ExprKind::Try(inner) => walk_expr(inner, out),
            _ => {}
        }
    }

    let mut decls: Vec<LambdaDecl> = Vec::new();
    for item in &program.items {
        match item {
            Item::Fn(decl) => {
                for condition in decl.requires.iter().chain(decl.ensures.iter()) {
                    walk_expr(condition, &mut decls);
                }
                walk_block(&decl.body, &mut decls);
            }
            Item::Test(decl) => walk_block(&decl.body, &mut decls),
            Item::Global(decl) => walk_expr(&decl.value, &mut decls),
            _ => {}
        }
    }
    decls
        .into_iter()
        .map(|decl| {
            let sig = (|| {
                let mut params = Vec::with_capacity(decl.params.len());
                for param in &decl.params {
                    params.push(typeexpr_to_sty(&param.ty, checked)?);
                }
                let ret = match &decl.ret {
                    Some(te) => typeexpr_to_sty(te, checked)?,
                    None => STy::Nil,
                };
                Some(STy::Fn {
                    params,
                    ret: Box::new(ret),
                })
            })();
            LambdaSite {
                decl,
                sig,
                captures: None,
            }
        })
        .collect()
}

struct Gen<'a> {
    checked: &'a Checked,
    globals_ty: BTreeMap<String, STy>,
    globals_order: Vec<String>,
    shapes: std::cell::RefCell<BTreeMap<String, Vec<(String, STy)>>>,
    enums: BTreeMap<String, Vec<(String, Vec<STy>)>>,
    /// On-demand display helpers for List/Option of
    /// non-scalar elements (fn name -> the List/Option type).
    display_helpers: std::cell::RefCell<BTreeMap<String, STy>>,
    /// On-demand recursive charged-size functions
    /// (fn name -> the container type).
    size_helpers: std::cell::RefCell<BTreeMap<String, STy>>,
    /// On-demand Never-widening conversion functions
    /// (fn name -> (from, to) subset types).
    widenings: std::cell::RefCell<BTreeMap<String, (STy, STy)>>,
    /// Lazily computed recursive-type sets for the iterative
    /// walkers: types reaching a payload cycle (adaptor types,
    /// whose size/display/equality route through the walkers)
    /// and the walker node universe (variant name -> type).
    /// `None` until first computed; empty when no cycle exists.
    walker_adaptors: std::cell::RefCell<Option<BTreeSet<STy>>>,
    /// Lambda sites pre-collected from the AST (stable
    /// indices for `Site<i>` variants; captures/resolution
    /// filled during body generation).
    lambda_sites: std::cell::RefCell<Vec<LambdaSite>>,
    /// Every `fn` signature type mentioned anywhere
    /// (for `MgFn_<sig>` enum emission, incl. zero-site sigs).
    fn_sigs: std::cell::RefCell<BTreeSet<STy>>,
    /// Dummy closure defaults per `fn` signature tag,
    /// built lazily by `fn_dummies` (registers dummy sites).
    fn_dummy_exprs: std::cell::RefCell<Option<BTreeMap<String, String>>>,
    /// Container types whose display routes through
    /// `mgh_disp_walk` (registered by `str_helper_for`):
    /// seeds for the walker node universe at emission time.
    display_roots: std::cell::RefCell<BTreeSet<STy>>,
}

#[derive(Clone, Copy)]
struct Ctx {
    stmt_pos: bool,
    breakable: bool,
    in_contract: bool,
}

struct FnGen<'a> {
    g: &'a Gen<'a>,
    scopes: Vec<BTreeMap<String, STy>>,
    // (break label, continue label) per enclosing loop; empty
    // string = bare break/continue (while loops).
    loop_labels: Vec<(String, String)>,
    /// Expected-type hint for the next expression (empty-list
    /// literals); set at let/return/call-arg/tail sites.
    expect: Option<STy>,
    ret: STy,
    counter: usize,
    /// Synthetic equality guards accumulated by `gen_pattern`
    /// for string-literal patterns in the arm currently being
    /// generated (cleared/taken per match arm by `gen_match`).
    str_pat_guards: Vec<String>,
}

fn compile_to_rust(
    program: &Program,
    checked: &Checked,
    policy: &Policy,
    entry: &Entry,
) -> Result<String, Trap> {
    let mut globals_ty: BTreeMap<String, STy> = BTreeMap::new();
    let mut globals_order: Vec<String> = Vec::new();
    for item in &program.items {
        if let Item::Global(decl) = item {
            let ty = checked
                .globals
                .get(&decl.name)
                .and_then(subset_ty)
                .ok_or_else(|| {
                    e0705(
                        format!(
                            "native backend does not support the type of global `{}`",
                            decl.name
                        ),
                        decl.span,
                    )
                })?;
            globals_ty.insert(decl.name.clone(), ty);
            globals_order.push(decl.name.clone());
        }
    }
    for sig in checked.functions.values() {
        for (pname, pty, pspan) in &sig.params {
            if subset_ty(pty).is_none() {
                return Err(e0705(
                    format!(
                        "native backend does not support type {} of parameter `{pname}`",
                        pty.render()
                    ),
                    *pspan,
                ));
            }
        }
        if subset_ty(&sig.ret).is_none() {
            return Err(e0705(
                format!(
                    "native backend does not support return type {} of `{}`",
                    sig.ret.render(),
                    sig.name
                ),
                sig.span,
            ));
        }
    }
    // Enum registry: payloads must be nested_elem_ok types
    // (scalars and admitted containers).
    let mut enums: BTreeMap<String, Vec<(String, Vec<STy>)>> = BTreeMap::new();
    for info in checked.enums.values() {
        let mut variants: Vec<(String, Vec<STy>)> = Vec::new();
        for (vname, payload_tys, vspan) in &info.variants {
            let mut payload: Vec<STy> = Vec::new();
            for pty in payload_tys {
                match subset_ty(pty) {
                    Some(s) if nested_elem_ok(&s) => {
                        payload.push(s);
                    }
                    _ => {
                        return Err(e0705(
                            format!(
                                "native backend does not support payload type {} in variant `{}.{}`",
                                pty.render(),
                                info.name,
                                vname
                            ),
                            *vspan,
                        ));
                    }
                }
            }
            variants.push((vname.clone(), payload));
        }
        enums.insert(info.name.clone(), variants);
    }
    // Recursive enum types are supported: types on or reaching
    // a payload cycle route size/display/equality through the
    // iterative walkers (`Gen::walker_text`), mirroring the
    // tree walker's bounded traversals; all other codegen
    // recursion over payload *types* is guarded by visited sets
    // (`need_size`, `need_widening`, `default_expr`).
    // Globals are constructed in the generated State literal
    // before initializers run: a type with no finite default
    // (every variant payload transitively requires the type,
    // with no empty-container/None escape) cannot be
    // defaulted — fail closed cleanly here instead of
    // panicking at binary startup.
    for item in &program.items {
        if let Item::Global(decl) = item {
            let ty = &globals_ty[&decl.name];
            if !ty.has_default(&enums, &mut BTreeSet::new()) {
                return Err(e0705(
                    format!(
                        "native backend: global `{}` has a recursive type with no finite default value",
                        decl.name
                    ),
                    decl.span,
                ));
            }
        }
    }
    let codegen = Gen {
        checked,
        globals_ty,
        globals_order,
        shapes: std::cell::RefCell::new(BTreeMap::new()),
        enums,
        display_helpers: std::cell::RefCell::new(BTreeMap::new()),
        size_helpers: std::cell::RefCell::new(BTreeMap::new()),
        widenings: std::cell::RefCell::new(BTreeMap::new()),
        walker_adaptors: std::cell::RefCell::new(None),
        display_roots: std::cell::RefCell::new(BTreeSet::new()),
        lambda_sites: std::cell::RefCell::new(collect_lambda_sites(program, checked)),
        fn_sigs: std::cell::RefCell::new(BTreeSet::new()),
        fn_dummy_exprs: std::cell::RefCell::new(None),
    };
    // Register dummy closure sites before body generation
    // so every dispatch/eq/walker enumeration (which happens
    // during body generation) includes their variants.
    codegen.fn_dummies();
    for variants in codegen.enums.values() {
        for (_, payload) in variants {
            for pty in payload {
                codegen.register_sty(pty)?;
            }
        }
    }
    // Pre-register record shapes from signatures/globals/aliases
    // so struct definitions exist for every shape codegen meets.
    for sig in checked.functions.values() {
        for (_, pty, _) in &sig.params {
            codegen.register_type(pty)?;
        }
        codegen.register_type(&sig.ret)?;
    }
    for ty in checked.globals.values() {
        codegen.register_type(ty)?;
    }
    for ty in checked.aliases.values() {
        codegen.register_type(ty)?;
    }
    codegen.generate(program, policy, entry)
}

const PRELUDE_HEAD: &str = r#"#![allow(warnings)]
#![recursion_limit = "1024"]
use std::io::{BufWriter, Write as _};
struct MgTrap { code: &'static str, message: String, start: usize, end: usize, help: Option<String>, esc: Option<Box<dyn std::any::Any>> }
impl MgTrap {
    fn coded(code: &'static str, message: impl Into<String>, start: usize, end: usize, help: Option<String>) -> MgTrap {
        MgTrap { code, message: message.into(), start, end, help, esc: None }
    }
}
// `?`-propagation channel: carries the escaped Result/Option
// value across call boundaries (downcast at the caller's
// closure boundary, where ensures run on it — mirroring the
// tree walker's Control::Return unwrapping). Contract `?`
// escapes bypass their function's boundary structurally
// (straight-line `return Err(..)` in generated contracts)
// and are consumed at the first matching caller boundary,
// statically checked in the host compiler.
fn mgh_escape_box<T: 'static>(v: T) -> MgTrap {
    MgTrap { code: "", message: String::new(), start: 0, end: 0, help: None, esc: Some(Box::new(v)) }
}
type R<T> = Result<T, MgTrap>;
struct State {
    steps: u64,
    depth: usize,
    max_steps: u64,
    max_depth: usize,
    alloc_bytes: u64,
    max_alloc_bytes: u64,
    allow_io: bool,
    allow_fs: bool,
    allow_time: bool,
    allow_rand: bool,
    rng_state: u64,
    fs_root: String,
    out: BufWriter<std::io::Stdout>,
"#;

const PRELUDE_TAIL: &str = r#"}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum MgKey { B(bool), I(i64), S(String), F(u64) }

// ---- JSON values (mirror of the tree walker's JsonValue) ----
#[derive(Clone, PartialEq)]
enum MgJson {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<std::rc::Rc<MgJson>>),
    Map(std::collections::BTreeMap<String, std::rc::Rc<MgJson>>),
}
fn mgh_json_size(j: &std::rc::Rc<MgJson>) -> u64 {
    let mut mg_total: u64 = 0;
    let mut mg_seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut mg_stack: Vec<std::rc::Rc<MgJson>> = vec![j.clone()];
    while let Some(mg_node) = mg_stack.pop() {
        if !mg_seen.insert(std::rc::Rc::as_ptr(&mg_node) as usize) {
            continue;
        }
        match &*mg_node {
            MgJson::Null | MgJson::Bool(_) | MgJson::Int(_) | MgJson::Float(_) => {
                mg_total += 16;
            }
            MgJson::Str(mg_s) => {
                mg_total += 16 + mg_s.len() as u64;
            }
            MgJson::List(mg_items) => {
                mg_total += 16 + 8 * mg_items.len() as u64;
                for mg_c in mg_items {
                    mg_stack.push(mg_c.clone());
                }
            }
            MgJson::Map(mg_map) => {
                mg_total += 16;
                for (mg_k, mg_v) in mg_map.iter() {
                    mg_total += 16 + mg_k.len() as u64;
                    mg_stack.push(mg_v.clone());
                }
            }
        }
    }
    mg_total
}
fn mgh_json_depth(
    st: &mut State,
    mg_j: &MgJson,
    mg_s: usize,
    mg_e: usize,
) -> Result<usize, MgTrap> {
    let mut mg_max: usize = 0;
    let mut mg_stack: Vec<(&MgJson, usize)> = vec![(mg_j, 0)];
    while let Some((mg_node, mg_level)) = mg_stack.pop() {
        mgh_tick(st, mg_s, mg_e)?;
        match mg_node {
            MgJson::List(mg_items) => {
                mg_max = mg_max.max(mg_level + 1);
                if mg_level + 1 > 512 {
                    return Ok(mg_level + 1);
                }
                for mg_c in mg_items {
                    mg_stack.push((mg_c, mg_level + 1));
                }
            }
            MgJson::Map(mg_map) => {
                mg_max = mg_max.max(mg_level + 1);
                if mg_level + 1 > 512 {
                    return Ok(mg_level + 1);
                }
                for mg_c in mg_map.values() {
                    mg_stack.push((mg_c, mg_level + 1));
                }
            }
            _ => {}
        }
    }
    Ok(mg_max)
}
fn mgh_json_array(
    st: &mut State,
    mg_items: &Vec<std::rc::Rc<MgJson>>,
    mg_s: usize,
    mg_e: usize,
) -> Result<std::rc::Rc<MgJson>, MgTrap> {
    let mut mg_max_child: usize = 0;
    for mg_item in mg_items.iter() {
        mg_max_child = mg_max_child.max(mgh_json_depth(st, mg_item, mg_s, mg_e)?);
    }
    if mg_max_child + 1 > 512 {
        return Err(MgTrap::coded(
            __MG_E0607__,
            "`json_array` would nest JSON too deeply",
            mg_s,
            mg_e,
            None,
        ));
    }
    Ok(std::rc::Rc::new(MgJson::List(mg_items.clone())))
}
fn mgh_json_object(
    st: &mut State,
    mg_map: &std::collections::BTreeMap<MgKey, std::rc::Rc<MgJson>>,
    mg_s: usize,
    mg_e: usize,
) -> Result<std::rc::Rc<MgJson>, MgTrap> {
    let mut mg_out: std::collections::BTreeMap<String, std::rc::Rc<MgJson>> =
        std::collections::BTreeMap::new();
    let mut mg_max_child: usize = 0;
    for (mg_k, mg_v) in mg_map.iter() {
        let mg_key = match mg_k {
            MgKey::S(mg_s2) => mg_s2.clone(),
            _ => {
                return Err(MgTrap::coded(
                    __MG_E0611__,
                    "`json_object` expects Str keys",
                    mg_s,
                    mg_e,
                    None,
                ));
            }
        };
        mg_max_child = mg_max_child.max(mgh_json_depth(st, mg_v, mg_s, mg_e)?);
        mg_out.insert(mg_key, mg_v.clone());
    }
    if mg_max_child + 1 > 512 {
        return Err(MgTrap::coded(
            __MG_E0607__,
            "`json_object` would nest JSON too deeply",
            mg_s,
            mg_e,
            None,
        ));
    }
    Ok(std::rc::Rc::new(MgJson::Map(mg_out)))
}
fn mgh_json_escape_into(mg_s: &str, mg_out: &mut String) {
    mg_out.push('"');
    for mg_c in mg_s.chars() {
        match mg_c {
            '"' => mg_out.push_str("\\\""),
            '\\' => mg_out.push_str("\\\\"),
            '\n' => mg_out.push_str("\\n"),
            '\r' => mg_out.push_str("\\r"),
            '\t' => mg_out.push_str("\\t"),
            '\u{8}' => mg_out.push_str("\\b"),
            '\u{c}' => mg_out.push_str("\\f"),
            mg_c if (mg_c as u32) < 0x20 => {
                mg_out.push_str(&format!("\\u{:04x}", mg_c as u32));
            }
            mg_c => mg_out.push(mg_c),
        }
    }
    mg_out.push('"');
}
fn mgh_json_emit(st: &mut State, mg_j: &MgJson, mg_s: usize, mg_e: usize, mg_out: &mut String) -> Result<(), MgTrap> {
    mgh_tick(st, mg_s, mg_e)?;
    match mg_j {
        MgJson::Null => mg_out.push_str("null"),
        MgJson::Bool(mg_b) => mg_out.push_str(if *mg_b { "true" } else { "false" }),
        MgJson::Int(mg_v) => mg_out.push_str(&mg_v.to_string()),
        MgJson::Float(mg_v) => mg_out.push_str(&mgh_str_float(*mg_v)),
        MgJson::Str(mg_s2) => mgh_json_escape_into(mg_s2, mg_out),
        MgJson::List(mg_items) => {
            mg_out.push('[');
            for (mg_i, mg_item) in mg_items.iter().enumerate() {
                if mg_i > 0 {
                    mg_out.push(',');
                }
                mgh_json_emit(st, mg_item, mg_s, mg_e, mg_out)?;
            }
            mg_out.push(']');
        }
        MgJson::Map(mg_map) => {
            mg_out.push('{');
            for (mg_i, (mg_k, mg_v)) in mg_map.iter().enumerate() {
                if mg_i > 0 {
                    mg_out.push(',');
                }
                mgh_json_escape_into(mg_k, mg_out);
                mg_out.push(':');
                mgh_json_emit(st, mg_v, mg_s, mg_e, mg_out)?;
            }
            mg_out.push('}');
        }
    }
    Ok(())
}
fn mgh_json_render_go(mg_j: &MgJson, mg_depth: usize, mg_nodes: &mut usize, mg_out: &mut String) {
    if mg_depth > 512 || *mg_nodes > 10000 {
        mg_out.push('\u{2026}');
        return;
    }
    match mg_j {
        MgJson::Null => mg_out.push_str("null"),
        MgJson::Bool(mg_b) => mg_out.push_str(if *mg_b { "true" } else { "false" }),
        MgJson::Int(mg_v) => mg_out.push_str(&mg_v.to_string()),
        MgJson::Float(mg_v) => mg_out.push_str(&mgh_str_float(*mg_v)),
        MgJson::Str(mg_s) => mgh_json_escape_into(mg_s, mg_out),
        MgJson::List(mg_items) => {
            mg_out.push('[');
            for (mg_i, mg_item) in mg_items.iter().enumerate() {
                if mg_i > 0 {
                    mg_out.push(',');
                }
                *mg_nodes += 1;
                if mg_depth + 1 > 512 || *mg_nodes > 10000 {
                    mg_out.push('\u{2026}');
                } else {
                    mgh_json_render_go(mg_item, mg_depth + 1, mg_nodes, mg_out);
                }
            }
            mg_out.push(']');
        }
        MgJson::Map(mg_map) => {
            mg_out.push('{');
            for (mg_i, (mg_k, mg_v)) in mg_map.iter().enumerate() {
                if mg_i > 0 {
                    mg_out.push(',');
                }
                mgh_json_escape_into(mg_k, mg_out);
                mg_out.push(':');
                *mg_nodes += 1;
                if mg_depth + 1 > 512 || *mg_nodes > 10000 {
                    mg_out.push('\u{2026}');
                } else {
                    mgh_json_render_go(mg_v, mg_depth + 1, mg_nodes, mg_out);
                }
            }
            mg_out.push('}');
        }
    }
}
fn mgh_str_json(mg_v: &std::rc::Rc<MgJson>) -> String {
    let mut mg_nodes: usize = 1;
    let mut mg_out = String::new();
    mgh_json_render_go(mg_v, 0, &mut mg_nodes, &mut mg_out);
    mg_out
}
fn mgh_json_eq(mg_a: &MgJson, mg_b: &MgJson, mg_depth: usize, mg_s: usize, mg_e: usize) -> Result<bool, MgTrap> {
    if mg_depth > 512 {
        return Err(MgTrap::coded(__MG_E0607__, "values are nested too deeply to compare for equality", mg_s, mg_e, None));
    }
    match (mg_a, mg_b) {
        (MgJson::Null, MgJson::Null) => Ok(true),
        (MgJson::Bool(mg_x), MgJson::Bool(mg_y)) => Ok(mg_x == mg_y),
        (MgJson::Int(mg_x), MgJson::Int(mg_y)) => Ok(mg_x == mg_y),
        (MgJson::Float(mg_x), MgJson::Float(mg_y)) => Ok(mg_x == mg_y),
        (MgJson::Str(mg_x), MgJson::Str(mg_y)) => Ok(mg_x == mg_y),
        (MgJson::List(mg_x), MgJson::List(mg_y)) => {
            if mg_x.len() != mg_y.len() {
                return Ok(false);
            }
            for (mg_p, mg_q) in mg_x.iter().zip(mg_y.iter()) {
                if !mgh_json_eq(mg_p, mg_q, mg_depth + 1, mg_s, mg_e)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (MgJson::Map(mg_x), MgJson::Map(mg_y)) => {
            if mg_x.len() != mg_y.len() {
                return Ok(false);
            }
            for (mg_k, mg_v) in mg_x.iter() {
                match mg_y.get(mg_k) {
                    Some(mg_o) if mgh_json_eq(mg_v, mg_o, mg_depth + 1, mg_s, mg_e)? => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}
enum MgJsonFail {
    Msg(String),
    Trap(MgTrap),
}
struct MgJsonParser<'a> {
    st: &'a mut State,
    bytes: &'a [u8],
    pos: usize,
    nodes: usize,
    start: usize,
    end: usize,
}
impl<'a> MgJsonParser<'a> {
    fn err(&self, mg_detail: &str) -> MgJsonFail {
        MgJsonFail::Msg(format!("json: {} at offset {}", mg_detail, self.pos))
    }
    fn tick_node(&mut self) -> Result<(), MgJsonFail> {
        self.nodes += 1;
        if self.nodes > 100000 {
            return Err(self.err("too many values"));
        }
        mgh_tick(self.st, self.start, self.end).map_err(MgJsonFail::Trap)
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }
    fn parse_value(&mut self, mg_depth: usize) -> Result<std::rc::Rc<MgJson>, MgJsonFail> {
        self.tick_node()?;
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(mg_depth),
            Some(b'[') => self.parse_array(mg_depth),
            Some(b'"') => Ok(std::rc::Rc::new(MgJson::Str(self.parse_string()?))),
            Some(b't') => self.parse_literal("true", MgJson::Bool(true)),
            Some(b'f') => self.parse_literal("false", MgJson::Bool(false)),
            Some(b'n') => self.parse_literal("null", MgJson::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(self.err("expected value")),
        }
    }
    fn parse_literal(&mut self, mg_word: &str, mg_value: MgJson) -> Result<std::rc::Rc<MgJson>, MgJsonFail> {
        if self.bytes[self.pos..].starts_with(mg_word.as_bytes()) {
            self.pos += mg_word.len();
            Ok(std::rc::Rc::new(mg_value))
        } else {
            Err(self.err("invalid literal"))
        }
    }
    fn parse_array(&mut self, mg_depth: usize) -> Result<std::rc::Rc<MgJson>, MgJsonFail> {
        if mg_depth >= 512 {
            return Err(self.err("nesting too deep"));
        }
        self.pos += 1;
        let mut mg_items: Vec<std::rc::Rc<MgJson>> = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(std::rc::Rc::new(MgJson::List(mg_items)));
        }
        loop {
            mg_items.push(self.parse_value(mg_depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(std::rc::Rc::new(MgJson::List(mg_items)));
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }
    fn parse_object(&mut self, mg_depth: usize) -> Result<std::rc::Rc<MgJson>, MgJsonFail> {
        if mg_depth >= 512 {
            return Err(self.err("nesting too deep"));
        }
        self.pos += 1;
        let mut mg_map: std::collections::BTreeMap<String, std::rc::Rc<MgJson>> =
            std::collections::BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(std::rc::Rc::new(MgJson::Map(mg_map)));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected object key"));
            }
            let mg_key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':'"));
            }
            self.pos += 1;
            let mg_value = self.parse_value(mg_depth + 1)?;
            mg_map.insert(mg_key, mg_value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(std::rc::Rc::new(MgJson::Map(mg_map)));
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }
    fn parse_string(&mut self) -> Result<String, MgJsonFail> {
        self.pos += 1;
        let mut mg_out: Vec<u8> = Vec::new();
        loop {
            let Some(mg_b) = self.peek() else {
                return Err(self.err("unterminated string"));
            };
            match mg_b {
                b'"' => {
                    self.pos += 1;
                    break;
                }
                b'\\' => {
                    self.pos += 1;
                    let mg_esc = match self.peek() {
                        Some(mg_x) => mg_x,
                        None => return Err(self.err("unterminated escape")),
                    };
                    self.pos += 1;
                    match mg_esc {
                        b'"' => mg_out.push(b'"'),
                        b'\\' => mg_out.push(b'\\'),
                        b'/' => mg_out.push(b'/'),
                        b'b' => mg_out.push(0x08),
                        b'f' => mg_out.push(0x0c),
                        b'n' => mg_out.push(b'\n'),
                        b'r' => mg_out.push(b'\r'),
                        b't' => mg_out.push(b'\t'),
                        b'u' => {
                            let mg_cp = self.parse_hex4()?;
                            let mg_ch = if (0xD800..0xDC00).contains(&mg_cp) {
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let mg_lo = self.parse_hex4()?;
                                    if !(0xDC00..0xE000).contains(&mg_lo) {
                                        return Err(self.err("invalid surrogate pair"));
                                    }
                                    let mg_c = 0x10000 + ((mg_cp - 0xD800) << 10) + (mg_lo - 0xDC00);
                                    match char::from_u32(mg_c) {
                                        Some(mg_x) => mg_x,
                                        None => return Err(self.err("invalid unicode escape")),
                                    }
                                } else {
                                    return Err(self.err("unpaired surrogate"));
                                }
                            } else if (0xDC00..0xE000).contains(&mg_cp) {
                                return Err(self.err("unpaired surrogate"));
                            } else {
                                match char::from_u32(mg_cp) {
                                    Some(mg_x) => mg_x,
                                    None => return Err(self.err("invalid unicode escape")),
                                }
                            };
                            let mut mg_buf = [0u8; 4];
                            mg_out.extend_from_slice(mg_ch.encode_utf8(&mut mg_buf).as_bytes());
                        }
                        _ => return Err(self.err("invalid escape")),
                    }
                }
                0x00..=0x1F => return Err(self.err("unescaped control character in string")),
                _ => {
                    mg_out.push(mg_b);
                    self.pos += 1;
                }
            }
        }
        match String::from_utf8(mg_out) {
            Ok(mg_s) => Ok(mg_s),
            Err(_) => Err(self.err("invalid utf-8 in string")),
        }
    }
    fn parse_hex4(&mut self) -> Result<u32, MgJsonFail> {
        let mut mg_value: u32 = 0;
        for _ in 0..4 {
            let Some(mg_b) = self.peek() else {
                return Err(self.err("unterminated unicode escape"));
            };
            let mg_digit = match mg_b {
                b'0'..=b'9' => u32::from(mg_b - b'0'),
                b'a'..=b'f' => u32::from(mg_b - b'a') + 10,
                b'A'..=b'F' => u32::from(mg_b - b'A') + 10,
                _ => return Err(self.err("invalid unicode escape")),
            };
            mg_value = mg_value * 16 + mg_digit;
            self.pos += 1;
        }
        Ok(mg_value)
    }
    fn parse_number(&mut self) -> Result<std::rc::Rc<MgJson>, MgJsonFail> {
        let mg_start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("invalid number"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number")),
        }
        let mut mg_is_float = false;
        if self.peek() == Some(b'.') {
            mg_is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            mg_is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let mg_lexeme = match std::str::from_utf8(&self.bytes[mg_start..self.pos]) {
            Ok(mg_x) => mg_x,
            Err(_) => return Err(self.err("invalid number")),
        };
        if !mg_is_float {
            if let Ok(mg_v) = mg_lexeme.parse::<i64>() {
                return Ok(std::rc::Rc::new(MgJson::Int(mg_v)));
            }
        }
        match mg_lexeme.parse::<f64>() {
            Ok(mg_v) if mg_v.is_finite() => Ok(std::rc::Rc::new(MgJson::Float(mg_v))),
            _ => Err(self.err("number out of range")),
        }
    }
}
fn mgh_json_parse(
    st: &mut State,
    mg_text: &str,
    mg_s: usize,
    mg_e: usize,
) -> Result<Result<std::rc::Rc<MgJson>, String>, MgTrap> {
    let mut mg_p = MgJsonParser {
        st,
        bytes: mg_text.as_bytes(),
        pos: 0,
        nodes: 0,
        start: mg_s,
        end: mg_e,
    };
    let mg_result = mg_p.parse_value(0);
    let mg_value = match mg_result {
        Ok(mg_v) => mg_v,
        Err(MgJsonFail::Msg(mg_m)) => return Ok(Err(mg_m)),
        Err(MgJsonFail::Trap(mg_t)) => return Err(mg_t),
    };
    mg_p.skip_ws();
    if mg_p.pos != mg_p.bytes.len() {
        match mg_p.err("trailing characters") {
            MgJsonFail::Msg(mg_m) => return Ok(Err(mg_m)),
            MgJsonFail::Trap(mg_t) => return Err(mg_t),
        }
    }
    Ok(Ok(mg_value))
}
fn mgh_key_render(k: &MgKey) -> String {
    match k {
        MgKey::B(b) => b.to_string(),
        MgKey::I(v) => v.to_string(),
        MgKey::S(s) => format!("\"{s}\""),
        MgKey::F(v) => mgh_str_float(f64::from_bits(*v)),
    }
}
fn mgh_tick(st: &mut State, start: usize, end: usize) -> R<()> {
    st.steps += 1;
    if st.steps > st.max_steps {
        return Err(MgTrap::coded(__MG_E0701__, format!("step budget exceeded ({} steps)", st.max_steps), start, end, Some("Run with a higher `--max-steps`, or restructure the loop so total work is bounded.".to_string())));
    }
    Ok(())
}
fn mgh_overflow(start: usize, end: usize) -> MgTrap {
    MgTrap::coded(__MG_E0601__, "integer overflow", start, end, Some("Magilingua never wraps silently; restructure the computation or use Float.".to_string()))
}
fn mgh_add(st: &mut State, a: i64, b: i64, start: usize, end: usize) -> R<i64> {
    mgh_tick(st, start, end)?;
    a.checked_add(b).ok_or_else(|| mgh_overflow(start, end))
}
fn mgh_sub(st: &mut State, a: i64, b: i64, start: usize, end: usize) -> R<i64> {
    mgh_tick(st, start, end)?;
    a.checked_sub(b).ok_or_else(|| mgh_overflow(start, end))
}
fn mgh_mul(st: &mut State, a: i64, b: i64, start: usize, end: usize) -> R<i64> {
    mgh_tick(st, start, end)?;
    a.checked_mul(b).ok_or_else(|| mgh_overflow(start, end))
}
fn mgh_div(st: &mut State, a: i64, b: i64, start: usize, end: usize) -> R<i64> {
    mgh_tick(st, start, end)?;
    if b == 0 {
        return Err(MgTrap::coded(__MG_E0602__, "division by zero", start, end, None));
    }
    a.checked_div(b).ok_or_else(|| mgh_overflow(start, end))
}
fn mgh_rem(st: &mut State, a: i64, b: i64, start: usize, end: usize) -> R<i64> {
    mgh_tick(st, start, end)?;
    if b == 0 {
        return Err(MgTrap::coded(__MG_E0602__, "division by zero", start, end, None));
    }
    a.checked_rem(b).ok_or_else(|| mgh_overflow(start, end))
}
fn mgh_neg(st: &mut State, a: i64, start: usize, end: usize) -> R<i64> {
    mgh_tick(st, start, end)?;
    a.checked_neg().ok_or_else(|| mgh_overflow(start, end))
}
fn mgh_enter(st: &mut State, start: usize, end: usize) -> R<()> {
    if st.depth >= st.max_depth {
        return Err(MgTrap::coded(__MG_E0702__, format!("maximum call depth ({}) exceeded", st.max_depth), start, end, None));
    }
    st.depth += 1;
    Ok(())
}
fn mgh_charge(st: &mut State, bytes: u64, start: usize, end: usize) -> R<()> {
    st.alloc_bytes = st.alloc_bytes.saturating_add(bytes);
    if st.alloc_bytes > st.max_alloc_bytes {
        return Err(MgTrap::coded(__MG_E0704__, format!("allocation budget exceeded ({} bytes charged, limit {})", st.alloc_bytes, st.max_alloc_bytes), start, end, Some("Raise --max-memory or reduce string/container allocation.".to_string())));
    }
    Ok(())
}
fn mgh_gate_io(st: &mut State, start: usize, end: usize) -> R<()> {
    if !st.allow_io {
        return Err(MgTrap::coded(__MG_E0401__, "effect `io` is denied by the run policy", start, end, Some("Re-run with `--allow io` only if this program should be trusted with it.".to_string())));
    }
    Ok(())
}
fn mgh_gate_time(st: &mut State, start: usize, end: usize) -> R<()> {
    if !st.allow_time {
        return Err(MgTrap::coded(__MG_E0401__, "effect `time` is denied by the run policy", start, end, Some("Re-run with `--allow time` only if this program should be trusted with it.".to_string())));
    }
    Ok(())
}
fn mgh_gate_rand(st: &mut State, start: usize, end: usize) -> R<()> {
    if !st.allow_rand {
        return Err(MgTrap::coded(__MG_E0401__, "effect `rand` is denied by the run policy", start, end, Some("Re-run with `--allow rand` only if this program should be trusted with it.".to_string())));
    }
    Ok(())
}
fn mgh_next_rand(st: &mut State) -> u64 {
    let mut x = st.rng_state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    st.rng_state = x;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}
fn mgh_gate_fs(st: &mut State, start: usize, end: usize) -> R<()> {
    if !st.allow_fs {
        return Err(MgTrap::coded(__MG_E0401__, "effect `fs` is denied by the run policy", start, end, Some("Re-run with `--allow fs` only if this program should be trusted with it.".to_string())));
    }
    Ok(())
}
enum MgFsErr { Escape(MgTrap), Io(std::io::Error) }
#[cfg(target_os = "linux")]
const MG_O_NOFOLLOW: i32 = 0o0400000;
fn mgh_lexical_normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")).join(path)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => { normalized.pop(); }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}
#[cfg(target_os = "linux")]
fn mgh_is_loop_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(40)
}
fn mgh_escape_trap(root: &std::path::Path, raw: &str, start: usize, end: usize) -> MgTrap {
    MgTrap::coded(__MG_E0703__, format!("path `{raw}` escapes the filesystem root"), start, end, Some(format!("All filesystem access is confined to {}.", root.display())))
}
fn mgh_open_under_root(root: &std::path::Path, raw: &str, start: usize, end: usize, write: bool) -> Result<std::fs::File, MgFsErr> {
    #[cfg(target_os = "linux")]
    {
        mgh_open_under_root_linux(root, raw, start, end, write)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let resolved = mgh_resolve_fs_path(root, raw, start, end).map_err(MgFsErr::Escape)?;
        if write {
            if let Some(parent) = resolved.parent() {
                std::fs::create_dir_all(parent).map_err(MgFsErr::Io)?;
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        if write {
            opts.write(true).create(true).truncate(true);
        } else {
            opts.read(true);
        }
        opts.open(&resolved).map_err(MgFsErr::Io)
    }
}
#[cfg(target_os = "linux")]
fn mgh_open_under_root_linux(root: &std::path::Path, raw: &str, start: usize, end: usize, write: bool) -> Result<std::fs::File, MgFsErr> {
    use std::ffi::OsString;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let root_lexical = mgh_lexical_normalize(root);
    let candidate = std::path::Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root_lexical.join(candidate)
    };
    let normalized = mgh_lexical_normalize(&joined);
    let relative = match normalized.strip_prefix(&root_lexical) {
        Ok(r) => r.to_path_buf(),
        Err(_) => return Err(MgFsErr::Escape(mgh_escape_trap(root, raw, start, end))),
    };
    let parts: Vec<OsString> = relative.components().map(|c| c.as_os_str().to_os_string()).collect();
    if parts.is_empty() {
        return Err(MgFsErr::Io(io::Error::from_raw_os_error(21)));
    }
    let root_canonical = root.canonicalize().map_err(MgFsErr::Io)?;
    let mut dir = std::fs::File::open(&root_canonical).map_err(MgFsErr::Io)?;
    if !dir.metadata().map(|m| m.is_dir()).unwrap_or(false) {
        return Err(MgFsErr::Io(io::Error::from_raw_os_error(20)));
    }
    let anchored = |dir_fd: i32, part: &std::ffi::OsStr| {
        let mut p = std::path::PathBuf::from(format!("/proc/self/fd/{dir_fd}"));
        p.push(part);
        p
    };
    for (index, part) in parts.iter().enumerate() {
        let is_last = index + 1 == parts.len();
        let path = anchored(dir.as_raw_fd(), part);
        if is_last {
            let mut opts = std::fs::OpenOptions::new();
            if write {
                opts.write(true).create(true).truncate(true);
            } else {
                opts.read(true);
            }
            opts.custom_flags(MG_O_NOFOLLOW);
            return opts.open(&path).map_err(|e| {
                if mgh_is_loop_error(&e) {
                    MgFsErr::Escape(mgh_escape_trap(root, raw, start, end))
                } else {
                    MgFsErr::Io(e)
                }
            });
        }
        let mut dir_opts = std::fs::OpenOptions::new();
        dir_opts.read(true).custom_flags(MG_O_NOFOLLOW);
        match dir_opts.open(&path) {
            Ok(opened) => {
                if !opened.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                    return Err(MgFsErr::Io(io::Error::from_raw_os_error(20)));
                }
                dir = opened;
            }
            Err(e) if mgh_is_loop_error(&e) => {
                return Err(MgFsErr::Escape(mgh_escape_trap(root, raw, start, end)));
            }
            Err(e) if write && e.kind() == io::ErrorKind::NotFound => {
                match std::fs::create_dir(&path) {
                    Ok(()) => match dir_opts.open(&path) {
                        Ok(opened) => dir = opened,
                        Err(e2) if mgh_is_loop_error(&e2) => {
                            return Err(MgFsErr::Escape(mgh_escape_trap(root, raw, start, end)));
                        }
                        Err(e2) => return Err(MgFsErr::Io(e2)),
                    },
                    Err(create_err) => match dir_opts.open(&path) {
                        Ok(opened) => {
                            if !opened.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                                return Err(MgFsErr::Io(io::Error::from_raw_os_error(20)));
                            }
                            dir = opened;
                        }
                        Err(e2) if mgh_is_loop_error(&e2) => {
                            return Err(MgFsErr::Escape(mgh_escape_trap(root, raw, start, end)));
                        }
                        Err(_) => return Err(MgFsErr::Io(create_err)),
                    },
                }
            }
            Err(e) => return Err(MgFsErr::Io(e)),
        }
    }
    unreachable!("parts is non-empty, so the loop always returns")
}
#[cfg(not(target_os = "linux"))]
fn mgh_resolve_fs_path(root: &std::path::Path, raw: &str, start: usize, end: usize) -> Result<std::path::PathBuf, MgTrap> {
    let candidate = std::path::Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let normalized = mgh_lexical_normalize(&joined);
    let root_canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let (check_against, resolved) = if normalized.exists() {
        (normalized.canonicalize().unwrap_or_else(|_| normalized.clone()), true)
    } else {
        match normalized.parent() {
            Some(parent) if parent.exists() => (
                parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf()),
                true,
            ),
            _ => (normalized.clone(), false),
        }
    };
    let under_root = if resolved {
        check_against.starts_with(&root_canonical)
    } else {
        check_against.starts_with(&root_canonical) || normalized.starts_with(root)
    };
    if !under_root {
        return Err(mgh_escape_trap(root, raw, start, end));
    }
    Ok(normalized)
}
fn mgh_read_file(st: &mut State, path: &str, start: usize, end: usize) -> R<Result<String, String>> {
    use std::io::Read as _;
    let root = std::path::PathBuf::from(&st.fs_root);
    match mgh_open_under_root(&root, path, start, end, false) {
        Ok(mut f) => {
            let mut out = String::new();
            match f.read_to_string(&mut out) {
                Ok(_) => {
                    mgh_charge(st, 16 + (16 + out.len() as u64), start, end)?;
                    Ok(Ok(out))
                }
                Err(ioe) => {
                    let m = format!("{ioe}");
                    mgh_charge(st, 16 + (16 + m.len() as u64), start, end)?;
                    Ok(Err(m))
                }
            }
        }
        Err(MgFsErr::Escape(t)) => Err(t),
        Err(MgFsErr::Io(ioe)) => {
            let m = format!("{ioe}");
            mgh_charge(st, 16 + (16 + m.len() as u64), start, end)?;
            Ok(Err(m))
        }
    }
}
fn mgh_write_file(st: &mut State, path: &str, contents: &str, start: usize, end: usize) -> R<Result<(), String>> {
    use std::io::Write as _;
    let root = std::path::PathBuf::from(&st.fs_root);
    match mgh_open_under_root(&root, path, start, end, true) {
        Ok(mut f) => match f.write_all(contents.as_bytes()) {
            Ok(_) => {
                mgh_charge(st, 16 + 16, start, end)?;
                Ok(Ok(()))
            }
            Err(ioe) => {
                let m = format!("{ioe}");
                mgh_charge(st, 16 + (16 + m.len() as u64), start, end)?;
                Ok(Err(m))
            }
        },
        Err(MgFsErr::Escape(t)) => Err(t),
        Err(MgFsErr::Io(ioe)) => {
            let m = format!("{ioe}");
            mgh_charge(st, 16 + (16 + m.len() as u64), start, end)?;
            Ok(Err(m))
        }
    }
}
fn mgh_write(st: &mut State, s: &str) -> R<()> {
    let _ = writeln!(st.out, "{}", s);
    Ok(())
}
fn mgh_fadd(st: &mut State, a: f64, b: f64, start: usize, end: usize) -> R<f64> {
    mgh_tick(st, start, end)?;
    Ok(a + b)
}
fn mgh_fsub(st: &mut State, a: f64, b: f64, start: usize, end: usize) -> R<f64> {
    mgh_tick(st, start, end)?;
    Ok(a - b)
}
fn mgh_fmul(st: &mut State, a: f64, b: f64, start: usize, end: usize) -> R<f64> {
    mgh_tick(st, start, end)?;
    Ok(a * b)
}
fn mgh_fdiv(st: &mut State, a: f64, b: f64, start: usize, end: usize) -> R<f64> {
    mgh_tick(st, start, end)?;
    Ok(a / b)
}
// kind: 0=Lt 1=Le 2=Gt 3=Ge. NaN operands trap E0611 exactly
// like the tree walker's compare_values None path.
fn mgh_ford_cmp(a: f64, b: f64, kind: u8, start: usize, end: usize) -> R<bool> {
    use std::cmp::Ordering;
    match a.partial_cmp(&b) {
        None => Err(MgTrap::coded(__MG_E0611__, "cannot order `Float` and `Float`", start, end, None)),
        Some(Ordering::Less) => Ok(kind == 0 || kind == 1),
        Some(Ordering::Equal) => Ok(kind == 1 || kind == 3),
        Some(Ordering::Greater) => Ok(kind == 2 || kind == 3),
    }
}
fn mgh_str_float(v: f64) -> String {
    if !v.is_finite() {
        return "0.0".to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        let rendered = format!("{v}");
        if rendered.contains('.') || rendered.contains('e') || rendered.contains('E') {
            rendered
        } else {
            format!("{rendered}.0")
        }
    }
}
fn mgh_to_int(a: f64, start: usize, end: usize) -> R<i64> {
    if a.is_finite() && a >= i64::MIN as f64 && a <= i64::MAX as f64 {
        Ok(a as i64)
    } else {
        Err(MgTrap::coded(__MG_E0601__, format!("float {a} is outside the Int range"), start, end, None))
    }
}
fn mgh_str_list_int(v: &std::rc::Rc<std::cell::RefCell<Vec<i64>>>) -> String {
    format!("[{}]", v.borrow().iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", "))
}
fn mgh_str_list_bool(v: &std::rc::Rc<std::cell::RefCell<Vec<bool>>>) -> String {
    format!("[{}]", v.borrow().iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", "))
}
fn mgh_str_list_str(v: &std::rc::Rc<std::cell::RefCell<Vec<String>>>) -> String {
    format!("[{}]", v.borrow().iter().map(|e| format!("\"{e}\"")).collect::<Vec<_>>().join(", "))
}
fn mgh_str_list_float(v: &std::rc::Rc<std::cell::RefCell<Vec<f64>>>) -> String {
    format!("[{}]", v.borrow().iter().map(|e| mgh_str_float(*e)).collect::<Vec<_>>().join(", "))
}
fn mgh_str_option_int(v: &Option<i64>) -> String {
    match v { Some(e) => format!("Option.Some({e})"), None => "Option.None".to_string() }
}
fn mgh_str_option_bool(v: &Option<bool>) -> String {
    match v { Some(e) => format!("Option.Some({e})"), None => "Option.None".to_string() }
}
fn mgh_str_option_str(v: &Option<String>) -> String {
    match v { Some(e) => format!("Option.Some(\"{e}\")"), None => "Option.None".to_string() }
}
fn mgh_str_option_float(v: &Option<f64>) -> String {
    match v { Some(e) => format!("Option.Some({})", mgh_str_float(*e)), None => "Option.None".to_string() }
}
fn mgh_key_as_int(k: &MgKey) -> i64 {
    match k { MgKey::I(v) => *v, _ => unreachable!("homogeneous map keys") }
}
fn mgh_key_as_bool(k: &MgKey) -> bool {
    match k { MgKey::B(v) => *v, _ => unreachable!("homogeneous map keys") }
}
fn mgh_key_as_float(k: &MgKey) -> f64 {
    match k { MgKey::F(v) => f64::from_bits(*v), _ => unreachable!("homogeneous map keys") }
}
fn mgh_key_as_str(k: &MgKey) -> String {
    match k { MgKey::S(v) => v.clone(), _ => unreachable!("homogeneous map keys") }
}
fn mgh_str_int(v: i64) -> String { v.to_string() }
fn mgh_str_bool(v: bool) -> String { v.to_string() }
fn mgh_escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{1f}' => out.push_str("\\x1f"),
            other => out.push(other),
        }
    }
    out
}
fn mgh_emit_trap(t: &MgTrap) {
    eprintln!("MAGILINGUA_TRAP\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}", t.code, mgh_escape_field(&t.message), t.start, t.end, mgh_escape_field(t.help.as_deref().unwrap_or("")));
}
"#;

/// The twelve `mgh_str_map_<k><v>` display helpers (bodies vary
/// only by value rendering; keys render via `mgh_key_render`).
/// Empty maps render `[]`, matching the tree walker's render.
fn map_helpers_text() -> String {
    let mut out = String::new();
    let ktypes = ["int", "bool", "str", "float"];
    let vtypes: [(&str, &str, &str); 4] = [
        ("int", "i64", "val"),
        ("bool", "bool", "val"),
        ("str", "String", r#"format!("\"{val}\"")"#),
        ("float", "f64", "mgh_str_float(*val)"),
    ];
    for kt in ktypes {
        for (vt, vty, render) in &vtypes {
            let template = r#"fn mgh_str_map_@KT@@VT@(v: &std::rc::Rc<std::cell::RefCell<std::collections::BTreeMap<MgKey, @VTY@>>>) -> String {
    let b = v.borrow();
    if b.is_empty() { return "[]".to_string(); }
    format!("[{}]", b.iter().map(|(k, val)| format!("{}: {}", mgh_key_render(k), @RENDER@)).collect::<Vec<_>>().join(", "))
}
"#;
            out.push_str(
                &template
                    .replace("@KT@", kt)
                    .replace("@VTY@", vty)
                    .replace("@VT@", vt)
                    .replace("@RENDER@", render),
            );
        }
    }
    out
}

impl<'a> Gen<'a> {
    /// Register a record shape for struct emission (idempotent;
    /// hash-collision with a different shape is a hard error).
    fn register(&self, sty: &STy) -> Result<(), Trap> {
        // Every emitted shape references its field types'
        // dispatch enums: register `fn` sigs here so alias-
        // only shapes (never constructed or displayed) still
        // emit their `MgFn_<sig>` types.
        self.register_fn_sigs(sty);
        let STy::Record(fields) = sty else {
            return Ok(());
        };
        let name = record_name(fields);
        {
            let mut shapes = self.shapes.borrow_mut();
            match shapes.get(&name) {
                Some(existing) if existing == fields => {}
                Some(_) => {
                    return Err(e0705(
                        "native backend: record shape name collision".to_string(),
                        Span::point(0),
                    ));
                }
                None => {
                    shapes.insert(name, fields.clone());
                }
            }
        }
        // Nested record shapes need their own struct decls.
        for (_, fty) in fields {
            self.register(fty)?;
        }
        Ok(())
    }

    /// Display helper name for a type, registering an
    /// on-demand helper for List/Option of non-scalar
    /// elements (scalar-element helpers live in the prelude).
    fn str_helper_for(&self, ty: &STy) -> Option<String> {
        // Every container type displays through the budgeted
        // iterative walker via a per-type wrapper
        // (`mgh_dispw_*`, emitted in `walker_text`): the
        // legacy helpers carry no render budgets, so tree
        // elision (depth 512 / 10,000 nodes / ancestor
        // cycles) would diverge on wide or deep values.
        // Registering the type as a display root here seeds
        // the walker universe; wrappers are emitted after
        // generation from the registry snapshot. Scalars keep
        // their inline/prelude renderings (a single node can
        // never elide).
        if matches!(
            ty,
            STy::List(_)
                | STy::Map(_, _)
                | STy::Record(_)
                | STy::Enum(_)
                | STy::Json
                | STy::Option(_)
                | STy::Result(_, _)
                | STy::Fn { .. }
        ) {
            self.display_roots.borrow_mut().insert(ty.clone());
            return Some(format!("mgh_dispw_{}", helper_tag(ty)));
        }
        fn stag(t: &STy) -> Option<&'static str> {
            match t {
                STy::Int => Some("int"),
                STy::Bool => Some("bool"),
                STy::Str => Some("str"),
                STy::Float => Some("float"),
                _ => None,
            }
        }
        match ty {
            STy::List(elem) => match stag(elem) {
                Some(s) => Some(format!("mgh_str_list_{s}")),
                None => Some(self.need_display_helper(ty)),
            },
            STy::Option(inner) => match stag(inner) {
                Some(s) => Some(format!("mgh_str_option_{s}")),
                None => Some(self.need_display_helper(ty)),
            },
            STy::Map(k, v) => match stag(v) {
                Some(vt) => stag(k).map(|kt| format!("mgh_str_map_{kt}{vt}")),
                None => Some(self.need_display_helper(ty)),
            },
            STy::Record(fields) => Some(format!("mgh_str_record_{}", record_name(fields))),
            STy::Enum(name) => Some(format!("mgh_str_enum_{}", rust_ident(name))),
            STy::Result(ok, err) => {
                let rtag = |t: &STy| match t {
                    STy::Int => Some("int"),
                    STy::Bool => Some("bool"),
                    STy::Str => Some("str"),
                    STy::Float => Some("float"),
                    STy::Never => Some("never"),
                    _ => None,
                };
                match (rtag(ok), rtag(err)) {
                    (Some(ot), Some(et)) => Some(format!("mgh_str_result_{ot}{et}")),
                    _ => Some(self.need_display_helper(ty)),
                }
            }
            _ => None,
        }
    }

    fn need_display_helper(&self, ty: &STy) -> String {
        let name = format!("mgh_str_{}", helper_tag(ty));
        // Only List/Option of non-scalar elements and Map of
        // non-scalar values need on-demand helpers; scalar
        // ones use the prelude helpers (same names), and
        // other types' helpers live elsewhere.
        let scalar_or_never =
            |t: &STy| matches!(t, STy::Int | STy::Bool | STy::Str | STy::Float | STy::Never);
        let on_demand = match ty {
            STy::List(e) | STy::Option(e) => {
                !matches!(**e, STy::Int | STy::Bool | STy::Str | STy::Float)
            }
            STy::Map(_, v) => !matches!(**v, STy::Int | STy::Bool | STy::Str | STy::Float),
            STy::Result(o, e) => !(scalar_or_never(o) && scalar_or_never(e)),
            _ => false,
        };
        if !on_demand {
            return name;
        }
        self.display_helpers
            .borrow_mut()
            .insert(name.clone(), ty.clone());
        // Register nested component helpers too.
        match ty {
            STy::List(e) | STy::Option(e) => {
                self.need_display_helper(e);
            }
            STy::Map(_, v) => {
                self.need_display_helper(v);
            }
            STy::Result(o, e) => {
                self.need_display_helper(o);
                self.need_display_helper(e);
            }
            _ => {}
        }
        name
    }

    /// Render expression for a value reference `place` of
    /// type `ty` (display semantics, mirroring the prelude
    /// scalar helpers).
    fn display_render(&self, ty: &STy, place: &str) -> String {
        match ty {
            STy::Str => {
                let mut s = String::from("format!(");
                s.push('"');
                s.push('\\');
                s.push('"');
                s.push_str("{}");
                s.push('\\');
                s.push('"');
                s.push('"');
                s.push_str(", ");
                s.push_str(place);
                s.push(')');
                s
            }
            STy::Float => format!("mgh_str_float(*{place})"),
            STy::Int | STy::Bool => format!("{place}.to_string()"),
            STy::Nil | STy::Never => "\"nil\".to_string()".to_string(),
            _ => {
                let helper = self.str_helper_for(ty).expect("displayable type");
                format!("{helper}({place})")
            }
        }
    }

    fn helpers_text(&self) -> String {
        let snapshot: Vec<(String, STy)> = self
            .display_helpers
            .borrow()
            .iter()
            .map(|(n, t)| (n.clone(), t.clone()))
            .collect();
        let adaptors = self.walker_adaptors();
        let mut out = String::new();
        for (name, ty) in &snapshot {
            if adaptors.contains(ty) {
                out.push_str(&format!(
                    "fn {name}(v: &{}) -> String {{\n    mgh_disp_walk({})\n}}\n",
                    ty.rust(),
                    self.node_expr(ty, "v")
                ));
                continue;
            }
            match ty {
                STy::List(elem) => {
                    let render = self.display_render(elem, "e");
                    out.push_str(&format!("fn {name}(v: &{}) -> String {{\n", ty.rust()));
                    out.push_str("    format!(\"[%s]\", v.borrow().iter().map(|e| ");
                    out.push_str(&render);
                    out.push_str(").collect::<Vec<_>>().join(\", \"))\n}\n");
                }
                STy::Map(_, v) => {
                    let render = self.display_render(v, "mg_v");
                    out.push_str(&format!("fn {name}(v: &{}) -> String {{\n", ty.rust()));
                    out.push_str("    let mg_b = v.borrow();\n");
                    out.push_str("    if mg_b.is_empty() { return \"[]\".to_string(); }\n");
                    out.push_str("    format!(\"[%s]\", mg_b.iter().map(|(mg_k, mg_v)| format!(\"{}: {}\", mgh_key_render(mg_k), ");
                    out.push_str(&render);
                    out.push_str(")).collect::<Vec<_>>().join(\", \"))\n}\n");
                }
                STy::Result(ok, err) => {
                    let orender = self.display_render(ok, "x");
                    let erender = self.display_render(err, "e");
                    out.push_str(&format!("fn {name}(v: &{}) -> String {{\n", ty.rust()));
                    out.push_str("    match v { Ok(x) => format!(\"Result.Ok({})\", ");
                    out.push_str(&orender);
                    out.push_str("), Err(e) => format!(\"Result.Err({})\", ");
                    out.push_str(&erender);
                    out.push_str(") }\n}\n");
                }
                STy::Option(inner) => {
                    let render = self.display_render(inner, "x");
                    out.push_str(&format!("fn {name}(v: &{}) -> String {{\n", ty.rust()));
                    out.push_str("    match v { Some(x) => format!(\"Option.Some({})\", ");
                    out.push_str(&render);
                    out.push_str("), None => \"Option.None\".to_string() }\n}\n");
                }
                _ => unreachable!("only List/Option/Map/Result registered"),
            }
        }
        out.replace("%s", "{}")
    }

    /// Register a recursive charged-size function for a
    /// container type (and, transitively, its components).
    /// Mirrors the tree walker's `charged_size`: containers
    /// count once per top-level charge by `Rc` identity
    /// (the `mg_seen` set threaded through the recursion).
    fn need_size(&self, ty: &STy) {
        // Insert-before-descend with a newly-inserted check:
        // recursive enum payloads revisit their own type, and
        // the descent must stop there (the size function is
        // already registered for the cycle member). Scalars
        // never register (their charges are inline).
        if matches!(
            ty,
            STy::Int | STy::Float | STy::Bool | STy::Nil | STy::Never | STy::Str
        ) {
            return;
        }
        let fresh = self
            .size_helpers
            .borrow_mut()
            .insert(size_fn_name(ty), ty.clone())
            .is_none();
        if !fresh {
            return;
        }
        match ty {
            STy::List(e) | STy::Option(e) => {
                self.need_size(e);
            }
            STy::Map(k, v) => {
                self.need_size(k);
                self.need_size(v);
            }
            STy::Record(fields) => {
                for (_, fty) in fields {
                    self.need_size(fty);
                }
            }
            STy::Enum(name) => {
                if let Some(variants) = self.enums.get(name) {
                    for (_, payload) in variants {
                        for pty in payload {
                            self.need_size(pty);
                        }
                    }
                }
            }
            STy::Result(ok, err) => {
                self.need_size(ok);
                self.need_size(err);
            }
            STy::Fn { params, ret, .. } => {
                for param in params {
                    self.need_size(param);
                }
                self.need_size(ret);
            }
            _ => {}
        }
    }

    /// Immediate component types of `ty` in the STy graph
    /// (Enum names expand to their payload types).
    fn sty_children(&self, ty: &STy) -> Vec<STy> {
        match ty {
            STy::List(e) | STy::Option(e) => vec![(**e).clone()],
            STy::Map(k, v) => vec![(**k).clone(), (**v).clone()],
            STy::Record(fields) => fields.iter().map(|(_, t)| t.clone()).collect(),
            STy::Result(o, e) => vec![(**o).clone(), (**e).clone()],
            STy::Fn { params, ret, .. } => {
                let mut children: Vec<STy> = params.clone();
                children.push((**ret).clone());
                children
            }
            STy::Enum(name) => self
                .enums
                .get(name)
                .map(|vs| vs.iter().flat_map(|(_, p)| p.iter().cloned()).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Compute (adaptor types, walker node universe). Adaptors
    /// are every type that can reach a payload cycle; the node
    /// universe is every container-ish type reachable from an
    /// adaptor or a display root. Adaptors are empty when the
    /// program has no recursive enum type (the universe can
    /// still be non-empty for display). Cycle seeds are enum
    /// payloads only: cycles exist only through enum payload
    /// edges (a record shape alone is a finite structural
    /// tree), payload traversal reaches every cycle member —
    /// and depending only on the immutable enum registry
    /// keeps the cached adaptor set valid no matter when
    /// during generation it is first computed (record shapes
    /// and display roots register lazily during generation,
    /// so the node universe is recomputed, never cached).
    fn compute_walker_sets(&self) -> (BTreeSet<STy>, BTreeMap<String, STy>) {
        let mut edges: BTreeMap<STy, Vec<STy>> = BTreeMap::new();
        let mut work: Vec<STy> = Vec::new();
        for variants in self.enums.values() {
            for (_, payload) in variants {
                work.extend(payload.iter().cloned());
            }
        }
        // Display roots (registered by `str_helper_for`) and
        // on-demand display helper types seed the node
        // universe for the display walker; they cannot be
        // part of a cycle unless reachable from payloads, so
        // adaptor computation is unaffected.
        work.extend(self.display_roots.borrow().iter().cloned());
        work.extend(self.display_helpers.borrow().values().cloned());
        while let Some(ty) = work.pop() {
            if edges.contains_key(&ty) {
                continue;
            }
            let children = self.sty_children(&ty);
            work.extend(children.iter().cloned());
            edges.insert(ty, children);
        }
        if edges.is_empty() {
            return (BTreeSet::new(), BTreeMap::new());
        }
        // Kosaraju first pass: iterative DFS finish order.
        let mut visited: BTreeSet<STy> = BTreeSet::new();
        let mut finish: Vec<STy> = Vec::new();
        for start in edges.keys().cloned().collect::<Vec<_>>() {
            if !visited.insert(start.clone()) {
                continue;
            }
            let mut stack: Vec<(STy, usize)> = vec![(start, 0)];
            while !stack.is_empty() {
                let (node, index) = {
                    let top = stack.last().expect("nonempty stack");
                    (top.0.clone(), top.1)
                };
                let children = edges.get(&node).cloned().unwrap_or_default();
                if index < children.len() {
                    let child = children[index].clone();
                    stack.last_mut().expect("nonempty stack").1 += 1;
                    if visited.insert(child.clone()) {
                        stack.push((child, 0));
                    }
                } else {
                    finish.push(stack.pop().expect("nonempty stack").0);
                }
            }
        }
        // Reversed adjacency.
        let mut reversed: BTreeMap<STy, Vec<STy>> = BTreeMap::new();
        for (from, tos) in &edges {
            for to in tos {
                reversed.entry(to.clone()).or_default().push(from.clone());
            }
        }
        // Kosaraju second pass: components in reverse finish
        // order over the reversed graph.
        let mut assigned: BTreeSet<STy> = BTreeSet::new();
        let mut cyclic: BTreeSet<STy> = BTreeSet::new();
        for start in finish.iter().rev() {
            if !assigned.insert(start.clone()) {
                continue;
            }
            let mut component: Vec<STy> = Vec::new();
            let mut stack: Vec<STy> = vec![start.clone()];
            while let Some(node) = stack.pop() {
                component.push(node.clone());
                if let Some(preds) = reversed.get(&node) {
                    for pred in preds {
                        if assigned.insert(pred.clone()) {
                            stack.push(pred.clone());
                        }
                    }
                }
            }
            let self_loop = component.len() == 1
                && edges
                    .get(&component[0])
                    .is_some_and(|children| children.contains(&component[0]));
            if component.len() > 1 || self_loop {
                cyclic.extend(component);
            }
        }
        // (No early return on an empty cyclic set: the node
        // universe is also seeded by display roots below.)
        // Adaptors: reverse-reachable to the cyclic set.
        let mut adaptors: BTreeSet<STy> = cyclic.clone();
        let mut stack: Vec<STy> = cyclic.into_iter().collect();
        while let Some(node) = stack.pop() {
            if let Some(preds) = reversed.get(&node) {
                for pred in preds {
                    if adaptors.insert(pred.clone()) {
                        stack.push(pred.clone());
                    }
                }
            }
        }
        // Node universe: forward-reachable from adaptors and
        // display roots, container-ish types only (scalars
        // are walker leaves).
        let mut universe: BTreeSet<STy> = BTreeSet::new();
        let mut stack: Vec<STy> = adaptors.iter().cloned().collect();
        stack.extend(self.display_roots.borrow().iter().cloned());
        stack.extend(self.display_helpers.borrow().values().cloned());
        let mut seen: BTreeSet<STy> = BTreeSet::new();
        while let Some(node) = stack.pop() {
            if !seen.insert(node.clone()) {
                continue;
            }
            if matches!(
                node,
                STy::List(_)
                    | STy::Map(_, _)
                    | STy::Record(_)
                    | STy::Enum(_)
                    | STy::Json
                    | STy::Option(_)
                    | STy::Result(_, _)
                    | STy::Fn { .. }
            ) {
                universe.insert(node.clone());
            }
            if let Some(children) = edges.get(&node) {
                stack.extend(children.iter().cloned());
            }
        }
        let mut sorted: Vec<STy> = universe.into_iter().collect();
        sorted.sort_by_key(|t| format!("{t:?}"));
        let nodes: BTreeMap<String, STy> = sorted
            .into_iter()
            .enumerate()
            .map(|(i, t)| (format!("N{i}"), t))
            .collect();
        (adaptors, nodes)
    }

    /// Types whose size/display/equality route through the
    /// iterative walkers (every type reaching a payload cycle).
    fn walker_adaptors(&self) -> BTreeSet<STy> {
        if let Some(cached) = self.walker_adaptors.borrow().as_ref() {
            return cached.clone();
        }
        let adaptors = self.compute_walker_sets().0;
        *self.walker_adaptors.borrow_mut() = Some(adaptors.clone());
        adaptors
    }

    /// Walker node universe (variant name -> type); empty
    /// when no cycle-reaching type is sized/compared and no
    /// container is displayed. Recomputed per call (the
    /// registries it reads grow during generation, so only
    /// the enum-seeded adaptor set may be cached).
    fn walker_nodes(&self) -> BTreeMap<String, STy> {
        self.compute_walker_sets().1
    }

    /// Expression converting a place of type `ty` into the
    /// walkers' `MgNode` (placed values are references or
    /// owned clones — `({place}).clone()` covers both).
    fn node_expr(&self, ty: &STy, place: &str) -> String {
        match ty {
            STy::Int => format!("MgNode::Int(*{place})"),
            STy::Bool => format!("MgNode::Bool(*{place})"),
            STy::Float => format!("MgNode::Float(*{place})"),
            STy::Str => format!("MgNode::Str(({place}).clone())"),
            STy::Nil | STy::Never => "MgNode::Nil".to_string(),
            // Container places convert through a per-type
            // converter (`mgh_nodew_*`, emitted in
            // `walker_text`): variant indices are positional
            // in the final universe, but this expression is
            // baked into generated bodies during generation
            // (registries still growing) — a stable converter
            // name is the only reference that cannot renumber.
            // Scalar variants above have fixed names.
            _ => format!("mgh_nodew_{}(({place}).clone())", helper_tag(ty)),
        }
    }

    /// The iterative traversals for recursive types, emitted
    /// once when any cycle exists (empty otherwise). Each
    /// mirrors the tree walker's traversal exactly:
    /// `mgh_size_walk` mirrors `charged_size` (Rc-identity
    /// dedup through the caller's seen set), `mgh_disp_walk`
    /// mirrors `Value::render` (depth-512 elision, 10,000-node
    /// budget, ancestor-cycle elision), and `mgh_eq_walk`
    /// mirrors `values_equal_at` (left-to-right depth-first,
    /// ptr_eq shortcuts, E0607 past depth 512). Depth/node
    /// budgets count from the walker root; adaptor entry from
    /// a non-walker helper (a non-cycle wrapper type) resets
    /// them — a documented residual affecting only values
    /// deeper than ~512 nesting through such wrappers.
    fn walker_text(&self) -> String {
        let nodes = self.walker_nodes();
        if nodes.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        out.push_str(
            "#[derive(Clone)]\nenum MgNode { Int(i64), Bool(bool), Float(f64), Str(String), Nil",
        );
        for (name, ty) in &nodes {
            out.push_str(&format!(", {name}({})", ty.rust()));
        }
        out.push_str(" }\n");
        // Per-type converters: the only place variant indices
        // are materialized (final universe, computed here);
        // every other emission references these stable names.
        for (name, ty) in &nodes {
            out.push_str(&format!(
                "fn mgh_nodew_{}(v: {}) -> MgNode {{ MgNode::{name}(v) }}\n",
                helper_tag(ty),
                ty.rust()
            ));
        }
        out.push_str(&self.size_walk_text(&nodes));
        out.push_str(&self.disp_walk_text(&nodes));
        out.push_str(&self.eq_walk_text(&nodes));
        // Per-type display wrappers (the funnel target of
        // `str_helper_for` for every container type).
        for ty in self.display_roots.borrow().iter() {
            out.push_str(&format!(
                "fn mgh_dispw_{}(v: &{}) -> String {{ mgh_disp_walk({}) }}\n",
                helper_tag(ty),
                ty.rust(),
                self.node_expr(ty, "v")
            ));
        }
        out
    }

    fn size_walk_text(&self, nodes: &BTreeMap<String, STy>) -> String {
        let mut out = String::new();
        out.push_str("fn mgh_size_walk(mg_root: MgNode, mg_seen: &mut std::collections::HashSet<usize>) -> u64 {\n");
        out.push_str(
            "    let mut mg_total: u64 = 0;\n    let mut mg_stack: Vec<MgNode> = vec![mg_root];\n",
        );
        out.push_str("    while let Some(mg_n) = mg_stack.pop() {\n        match mg_n {\n");
        out.push_str("            MgNode::Int(_) | MgNode::Bool(_) | MgNode::Float(_) | MgNode::Nil => { mg_total += 16; }\n");
        out.push_str("            MgNode::Str(mg_s) => { mg_total += 16 + mg_s.len() as u64; }\n");
        for (name, ty) in nodes {
            match ty {
                STy::List(elem) => {
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ if mg_seen.insert(std::rc::Rc::as_ptr(&mg_r) as usize) {{ let mg_b = mg_r.borrow(); mg_total += 16 + 8 * mg_b.len() as u64; for mg_e in mg_b.iter() {{ mg_stack.push({}); }} }} }}\n",
                        self.node_expr(elem, "mg_e")
                    ));
                }
                STy::Map(_, v) => {
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ if mg_seen.insert(std::rc::Rc::as_ptr(&mg_r) as usize) {{ let mg_b = mg_r.borrow(); mg_total += 16; for (mg_k, mg_v) in mg_b.iter() {{ mg_total += match mg_k {{ MgKey::S(mg_ks) => 16 + mg_ks.len() as u64, _ => 16 }}; mg_stack.push({}); }} }} }}\n",
                        self.node_expr(v, "mg_v")
                    ));
                }
                STy::Record(fields) => {
                    let mut body = format!(
                        "            MgNode::{name}(mg_r) => {{ if mg_seen.insert(std::rc::Rc::as_ptr(&mg_r) as usize) {{ mg_total += 16;"
                    );
                    for (fname, fty) in fields {
                        body.push_str(&format!(
                            " mg_total += {}; mg_stack.push({});",
                            fname.len(),
                            self.node_expr(fty, &format!("&mg_r.f_{fname}"))
                        ));
                    }
                    body.push_str(" } }\n");
                    out.push_str(&body);
                }
                STy::Enum(ename) => {
                    let er = rust_ident(ename);
                    let variants = self.enums.get(ename).cloned().unwrap_or_default();
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ let mg_first = mg_seen.insert(std::rc::Rc::as_ptr(&mg_r) as usize); match &*mg_r {{\n"
                    ));
                    for (vname, payload) in &variants {
                        let rv = enum_variant_rust(vname);
                        let head = format!("16 + {} + {}", ename.len(), vname.len());
                        if payload.is_empty() {
                            out.push_str(&format!(
                                "                MgEnum_{er}::{rv} => {{ mg_total += {head}; }}\n"
                            ));
                        } else {
                            let binds: Vec<String> =
                                (0..payload.len()).map(|i| format!("p{i}")).collect();
                            let mut arm = format!(
                                "                MgEnum_{er}::{rv}({}) => {{ mg_total += {head}; if mg_first {{",
                                binds.join(", ")
                            );
                            for (i, pty) in payload.iter().enumerate() {
                                arm.push_str(&format!(
                                    " mg_stack.push({});",
                                    self.node_expr(pty, &format!("p{i}"))
                                ));
                            }
                            arm.push_str(" } }\n");
                            out.push_str(&arm);
                        }
                    }
                    if variants.is_empty() {
                        out.push_str("                _ => unreachable!(),\n");
                    }
                    out.push_str("            } }\n");
                }
                STy::Fn { .. } => {
                    let tag = helper_tag(ty);
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ let mg_first = mg_seen.insert(std::rc::Rc::as_ptr(&mg_r) as usize); mg_total += 16; if mg_first {{ match &*mg_r {{\n"
                    ));
                    for site_idx in self.lambda_sites_for_sig(ty) {
                        let site = self.lambda_sites.borrow()[site_idx].clone();
                        let mut arm =
                            format!("                MgFn_{tag}::Site{site_idx}(mg_cap) => {{");
                        for (cname, cty) in site.captures_list() {
                            arm.push_str(&format!(
                                " mg_stack.push({});",
                                self.node_expr(&cty, &format!("&mg_cap.f_{cname}"))
                            ));
                        }
                        arm.push_str(" }\n");
                        out.push_str(&arm);
                    }
                    out.push_str("                _ => unreachable!(),\n            } } }\n");
                }
                STy::Option(inner) => {
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ mg_total += 16; if let Some(mg_x) = &mg_r {{ mg_stack.push({}); }} }}\n",
                        self.node_expr(inner, "mg_x")
                    ));
                }
                STy::Result(ok, err) => {
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ mg_total += 16; match &mg_r {{ Ok(mg_x) => mg_stack.push({}), Err(mg_e) => mg_stack.push({}) }} }}\n",
                        self.node_expr(ok, "mg_x"),
                        self.node_expr(err, "mg_e")
                    ));
                }
                STy::Json => {
                    out.push_str(&format!(
                        "            MgNode::{name}(mg_r) => {{ mg_total += mgh_json_size(&mg_r); }}\n"
                    ));
                }
                _ => unreachable!("walker nodes are container-ish"),
            }
        }
        out.push_str("        }\n    }\n    mg_total\n}\n");
        out
    }

    fn disp_walk_text(&self, nodes: &BTreeMap<String, STy>) -> String {
        let mut out = String::new();
        out.push_str("enum MgDispFrame { Node(MgNode, usize), Text(String), Pop(usize) }\n");
        out.push_str("fn mgh_disp_walk(mg_root: MgNode) -> String {\n");
        out.push_str("    let mut mg_out = String::new();\n    let mut mg_stack: Vec<MgDispFrame> = vec![MgDispFrame::Node(mg_root, 0)];\n    let mut mg_anc: Vec<usize> = Vec::new();\n    let mut mg_nodes: usize = 0;\n");
        out.push_str("    while let Some(mg_fr) = mg_stack.pop() {\n        match mg_fr {\n");
        out.push_str("            MgDispFrame::Text(mg_t) => { mg_out.push_str(&mg_t); }\n");
        out.push_str("            MgDispFrame::Pop(_) => { mg_anc.pop(); }\n");
        out.push_str("            MgDispFrame::Node(mg_n, mg_depth) => {\n");
        out.push_str("                mg_nodes += 1;\n                if mg_depth > 512 || mg_nodes > 10000 { mg_out.push_str(\"\\u{2026}\"); continue; }\n");
        out.push_str("                match mg_n {\n");
        out.push_str(
            "                    MgNode::Int(mg_v) => { mg_out.push_str(&mg_v.to_string()); }\n",
        );
        out.push_str(
            "                    MgNode::Bool(mg_v) => { mg_out.push_str(&mg_v.to_string()); }\n",
        );
        out.push_str("                    MgNode::Float(mg_v) => { mg_out.push_str(&mgh_str_float(mg_v)); }\n");
        out.push_str("                    MgNode::Nil => { mg_out.push_str(\"nil\"); }\n");
        out.push_str("                    MgNode::Str(mg_v) => { mg_out.push_str(&format!(\"\\\"{}\\\"\", mg_v)); }\n");
        for (name, ty) in nodes {
            match ty {
                STy::List(elem) => {
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ let mg_ptr = std::rc::Rc::as_ptr(&mg_r) as usize; if mg_anc.contains(&mg_ptr) {{ mg_out.push_str(\"\\u{{2026}}\"); }} else {{ mg_anc.push(mg_ptr); let mg_elems: Vec<MgNode> = mg_r.borrow().iter().map(|mg_e| {}).collect(); let mg_len = mg_elems.len(); mg_out.push('['); mg_stack.push(MgDispFrame::Pop(mg_ptr)); mg_stack.push(MgDispFrame::Text(\"]\".to_string())); for (mg_i, mg_el) in mg_elems.into_iter().enumerate().rev() {{ if mg_i + 1 < mg_len {{ mg_stack.push(MgDispFrame::Text(\", \".to_string())); }} mg_stack.push(MgDispFrame::Node(mg_el, mg_depth + 1)); }} }} }}\n",
                        self.node_expr(elem, "mg_e")
                    ));
                }
                STy::Map(_, v) => {
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ let mg_ptr = std::rc::Rc::as_ptr(&mg_r) as usize; if mg_anc.contains(&mg_ptr) {{ mg_out.push_str(\"\\u{{2026}}\"); }} else {{ mg_anc.push(mg_ptr); let mg_entries: Vec<(String, MgNode)> = mg_r.borrow().iter().map(|(mg_k, mg_v)| (format!(\"{{}}: \", mgh_key_render(mg_k)), {})).collect(); let mg_len = mg_entries.len(); mg_out.push('['); mg_stack.push(MgDispFrame::Pop(mg_ptr)); mg_stack.push(MgDispFrame::Text(\"]\".to_string())); for (mg_i, (mg_kt, mg_el)) in mg_entries.into_iter().enumerate().rev() {{ if mg_i + 1 < mg_len {{ mg_stack.push(MgDispFrame::Text(\", \".to_string())); }} mg_stack.push(MgDispFrame::Node(mg_el, mg_depth + 1)); mg_stack.push(MgDispFrame::Text(mg_kt)); }} }} }}\n",
                        self.node_expr(v, "mg_v")
                    ));
                }
                STy::Record(fields) => {
                    let entries: Vec<String> = fields
                        .iter()
                        .map(|(fname, fty)| {
                            format!(
                                "(format!(\"{fname}: \"), {})",
                                self.node_expr(fty, &format!("&mg_r.f_{fname}"))
                            )
                        })
                        .collect();
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ let mg_ptr = std::rc::Rc::as_ptr(&mg_r) as usize; if mg_anc.contains(&mg_ptr) {{ mg_out.push_str(\"\\u{{2026}}\"); }} else {{ mg_anc.push(mg_ptr); let mg_entries: Vec<(String, MgNode)> = vec![{}]; let mg_len = mg_entries.len(); mg_out.push_str(\"{{ \"); mg_stack.push(MgDispFrame::Pop(mg_ptr)); mg_stack.push(MgDispFrame::Text(\" }}\".to_string())); for (mg_i, (mg_kt, mg_el)) in mg_entries.into_iter().enumerate().rev() {{ if mg_i + 1 < mg_len {{ mg_stack.push(MgDispFrame::Text(\", \".to_string())); }} mg_stack.push(MgDispFrame::Node(mg_el, mg_depth + 1)); mg_stack.push(MgDispFrame::Text(mg_kt)); }} }} }}\n",
                        entries.join(", ")
                    ));
                }
                STy::Enum(ename) => {
                    let er = rust_ident(ename);
                    let variants = self.enums.get(ename).cloned().unwrap_or_default();
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ match &*mg_r {{\n"
                    ));
                    for (vname, payload) in &variants {
                        let rv = enum_variant_rust(vname);
                        if payload.is_empty() {
                            out.push_str(&format!(
                                "                        MgEnum_{er}::{rv} => {{ mg_out.push_str(\"{ename}.{vname}\"); }}\n"
                            ));
                        } else {
                            let binds: Vec<String> =
                                (0..payload.len()).map(|i| format!("p{i}")).collect();
                            let elems: Vec<String> = payload
                                .iter()
                                .enumerate()
                                .map(|(i, pty)| self.node_expr(pty, &format!("p{i}")))
                                .collect();
                            out.push_str(&format!(
                                "                        MgEnum_{er}::{rv}({}) => {{ let mg_ptr = std::rc::Rc::as_ptr(&mg_r) as usize; if mg_anc.contains(&mg_ptr) {{ mg_out.push_str(\"\\u{{2026}}\"); }} else {{ mg_anc.push(mg_ptr); let mg_elems: Vec<MgNode> = vec![{}]; let mg_len = mg_elems.len(); mg_out.push_str(\"{ename}.{vname}(\"); mg_stack.push(MgDispFrame::Pop(mg_ptr)); mg_stack.push(MgDispFrame::Text(\")\".to_string())); for (mg_i, mg_el) in mg_elems.into_iter().enumerate().rev() {{ if mg_i + 1 < mg_len {{ mg_stack.push(MgDispFrame::Text(\", \".to_string())); }} mg_stack.push(MgDispFrame::Node(mg_el, mg_depth + 1)); }} }} }}\n",
                                binds.join(", "),
                                elems.join(", ")
                            ));
                        }
                    }
                    if variants.is_empty() {
                        out.push_str("                        _ => unreachable!(),\n");
                    }
                    out.push_str("                    } }\n");
                }
                STy::Fn { .. } => {
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ let _ = &mg_r; mg_out.push_str(\"fn\"); }}\n"
                    ));
                }
                STy::Option(inner) => {
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ match &mg_r {{ None => mg_out.push_str(\"Option.None\"), Some(mg_x) => {{ mg_out.push_str(\"Option.Some(\"); mg_stack.push(MgDispFrame::Text(\")\".to_string())); mg_stack.push(MgDispFrame::Node({}, mg_depth + 1)); }} }} }}\n",
                        self.node_expr(inner, "mg_x")
                    ));
                }
                STy::Result(ok, err) => {
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ match &mg_r {{ Ok(mg_x) => {{ mg_out.push_str(\"Result.Ok(\"); mg_stack.push(MgDispFrame::Text(\")\".to_string())); mg_stack.push(MgDispFrame::Node({}, mg_depth + 1)); }}, Err(mg_e) => {{ mg_out.push_str(\"Result.Err(\"); mg_stack.push(MgDispFrame::Text(\")\".to_string())); mg_stack.push(MgDispFrame::Node({}, mg_depth + 1)); }} }} }}\n",
                        self.node_expr(ok, "mg_x"),
                        self.node_expr(err, "mg_e")
                    ));
                }
                STy::Json => {
                    out.push_str(&format!(
                        "                    MgNode::{name}(mg_r) => {{ mgh_json_render_go(&mg_r, mg_depth, &mut mg_nodes, &mut mg_out); }}\n"
                    ));
                }
                _ => unreachable!("walker nodes are container-ish"),
            }
        }
        out.push_str("                }\n            }\n        }\n    }\n    mg_out\n}\n");
        out
    }

    fn eq_walk_text(&self, nodes: &BTreeMap<String, STy>) -> String {
        let mut out = String::new();
        // Frame enum: a pair frame plus one scan frame per map
        // node (scan frames preserve the tree walker's exact
        // left-to-right trap-vs-false precedence for maps).
        out.push_str("enum MgEqFrame { Pair(MgNode, MgNode, usize)");
        for (name, ty) in nodes {
            if let STy::Map(_, v) = ty {
                out.push_str(&format!(
                    ", MapScan{name}(std::rc::Rc<std::cell::RefCell<std::collections::BTreeMap<MgKey, {}>>>, std::collections::VecDeque<(MgKey, MgNode)>, usize)",
                    v.rust()
                ));
            }
        }
        out.push_str(" }\n");
        out.push_str("fn mgh_eq_walk(mg_a0: MgNode, mg_b0: MgNode, mg_s: usize, mg_e: usize) -> Result<bool, MgTrap> {\n");
        out.push_str(
            "    let mut mg_stack: Vec<MgEqFrame> = vec![MgEqFrame::Pair(mg_a0, mg_b0, 0)];\n",
        );
        out.push_str("    while let Some(mg_fr) = mg_stack.pop() {\n        match mg_fr {\n");
        out.push_str(&format!(
            "            MgEqFrame::Pair(mg_a, mg_b, mg_depth) => {{ if mg_depth > 512 {{ return Err(MgTrap::coded({E0607:?}, \"values are nested too deeply to compare for equality\", mg_s, mg_e, None)); }} match (mg_a, mg_b) {{\n"
        ));
        out.push_str("                (MgNode::Int(mg_x), MgNode::Int(mg_y)) => { if mg_x != mg_y { return Ok(false); } }\n");
        out.push_str("                (MgNode::Bool(mg_x), MgNode::Bool(mg_y)) => { if mg_x != mg_y { return Ok(false); } }\n");
        out.push_str("                (MgNode::Str(mg_x), MgNode::Str(mg_y)) => { if mg_x != mg_y { return Ok(false); } }\n");
        out.push_str("                (MgNode::Float(mg_x), MgNode::Float(mg_y)) => { if mg_x != mg_y { return Ok(false); } }\n");
        out.push_str("                (MgNode::Nil, MgNode::Nil) => {}\n");
        for (name, ty) in nodes {
            match ty {
                STy::List(elem) => {
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ if !std::rc::Rc::ptr_eq(&mg_x, &mg_y) {{ let mg_pairs: Vec<(MgNode, MgNode)> = {{ let mg_b1 = mg_x.borrow(); let mg_b2 = mg_y.borrow(); if mg_b1.len() != mg_b2.len() {{ return Ok(false); }} mg_b1.iter().zip(mg_b2.iter()).map(|(mg_p, mg_q)| ({}, {})).collect() }}; for (mg_p, mg_q) in mg_pairs.into_iter().rev() {{ mg_stack.push(MgEqFrame::Pair(mg_p, mg_q, mg_depth + 1)); }} }} }}\n",
                        self.node_expr(elem, "mg_p"),
                        self.node_expr(elem, "mg_q")
                    ));
                }
                STy::Map(_, v) => {
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ if !std::rc::Rc::ptr_eq(&mg_x, &mg_y) {{ let mg_entries: std::collections::VecDeque<(MgKey, MgNode)> = {{ let mg_b1 = mg_x.borrow(); if mg_b1.len() != mg_y.borrow().len() {{ return Ok(false); }} mg_b1.iter().map(|(mg_k, mg_v)| (mg_k.clone(), {})).collect() }}; mg_stack.push(MgEqFrame::MapScan{name}(mg_y, mg_entries, mg_depth)); }} }}\n",
                        self.node_expr(v, "mg_v")
                    ));
                }
                STy::Record(fields) => {
                    let pairs: Vec<String> = fields
                        .iter()
                        .map(|(fname, fty)| {
                            format!(
                                "({}, {})",
                                self.node_expr(fty, &format!("&mg_x.f_{fname}")),
                                self.node_expr(fty, &format!("&mg_y.f_{fname}"))
                            )
                        })
                        .collect();
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ if !std::rc::Rc::ptr_eq(&mg_x, &mg_y) {{ let mg_pairs: Vec<(MgNode, MgNode)> = vec![{}]; for (mg_p, mg_q) in mg_pairs.into_iter().rev() {{ mg_stack.push(MgEqFrame::Pair(mg_p, mg_q, mg_depth + 1)); }} }} }}\n",
                        pairs.join(", ")
                    ));
                }
                STy::Enum(ename) => {
                    let er = rust_ident(ename);
                    let variants = self.enums.get(ename).cloned().unwrap_or_default();
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ if !std::rc::Rc::ptr_eq(&mg_x, &mg_y) {{ match (&*mg_x, &*mg_y) {{\n"
                    ));
                    for (vname, payload) in &variants {
                        let rv = enum_variant_rust(vname);
                        if payload.is_empty() {
                            out.push_str(&format!(
                                "                    (MgEnum_{er}::{rv}, MgEnum_{er}::{rv}) => {{}}\n"
                            ));
                        } else {
                            let pbinds: Vec<String> =
                                (0..payload.len()).map(|i| format!("p{i}")).collect();
                            let qbinds: Vec<String> =
                                (0..payload.len()).map(|i| format!("q{i}")).collect();
                            let pairs: Vec<String> = payload
                                .iter()
                                .enumerate()
                                .map(|(i, pty)| {
                                    format!(
                                        "({}, {})",
                                        self.node_expr(pty, &format!("p{i}")),
                                        self.node_expr(pty, &format!("q{i}"))
                                    )
                                })
                                .collect();
                            out.push_str(&format!(
                                "                    (MgEnum_{er}::{rv}({}), MgEnum_{er}::{rv}({})) => {{ let mg_pairs: Vec<(MgNode, MgNode)> = vec![{}]; for (mg_p, mg_q) in mg_pairs.into_iter().rev() {{ mg_stack.push(MgEqFrame::Pair(mg_p, mg_q, mg_depth + 1)); }} }}\n",
                                pbinds.join(", "),
                                qbinds.join(", "),
                                pairs.join(", ")
                            ));
                        }
                    }
                    out.push_str("                    _ => { return Ok(false); }\n");
                    out.push_str("                } } }\n");
                }
                STy::Fn { .. } => {
                    let tag = helper_tag(ty);
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ if !std::rc::Rc::ptr_eq(&mg_x, &mg_y) {{ match (mg_x.as_ref(), mg_y.as_ref()) {{\n"
                    ));
                    for site_idx in self.lambda_sites_for_sig(ty) {
                        let site = self.lambda_sites.borrow()[site_idx].clone();
                        let mut arm = format!(
                            "                    (MgFn_{tag}::Site{site_idx}(mg_ca), MgFn_{tag}::Site{site_idx}(mg_cb)) => {{"
                        );
                        if site.captures_list().is_empty() {
                            arm.push_str("}\n");
                        } else {
                            let pairs: Vec<String> = site
                                .captures_list()
                                .iter()
                                .map(|(cname, cty)| {
                                    format!(
                                        "({}, {})",
                                        self.node_expr(cty, &format!("&mg_ca.f_{cname}")),
                                        self.node_expr(cty, &format!("&mg_cb.f_{cname}"))
                                    )
                                })
                                .collect();
                            arm.push_str(&format!(
                                " let mg_pairs: Vec<(MgNode, MgNode)> = vec![{}]; for (mg_p, mg_q) in mg_pairs.into_iter().rev() {{ mg_stack.push(MgEqFrame::Pair(mg_p, mg_q, mg_depth + 1)); }} }}\n",
                                pairs.join(", ")
                            ));
                        }
                        out.push_str(&arm);
                    }
                    out.push_str(
                        "                    _ => { return Ok(false); }\n                } } }\n",
                    );
                }
                STy::Option(inner) => {
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ match (&mg_x, &mg_y) {{ (Some(mg_p), Some(mg_q)) => mg_stack.push(MgEqFrame::Pair({}, {}, mg_depth + 1)), (None, None) => {{}}, _ => {{ return Ok(false); }} }} }}\n",
                        self.node_expr(inner, "mg_p"),
                        self.node_expr(inner, "mg_q")
                    ));
                }
                STy::Result(ok, err) => {
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ match (&mg_x, &mg_y) {{ (Ok(mg_p), Ok(mg_q)) => mg_stack.push(MgEqFrame::Pair({}, {}, mg_depth + 1)), (Err(mg_p), Err(mg_q)) => mg_stack.push(MgEqFrame::Pair({}, {}, mg_depth + 1)), _ => {{ return Ok(false); }} }} }}\n",
                        self.node_expr(ok, "mg_p"),
                        self.node_expr(ok, "mg_q"),
                        self.node_expr(err, "mg_p"),
                        self.node_expr(err, "mg_q")
                    ));
                }
                STy::Json => {
                    out.push_str(&format!(
                        "                (MgNode::{name}(mg_x), MgNode::{name}(mg_y)) => {{ if !mgh_json_eq(&mg_x, &mg_y, mg_depth, mg_s, mg_e)? {{ return Ok(false); }} }}\n"
                    ));
                }
                _ => unreachable!("walker nodes are container-ish"),
            }
        }
        out.push_str("                _ => { return Ok(false); }\n            } }\n");
        for (name, ty) in nodes {
            if let STy::Map(_, v) = ty {
                out.push_str(&format!(
                    "            MgEqFrame::MapScan{name}(mg_bmap, mut mg_entries, mg_depth) => {{ if let Some((mg_k, mg_va)) = mg_entries.pop_front() {{ let mg_vb = {{ let mg_bb = mg_bmap.borrow(); match mg_bb.get(&mg_k) {{ Some(mg_v) => {}, None => {{ return Ok(false); }} }} }}; if !mg_entries.is_empty() {{ mg_stack.push(MgEqFrame::MapScan{name}(mg_bmap, mg_entries, mg_depth)); }} mg_stack.push(MgEqFrame::Pair(mg_va, mg_vb, mg_depth + 1)); }} }}\n",
                    self.node_expr(v, "mg_v")
                ));
            }
        }
        out.push_str("        }\n    }\n    Ok(true)\n}\n");
        out
    }

    /// Charge expression for a fresh top-level value at
    /// `place` (a variable): scalar formulas inline, containers
    /// via the recursive size function with a fresh seen set
    /// (tree `charge_for` parity).
    fn size_call(&self, ty: &STy, place: &str) -> String {
        match ty {
            // `(*place).len()` tolerates both owned places
            // (size_call vars) and reference places (record
            // fields, iterator items) — `&v.f_s.len()` would
            // parse as `&(v.f_s.len())` and fail to cast.
            STy::Str => format!("16 + (*{place}).len() as u64"),
            STy::Int | STy::Bool | STy::Float | STy::Nil | STy::Never => "16".to_string(),
            _ => {
                self.need_size(ty);
                format!(
                    "{{ let mut mg_seen: std::collections::HashSet<usize> = std::collections::HashSet::new(); {}(&{place}, &mut mg_seen) }}",
                    size_fn_name(ty)
                )
            }
        }
    }

    /// Size expression inside a generated size function:
    /// `place` is an expr of type `&Ty`; `mg_seen` is in scope.
    fn size_of_expr(&self, ty: &STy, place: &str) -> String {
        match ty {
            // `(*place).len()` tolerates both owned places
            // (size_call vars) and reference places (record
            // fields, iterator items) — `&v.f_s.len()` would
            // parse as `&(v.f_s.len())` and fail to cast.
            STy::Str => format!("16 + (*{place}).len() as u64"),
            STy::Int | STy::Bool | STy::Float | STy::Nil | STy::Never => "16".to_string(),
            _ => {
                self.need_size(ty);
                format!("{}({place}, mg_seen)", size_fn_name(ty))
            }
        }
    }

    fn sizes_text(&self) -> String {
        let snapshot: Vec<(String, STy)> = self
            .size_helpers
            .borrow()
            .iter()
            .map(|(n, t)| (n.clone(), t.clone()))
            .collect();
        let adaptors = self.walker_adaptors();
        let mut out = String::new();
        for (name, ty) in &snapshot {
            out.push_str(&format!(
                "fn {name}(v: &{}, mg_seen: &mut std::collections::HashSet<usize>) -> u64 {{\n",
                ty.rust()
            ));
            if adaptors.contains(ty) {
                // Recursive values can nest unboundedly: charge
                // through the iterative walker (same formulas,
                // same shared seen set).
                out.push_str(&format!(
                    "    mgh_size_walk({}, mg_seen)\n",
                    self.node_expr(ty, "v")
                ));
                out.push_str("}\n");
                continue;
            }
            match ty {
                STy::List(elem) => {
                    let esize = self.size_of_expr(elem, "e");
                    out.push_str(
                        "    if !mg_seen.insert(std::rc::Rc::as_ptr(v) as usize) { return 0; }\n",
                    );
                    out.push_str("    let mg_b = v.borrow();\n");
                    out.push_str(&format!(
                        "    16 + 8 * mg_b.len() as u64 + mg_b.iter().map(|e| {esize}).sum::<u64>()\n"
                    ));
                }
                STy::Map(_, v) => {
                    let vsize = self.size_of_expr(v, "mg_v");
                    out.push_str(
                        "    if !mg_seen.insert(std::rc::Rc::as_ptr(v) as usize) { return 0; }\n",
                    );
                    out.push_str("    let mg_b = v.borrow();\n");
                    out.push_str(&format!(
                        "    16 + mg_b.iter().map(|(mg_k, mg_v)| (match mg_k {{ MgKey::S(s) => 16 + s.len() as u64, _ => 16 }}) + {vsize}).sum::<u64>()\n"
                    ));
                }
                STy::Record(fields) => {
                    out.push_str(
                        "    if !mg_seen.insert(std::rc::Rc::as_ptr(v) as usize) { return 0; }\n",
                    );
                    if fields.is_empty() {
                        out.push_str("    16\n");
                    } else {
                        let terms: Vec<String> = fields
                            .iter()
                            .map(|(n, fty)| {
                                format!(
                                    "{n:?}.len() as u64 + {}",
                                    self.size_of_expr(fty, &format!("&v.f_{n}"))
                                )
                            })
                            .collect();
                        out.push_str(&format!("    16 + {}\n", terms.join(" + ")));
                    }
                }
                STy::Enum(ename) => {
                    let er = rust_ident(ename);
                    let variants = self.enums.get(ename).cloned().unwrap_or_default();
                    // Tree parity: the enum header counts per
                    // occurrence, but payload children dedup by
                    // payload-Rc identity via `seen` — native
                    // enum identity is the Rc itself.
                    out.push_str(
                        "    let mg_first = mg_seen.insert(std::rc::Rc::as_ptr(v) as usize);\n",
                    );
                    out.push_str("    match &**v {\n");
                    for (vname, payload) in &variants {
                        let rv = enum_variant_rust(vname);
                        let mut expr = format!("16 + {} + {}", ename.len(), vname.len());
                        if !payload.is_empty() {
                            let sizes: Vec<String> = payload
                                .iter()
                                .enumerate()
                                .map(|(i, pty)| self.size_of_expr(pty, &format!("p{i}")))
                                .collect();
                            expr.push_str(&format!(
                                " + if mg_first {{ {} }} else {{ 0 }}",
                                sizes.join(" + ")
                            ));
                        }
                        if payload.is_empty() {
                            out.push_str(&format!("        MgEnum_{er}::{rv} => {expr},\n"));
                        } else {
                            let binds: Vec<String> =
                                (0..payload.len()).map(|i| format!("p{i}")).collect();
                            out.push_str(&format!(
                                "        MgEnum_{er}::{rv}({}) => {expr},\n",
                                binds.join(", ")
                            ));
                        }
                    }
                    if variants.is_empty() {
                        out.push_str("        _ => unreachable!(),\n");
                    }
                    out.push_str("    }\n");
                }
                STy::Option(inner) => {
                    let isize = self.size_of_expr(inner, "x");
                    out.push_str(&format!(
                        "    16 + match v {{ Some(x) => {isize}, None => 0 }}\n"
                    ));
                }
                STy::Result(ok, err) => {
                    let osize = self.size_of_expr(ok, "x");
                    let esize = self.size_of_expr(err, "e");
                    out.push_str(&format!(
                        "    16 + match v {{ Ok(x) => {osize}, Err(e) => {esize} }}\n"
                    ));
                }
                STy::Fn { .. } => {
                    // Closure charges: header per occurrence,
                    // captures on first encounter of this
                    // closure value (tree `charged_size` parity).
                    let tag = helper_tag(ty);
                    out.push_str(
                        "    let mg_first = mg_seen.insert(std::rc::Rc::as_ptr(v) as usize);\n    match &**v {\n",
                    );
                    for site_idx in self.lambda_sites_for_sig(ty) {
                        let site = self.lambda_sites.borrow()[site_idx].clone();
                        let sizes: Vec<String> = site
                            .captures_list()
                            .iter()
                            .map(|(cname, cty)| {
                                self.size_of_expr(cty, &format!("&mg_cap.f_{cname}"))
                            })
                            .collect();
                        let expr = if sizes.is_empty() {
                            "16".to_string()
                        } else {
                            format!("16 + if mg_first {{ {} }} else {{ 0 }}", sizes.join(" + "))
                        };
                        out.push_str(&format!(
                            "        MgFn_{tag}::Site{site_idx}(mg_cap) => {expr},\n"
                        ));
                    }
                    out.push_str("        _ => unreachable!(),\n    }\n");
                }
                STy::Json => {
                    out.push_str("    mgh_json_size(v)\n");
                }
                _ => unreachable!("only containers registered"),
            }
            out.push_str("}\n");
        }
        out.push_str(&self.walker_text());
        out
    }

    /// Register every record shape reachable from a subset
    /// type (used for enum payloads, whose shapes may only
    /// appear inside the enum registry).
    fn register_sty(&self, sty: &STy) -> Result<(), Trap> {
        match sty {
            STy::List(e) | STy::Option(e) => self.register_sty(e),
            STy::Map(k, v) => {
                self.register_sty(k)?;
                self.register_sty(v)
            }
            STy::Record(_) => self.register(sty),
            STy::Result(o, e) => {
                self.register_sty(o)?;
                self.register_sty(e)
            }
            STy::Fn { params, ret, .. } => {
                self.register_fn_sigs(sty);
                for param in params {
                    self.register_sty(param)?;
                }
                self.register_sty(ret)
            }
            _ => Ok(()),
        }
    }

    /// Register (transitively) a Never-widening conversion
    /// function pair. Callers guarantee
    /// `unify_ty(from, to) == Some(to)`.
    fn need_widening(&self, from: &STy, to: &STy) -> String {
        let name = widen_name(from, to);
        {
            let mut reg = self.widenings.borrow_mut();
            if reg.contains_key(&name) {
                return name;
            }
            reg.insert(name.clone(), (from.clone(), to.clone()));
        }
        match (from, to) {
            (STy::List(a), STy::List(b)) | (STy::Option(a), STy::Option(b)) => {
                if a != b {
                    self.need_widening(a, b);
                }
            }
            (STy::Map(_, va), STy::Map(_, vb)) => {
                if va != vb {
                    self.need_widening(va, vb);
                }
            }
            (STy::Result(oa, ea), STy::Result(ob, eb)) => {
                if oa != ob {
                    self.need_widening(oa, ob);
                }
                if ea != eb {
                    self.need_widening(ea, eb);
                }
            }
            (STy::Record(fa), STy::Record(fb)) => {
                for ((_, ta), (_, tb)) in fa.iter().zip(fb.iter()) {
                    if ta != tb {
                        self.need_widening(ta, tb);
                    }
                }
            }
            _ => {}
        }
        name
    }

    /// Conversion call expression turning `place` (a `&From`
    /// place) into a `To` value. Identity when types match.
    fn widen_call(&self, from: &STy, to: &STy, place: &str) -> String {
        if from == to {
            return format!("({place}).clone()");
        }
        let name = self.need_widening(from, to);
        format!("{name}({place})")
    }

    /// Conversion body for one widening pair; `place` is a
    /// `&From` place expression valid in the fn body scope.
    fn widen_body(&self, from: &STy, to: &STy, place: &str) -> String {
        fn ident_check(from: &STy, to: &STy, n: &str, o: &str) -> String {
            if from != to {
                return "false".to_string();
            }
            match from {
                STy::List(_) | STy::Map(_, _) | STy::Record(_) | STy::Enum(_) => {
                    format!("std::rc::Rc::ptr_eq({n}, {o})")
                }
                _ => "true".to_string(),
            }
        }
        match (from, to) {
            (x, y) if x == y => format!("({place}).clone()"),
            (STy::Never, _) => "unreachable!()".to_string(),
            // Widening pairs always differ at some level, so
            // the result is always a fresh container; identity
            // is preserved at equal-type subtrees by clone in
            // widen_call (shared payload Rcs stay shared).
            (STy::List(a), STy::List(b)) => {
                let elem = self.widen_call(a, b, "e");
                format!(
                    "{{ let mg_b = {place}.borrow(); let mg_out: Vec<{}> = mg_b.iter().map(|e| {elem}).collect(); std::rc::Rc::new(std::cell::RefCell::new(mg_out)) }}",
                    b.rust()
                )
            }
            (STy::Map(_, va), STy::Map(_, vb)) => {
                let conv = self.widen_call(va, vb, "mg_v");
                format!(
                    "{{ let mg_b = {place}.borrow(); let mg_out: std::collections::BTreeMap<MgKey, {}> = mg_b.iter().map(|(mg_k, mg_v)| (mg_k.clone(), {conv})).collect(); std::rc::Rc::new(std::cell::RefCell::new(mg_out)) }}",
                    vb.rust()
                )
            }
            (STy::Record(fa), STy::Record(fb)) => {
                let sname = record_name(fb);
                let mut inits = String::new();
                let mut checks = String::new();
                for ((n, ta), (_, tb)) in fa.iter().zip(fb.iter()) {
                    let conv = self.widen_call(ta, tb, &format!("&{place}.f_{n}"));
                    inits.push_str(&format!("f_{n}: {conv}, "));
                    let ic = ident_check(ta, tb, "mg_n", "mg_o");
                    checks.push_str(&format!(
                        " && ({{ let mg_o = &{place}.f_{n}; let mg_n = &mg_new.f_{n}; {ic} }})"
                    ));
                }
                if checks.is_empty() {
                    format!("({place}).clone()")
                } else {
                    // mg_new is bound by the outer block below via
                    // the construction expression; checks run on it.
                    format!(
                        "{{ let mg_new = std::rc::Rc::new({sname} {{ {inits}}}); if true{checks} {{ ({place}).clone() }} else {{ mg_new }} }}"
                    )
                }
            }
            (STy::Enum(name), STy::Enum(_)) => {
                let variants = self.enums.get(name).cloned().unwrap_or_default();
                let mut out = String::from("match &**");
                out.push_str(place);
                out.push_str(" { ");
                for (vname, payload) in &variants {
                    let rv = enum_variant_rust(vname);
                    let binds: Vec<String> = (0..payload.len()).map(|i| format!("p{i}")).collect();
                    // `to` payload types: same enum on both sides,
                    // so payloads come from the registry too.
                    let convs: Vec<String> = payload
                        .iter()
                        .enumerate()
                        .map(|(i, pty)| self.widen_call(pty, pty, &format!("p{i}")))
                        .collect();
                    if binds.is_empty() {
                        out.push_str(&format!(
                            "MgEnum_{}::{rv} => std::rc::Rc::new(MgEnum_{}::{rv}), ",
                            rust_ident(name),
                            rust_ident(name)
                        ));
                    } else {
                        out.push_str(&format!(
                            "MgEnum_{}::{rv}({}) => std::rc::Rc::new(MgEnum_{}::{rv}({})), ",
                            rust_ident(name),
                            binds.join(", "),
                            rust_ident(name),
                            convs.join(", ")
                        ));
                    }
                }
                if variants.is_empty() {
                    out.push_str("_ => unreachable!(), ");
                }
                out.push('}');
                out
            }
            (STy::Option(a), STy::Option(b)) => {
                if **a == STy::Never {
                    format!("match {place} {{ Some(_) => unreachable!(), None => None }}")
                } else {
                    let conv = self.widen_call(a, b, "x");
                    format!("match {place} {{ Some(x) => Some({conv}), None => None }}")
                }
            }
            (STy::Result(oa, ea), STy::Result(ob, eb)) => {
                let ok_arm = if **oa == STy::Never {
                    "Ok(_) => unreachable!()".to_string()
                } else {
                    format!("Ok(x) => Ok({})", self.widen_call(oa, ob, "x"))
                };
                let err_arm = if **ea == STy::Never {
                    "Err(_) => unreachable!()".to_string()
                } else {
                    format!("Err(e) => Err({})", self.widen_call(ea, eb, "e"))
                };
                format!("match {place} {{ {ok_arm}, {err_arm} }}")
            }
            _ => "unreachable!()".to_string(),
        }
    }

    fn widenings_text(&self) -> String {
        let snapshot: Vec<(String, STy, STy)> = self
            .widenings
            .borrow()
            .iter()
            .map(|(n, (f, t))| (n.clone(), f.clone(), t.clone()))
            .collect();
        let mut out = String::new();
        for (name, from, to) in &snapshot {
            let body = self.widen_body(from, to, "v");
            out.push_str(&format!(
                "fn {name}(v: &{}) -> {} {{\n    {body}\n}}\n",
                from.rust(),
                to.rust()
            ));
        }
        out
    }

    fn register_type(&self, ty: &Type) -> Result<(), Trap> {
        match ty {
            Type::Record(_) => match subset_ty(ty) {
                Some(sty) => self.register(&sty),
                None => Ok(()),
            },
            Type::List(elem) | Type::Option(elem) => self.register_type(elem),
            Type::Map(k, v) => {
                self.register_type(k)?;
                self.register_type(v)
            }
            _ => Ok(()),
        }
    }

    /// Generated struct definitions + display helpers for every
    /// registered shape (emitted after all fn bodies are
    /// generated, so late registrations are still included;
    /// Rust item order is declaration-independent).
    fn structs_text(&self) -> String {
        let adaptors = self.walker_adaptors();
        let mut out = String::new();
        for (name, fields) in self.shapes.borrow().iter() {
            let field_decls: Vec<String> = fields
                .iter()
                .map(|(n, ty)| format!("    f_{n}: {},", ty.rust()))
                .collect();
            out.push_str(&format!(
                "#[derive(PartialEq)]\nstruct {name} {{ {} }}\n",
                field_decls.join(" ")
            ));
            out.push_str(&format!(
                "fn mgh_str_record_{name}(v: &std::rc::Rc<{name}>) -> String {{\n"
            ));
            if adaptors.contains(&STy::Record(fields.clone())) {
                out.push_str(&format!(
                    "    mgh_disp_walk({})\n}}\n",
                    self.node_expr(&STy::Record(fields.clone()), "v")
                ));
            } else if fields.is_empty() {
                out.push_str("    \"{  }\".to_string()\n}\n");
            } else {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(n, ty)| match ty {
                        STy::Str => format!("format!(\"{n}: \\\"{{}}\\\"\", v.f_{n})"),
                        STy::Float => format!("format!(\"{n}: {{}}\", mgh_str_float(v.f_{n}))"),
                        // () has no Display and no helper; tree
                        // renders Nil fields as `nil`.
                        STy::Nil => format!("\"{n}: nil\".to_string()"),
                        _ => match self.str_helper_for(ty) {
                            Some(helper) => {
                                format!("format!(\"{n}: {{}}\", {helper}(&v.f_{n}))")
                            }
                            None => format!("format!(\"{n}: {{}}\", v.f_{n})"),
                        },
                    })
                    .collect();
                out.push_str("    format!(\"{{ {} }}\", [");
                out.push_str(&parts.join(", "));
                out.push_str("].join(\", \"))\n}\n");
            }
        }
        out
    }

    fn enums_text(&self) -> String {
        fn render_expr(ty: &STy, place: &str) -> String {
            match ty {
                STy::Str => {
                    let mut s = String::from("format!(");
                    s.push('"');
                    s.push('\\');
                    s.push('"');
                    s.push_str("{}");
                    s.push('\\');
                    s.push('"');
                    s.push('"');
                    s.push_str(", ");
                    s.push_str(place);
                    s.push(')');
                    s
                }
                STy::Float => format!("mgh_str_float(*{place})"),
                _ => place.to_string(),
            }
        }
        let adaptors = self.walker_adaptors();
        let mut out = String::new();
        for (ename, variants) in &self.enums {
            let er = rust_ident(ename);
            let vdecls: Vec<String> = variants
                .iter()
                .map(|(vname, payload)| {
                    let rv = enum_variant_rust(vname);
                    if payload.is_empty() {
                        rv
                    } else {
                        let tys: Vec<String> = payload.iter().map(|t| t.rust()).collect();
                        format!("{rv}({})", tys.join(", "))
                    }
                })
                .collect();
            out.push_str(&format!(
                "#[derive(Clone, PartialEq)]\nenum MgEnum_{er} {{ {} }}\n",
                vdecls.join(", ")
            ));
            out.push_str(&format!(
                "fn mgh_str_enum_{er}(v: &std::rc::Rc<MgEnum_{er}>) -> String {{\n"
            ));
            if adaptors.contains(&STy::Enum(ename.clone())) {
                out.push_str(&format!(
                    "    mgh_disp_walk({})\n}}\n",
                    self.node_expr(&STy::Enum(ename.clone()), "v")
                ));
                continue;
            }
            out.push_str("    match &**v {\n");
            for (vname, payload) in variants {
                let rv = enum_variant_rust(vname);
                if payload.is_empty() {
                    out.push_str(&format!(
                        "        MgEnum_{er}::{rv} => \"{ename}.{vname}\".to_string(),\n"
                    ));
                } else {
                    let binds: Vec<String> = (0..payload.len()).map(|i| format!("p{i}")).collect();
                    let renders: Vec<String> = payload
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| self.display_render(ty, &format!("p{i}")))
                        .collect();
                    let ph: Vec<String> = payload.iter().map(|_| "{}".to_string()).collect();
                    out.push_str(&format!(
                        "        MgEnum_{er}::{rv}({}) => format!(\"{ename}.{vname}({})\", {}),\n",
                        binds.join(", "),
                        ph.join(", "),
                        renders.join(", ")
                    ));
                }
            }
            if variants.is_empty() {
                out.push_str("        _ => unreachable!(),\n");
            }
            out.push_str("    }\n}\n");
        }
        // Result display helpers: 5x5 payload-type combos
        // (Never sides are unreachable arms).
        let tags: [(&str, STy); 5] = [
            ("int", STy::Int),
            ("bool", STy::Bool),
            ("str", STy::Str),
            ("float", STy::Float),
            ("never", STy::Never),
        ];
        for (ot, oty) in &tags {
            for (et, ety) in &tags {
                out.push_str(&format!(
                    "fn mgh_str_result_{ot}{et}(v: &Result<{}, {}>) -> String {{\n",
                    oty.rust(),
                    ety.rust()
                ));
                let ok_arm = if matches!(oty, STy::Never) {
                    "Ok(_) => unreachable!()".to_string()
                } else {
                    format!(
                        "Ok(x) => format!(\"Result.Ok({{}})\", {})",
                        render_expr(oty, "x")
                    )
                };
                let err_arm = if matches!(ety, STy::Never) {
                    "Err(_) => unreachable!()".to_string()
                } else {
                    format!(
                        "Err(e) => format!(\"Result.Err({{}})\", {})",
                        render_expr(ety, "e")
                    )
                };
                out.push_str(&format!("    match v {{ {ok_arm}, {err_arm} }}\n"));
                out.push_str("}\n");
            }
        }
        out
    }

    /// Fail closed (E0705) where a contract-`?` escape would be
    /// consumed by a caller whose return type differs from the
    /// escape value's type. The tree walker is dynamically
    /// typed: such an escape becomes the caller's return value
    /// (type-punning), its `ensures` run on it, and its caller
    /// resumes. The native backend's typed frames cannot
    /// represent that value, so the shape is rejected instead of
    /// miscompiled. Matched consumption (caller return type ==
    /// escape type) is exact: the escape unwinds to the caller
    /// boundary, `ensures` run there, and the caller returns the
    /// value normally. Entry `main` may consume any escape when
    /// it has no `ensures` (the host discards main's value);
    /// test bodies discard likewise.
    fn check_direct_escapes(&self, program: &Program, entry: &Entry) -> Result<(), Trap> {
        fn collect_expr(e: &Expr, calls: &mut Vec<(String, Span)>, has_try: &mut bool) {
            match &e.kind {
                ExprKind::Call(callee, args) => {
                    if let ExprKind::Path(path) = &callee.kind
                        && path.len() == 1
                    {
                        calls.push((path[0].clone(), e.span));
                    }
                    collect_expr(callee, calls, has_try);
                    for arg in args {
                        collect_expr(&arg.value, calls, has_try);
                    }
                }
                ExprKind::Try(inner) => {
                    *has_try = true;
                    collect_expr(inner, calls, has_try);
                }
                ExprKind::Interp(parts) => {
                    for part in parts {
                        if let StrPart::Expr(inner) = part {
                            collect_expr(inner, calls, has_try);
                        }
                    }
                }
                ExprKind::List(items) => {
                    for item in items {
                        collect_expr(item, calls, has_try);
                    }
                }
                ExprKind::MapLit(entries) => {
                    for (k, v) in entries {
                        collect_expr(k, calls, has_try);
                        collect_expr(v, calls, has_try);
                    }
                }
                ExprKind::Field(base, ..) => collect_expr(base, calls, has_try),
                ExprKind::Index(base, idx) => {
                    collect_expr(base, calls, has_try);
                    collect_expr(idx, calls, has_try);
                }
                ExprKind::Unary(_, operand) => collect_expr(operand, calls, has_try),
                ExprKind::Binary(_, l, r) => {
                    collect_expr(l, calls, has_try);
                    collect_expr(r, calls, has_try);
                }
                ExprKind::If(cond, then_b, else_b) => {
                    collect_expr(cond, calls, has_try);
                    collect_block(then_b, calls, has_try);
                    if let Some(b) = else_b {
                        collect_block(b, calls, has_try);
                    }
                }
                ExprKind::Match(scrut, arms) => {
                    collect_expr(scrut, calls, has_try);
                    for arm in arms {
                        if let Some(g) = &arm.guard {
                            collect_expr(g, calls, has_try);
                        }
                        collect_expr(&arm.body, calls, has_try);
                    }
                }
                ExprKind::Block(b) => collect_block(b, calls, has_try),
                // Lambda bodies are escape boundaries (like
                // named functions): calls and `?` inside them
                // are consumed at the lambda's own landing,
                // not attributed to the enclosing function.
                ExprKind::Lambda(_) => {}
                ExprKind::Int(_)
                | ExprKind::Float(_)
                | ExprKind::Bool(_)
                | ExprKind::Str(_)
                | ExprKind::Nil
                | ExprKind::Path(_) => {}
            }
        }
        fn collect_block(b: &Block, calls: &mut Vec<(String, Span)>, has_try: &mut bool) {
            for stmt in &b.stmts {
                match stmt {
                    Stmt::Let { value, .. } => collect_expr(value, calls, has_try),
                    Stmt::Assign { target, value, .. } => {
                        collect_expr(target, calls, has_try);
                        collect_expr(value, calls, has_try);
                    }
                    Stmt::Expr(e) => collect_expr(e, calls, has_try),
                    Stmt::Return { value, .. } => {
                        if let Some(v) = value {
                            collect_expr(v, calls, has_try);
                        }
                    }
                    Stmt::While { cond, body, .. } => {
                        collect_expr(cond, calls, has_try);
                        collect_block(body, calls, has_try);
                    }
                    Stmt::For { iter, body, .. } => {
                        collect_expr(iter, calls, has_try);
                        collect_block(body, calls, has_try);
                    }
                    Stmt::Break(_) | Stmt::Continue(_) => {}
                }
            }
            if let Some(tail) = &b.tail {
                collect_expr(tail, calls, has_try);
            }
        }
        if matches!(entry, Entry::BootOnly { .. }) {
            // Nothing executes; preserve the BootOnly diagnostic.
            return Ok(());
        }
        struct FnInfo {
            ret: Option<STy>,
            contract_try: bool,
            contract_calls: Vec<(String, Span)>,
            body_calls: Vec<(String, Span)>,
            has_ensures: bool,
        }
        let mut infos: BTreeMap<String, FnInfo> = BTreeMap::new();
        for item in &program.items {
            let Item::Fn(decl) = item else { continue };
            let ret = self
                .checked
                .functions
                .get(&decl.name)
                .and_then(|sig| subset_ty(&sig.ret));
            let mut contract_calls: Vec<(String, Span)> = Vec::new();
            let mut contract_try = false;
            for cond in decl.requires.iter().chain(decl.ensures.iter()) {
                collect_expr(cond, &mut contract_calls, &mut contract_try);
            }
            let mut body_calls: Vec<(String, Span)> = Vec::new();
            let mut body_try = false;
            collect_block(&decl.body, &mut body_calls, &mut body_try);
            infos.insert(
                decl.name.clone(),
                FnInfo {
                    ret,
                    contract_try,
                    contract_calls,
                    body_calls,
                    has_ensures: !decl.ensures.is_empty(),
                },
            );
        }
        // Escape types that can exit each function at fn level
        // (bypassing its boundary): its own contract-`?` type,
        // plus those of contract-context callees, transitively.
        let mut exits: BTreeMap<String, Vec<STy>> = BTreeMap::new();
        for (name, info) in &infos {
            if info.contract_try
                && let Some(ret) = &info.ret
            {
                exits.entry(name.clone()).or_default().push(ret.clone());
            }
        }
        loop {
            let mut changed = false;
            for (name, info) in &infos {
                let callees: Vec<String> =
                    info.contract_calls.iter().map(|(c, _)| c.clone()).collect();
                for callee in callees {
                    let Some(src) = exits.get(&callee).cloned() else {
                        continue;
                    };
                    let dst = exits.entry(name.clone()).or_default();
                    for v in src {
                        if !dst.contains(&v) {
                            dst.push(v);
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let is_entry_main = matches!(entry, Entry::Main);
        for (name, info) in &infos {
            // Entry main's own contracts: any direct escape out
            // of them is a host-edge E0608 in the tree walker,
            // unreachable natively — reject statically.
            if is_entry_main && name == "main" {
                for (callee, span) in &info.contract_calls {
                    if exits.get(callee).is_some_and(|v| !v.is_empty()) {
                        return Err(e0705(
                            format!(
                                "native backend does not support contract `?` escape from `{callee}` propagating through the contracts of `main`"
                            ),
                            *span,
                        ));
                    }
                }
            }
            for (callee, span) in &info.body_calls {
                let Some(vs) = exits.get(callee) else {
                    continue;
                };
                for v in vs {
                    if is_entry_main && name == "main" {
                        // Consumed as main's return value and
                        // discarded by the host — exact unless
                        // main has `ensures` that must run on it.
                        if info.has_ensures {
                            return Err(e0705(
                                format!(
                                    "native backend does not support contract `?` escape from `{callee}` reaching `ensures` of `main`"
                                ),
                                *span,
                            ));
                        }
                        continue;
                    }
                    if info.ret.as_ref() != Some(v) {
                        return Err(e0705(
                            format!(
                                "native backend does not support contract `?` escape from `{callee}` reaching a caller returning a different type (`{name}`)"
                            ),
                            *span,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn generate(&self, program: &Program, policy: &Policy, entry: &Entry) -> Result<String, Trap> {
        self.check_direct_escapes(program, entry)?;
        let mut out = String::new();
        out.push_str(PRELUDE_HEAD);
        for name in &self.globals_order {
            let ty = self.globals_ty[name].clone();
            out.push_str(&format!("    g_{}: {},\n", rust_ident(name), ty.rust()));
        }
        let prelude_tail = PRELUDE_TAIL
            .replace("__MG_E0701__", &format!("\"{E0701}\""))
            .replace("__MG_E0601__", &format!("\"{E0601}\""))
            .replace("__MG_E0602__", &format!("\"{E0602}\""))
            .replace("__MG_E0702__", &format!("\"{E0702}\""))
            .replace("__MG_E0401__", &format!("\"{E0401}\""))
            .replace("__MG_E0704__", &format!("\"{E0704}\""))
            .replace("__MG_E0703__", &format!("\"{E0703}\""))
            .replace("__MG_E0611__", &format!("\"{E0611}\""))
            .replace("__MG_E0607__", &format!("\"{E0607}\""))
            .replace("__MG_E0601__", &format!("\"{E0601}\""));
        out.push_str(&prelude_tail);
        out.push_str(&map_helpers_text());
        // User functions.
        for item in &program.items {
            if let Item::Fn(decl) = item {
                out.push_str(&self.gen_function(decl)?);
                out.push('\n');
            }
        }
        // Selected test function (only the entry test is compiled).
        let entry_ret: STy = match entry {
            Entry::Main => {
                if let Some(sig) = self.checked.functions.get("main") {
                    subset_ty(&sig.ret).expect("validated above")
                } else {
                    unreachable!("BootOnly handles missing main")
                }
            }
            Entry::Test(name) => {
                let decl = program.items.iter().find_map(|item| match item {
                    Item::Test(t) if &t.name == name => Some(t),
                    _ => None,
                });
                match decl {
                    Some(decl) => {
                        out.push_str(&self.gen_test_function(decl)?);
                        out.push('\n');
                    }
                    None => {
                        return Err(e0705(
                            format!("test `{name}` not found in program items"),
                            Span::point(0),
                        ));
                    }
                }
                STy::Nil
            }
            Entry::BootOnly { .. } => STy::Nil,
        };
        // mg_program: global initializers in order, then entry.
        out.push_str(&format!(
            "fn mg_program(st: &mut State) -> R<{}> {{\n",
            entry_ret.rust()
        ));
        {
            let mut fg = FnGen {
                g: self,
                scopes: vec![BTreeMap::new()],
                loop_labels: Vec::new(),
                expect: None,
                ret: STy::Nil,
                counter: 0,
                str_pat_guards: Vec::new(),
            };
            for item in &program.items {
                if let Item::Global(decl) = item {
                    fg.expect = self.globals_ty.get(&decl.name).cloned();
                    let (expr, _ty) = fg.gen_expr(
                        &decl.value,
                        Ctx {
                            stmt_pos: false,
                            breakable: false,
                            in_contract: false,
                        },
                    )?;
                    fg.expect = None;
                    out.push_str(&format!(
                        "    st.g_{} = {};\n",
                        rust_ident(&decl.name),
                        expr
                    ));
                }
            }
        }
        match entry {
            Entry::Main => {
                out.push_str("    mgh_enter(st, 0, 0)?;\n");
                out.push_str("    let mg_r = mgf_main(st);\n    st.depth -= 1;\n    mg_r\n");
            }
            Entry::Test(name) => {
                let idx = program
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        Item::Test(t) => Some(t.name.clone()),
                        _ => None,
                    })
                    .position(|n| &n == name)
                    .expect("test exists (checked by caller)");
                out.push_str(&format!("    mgf_test_{idx}(st)\n"));
            }
            Entry::BootOnly {
                code,
                message,
                help,
            } => {
                // Protocol fields are \x1f-separated: sanitize any
                // caller-controlled text (e.g. a library test name)
                // so it cannot forge or break protocol fields.
                let clean = |s: &str| -> String {
                    s.chars()
                        .map(|c| {
                            if c == '\u{1f}' || c == '\n' || c == '\r' {
                                ' '
                            } else {
                                c
                            }
                        })
                        .collect()
                };
                let message = clean(message);
                let help_expr = match help {
                    Some(h) => format!("Some({:?}.to_string())", clean(h)),
                    None => "None".to_string(),
                };
                out.push_str(&format!(
                    "    Err(MgTrap::coded({code:?}, {message:?}, usize::MAX, usize::MAX, {help_expr}))\n"
                ));
            }
        }
        out.push_str("}\n");
        out.push_str(&self.structs_text());
        out.push_str(&self.enums_text());
        out.push_str(&self.helpers_text());
        out.push_str(&self.lambda_text()?);
        out.push_str(&self.sizes_text());
        out.push_str(&self.widenings_text());
        // main(): state init, run, protocol report.
        // The program runs on a worker thread with a large
        // stack: dropping a deeply nested value (a recursive
        // enum chain) recurses in Rust drop glue, and the tree
        // walker survives depths (100k+) that overflow the
        // default 8 MiB main-thread stack. The traversals that
        // can be iterative are (the walkers); this bounds the
        // rest (value drops, widening rebuilds). Spawn failure
        // falls back to running inline.
        out.push_str("fn main() {\n    match std::thread::Builder::new().stack_size(536870912).spawn(mg_main_inner) { Ok(mg_h) => { if mg_h.join().is_err() { std::process::exit(101); } } Err(_) => { mg_main_inner(); } }\n}\nfn mg_main_inner() {\n");
        out.push_str("    let mut st = State {\n");
        out.push_str("        steps: 0,\n        depth: 0,\n");
        out.push_str(&format!("        max_steps: {},\n", policy.max_steps));
        out.push_str(&format!("        max_depth: {},\n", policy.max_depth));
        out.push_str("        alloc_bytes: 0,\n");
        out.push_str(&format!(
            "        max_alloc_bytes: {},\n",
            policy.max_alloc_bytes
        ));
        out.push_str(&format!(
            "        allow_io: {},\n",
            policy.allowed_effects.contains(&Effect::Io)
        ));
        out.push_str(&format!(
            "        allow_fs: {},\n",
            policy.allowed_effects.contains(&Effect::Fs)
        ));
        out.push_str(&format!(
            "        fs_root: {:?}.to_string(),\n",
            policy.fs_root.display().to_string()
        ));
        out.push_str(&format!(
            "        allow_time: {},\n",
            policy.allowed_effects.contains(&Effect::Time)
        ));
        out.push_str(&format!(
            "        allow_rand: {},\n",
            policy.allowed_effects.contains(&Effect::Rand)
        ));
        out.push_str(&format!(
            "        rng_state: {}u64,\n",
            if policy.seed == 0 { 1 } else { policy.seed }
        ));
        out.push_str("        out: BufWriter::new(std::io::stdout()),\n");
        for name in &self.globals_order {
            let ty = self.globals_ty[name].clone();
            out.push_str(&format!(
                "        g_{}: {},\n",
                rust_ident(name),
                ty.default_expr_with(&self.enums, &self.fn_dummies())
            ));
        }
        out.push_str("    };\n");
        out.push_str("    let mg_result = mg_program(&mut st);\n");
        out.push_str("    let _ = st.out.flush();\n");
        out.push_str("    match mg_result {\n");
        // Ok-arm body (without the `Ok(mg_v) =>` prefix) is reused
        // for the escape-downcast success path below.
        let ok_body: String = match entry_ret {
            STy::Int => "eprintln!(\"MAGILINGUA_OK\\u{1f}Int\\u{1f}{}\", mg_v);".to_string(),
            STy::Bool => "eprintln!(\"MAGILINGUA_OK\\u{1f}Bool\\u{1f}{}\", mg_v);".to_string(),
            _ => "eprintln!(\"MAGILINGUA_OK\\u{1f}Nil\\u{1f}\");".to_string(),
        };
        let ok_bind = if matches!(entry_ret, STy::Int | STy::Bool) {
            "mg_v"
        } else {
            "_"
        };
        out.push_str(&format!("        Ok({ok_bind}) => {{ {ok_body} }}\n"));
        match entry {
            Entry::Test(_) => {
                // Test-body escapes are successes (tree: Return
                // in a test body is a pass).
                out.push_str("        Err(mg_t) => { if mg_t.esc.is_some() { eprintln!(\"MAGILINGUA_OK\\u{1f}Nil\\u{1f}\"); } else { mgh_emit_trap(&mg_t); std::process::exit(1); } }\n");
            }
            Entry::Main => {
                // An escape reaching the entry boundary with a
                // value of main's own return type is main's
                // result. Mismatched escapes are discarded: the
                // tree walker consumes any escape arising in
                // main's body as main's return value, which the
                // host discards. Escapes from main's own
                // contracts cannot reach here (checker E0314/
                // E0308 forbid `?` there; contract calls into
                // contract-`?` functions are rejected statically
                // in `check_direct_escapes`).
                let downcast_body = match entry_ret {
                    STy::Int => {
                        "eprintln!(\"MAGILINGUA_OK\\u{1f}Int\\u{1f}{}\", *mg_b);".to_string()
                    }
                    STy::Bool => {
                        "eprintln!(\"MAGILINGUA_OK\\u{1f}Bool\\u{1f}{}\", *mg_b);".to_string()
                    }
                    _ => "eprintln!(\"MAGILINGUA_OK\\u{1f}Nil\\u{1f}\");".to_string(),
                };
                out.push_str(&format!(
                    "        Err(mg_t) => {{ if let Some(mg_e) = mg_t.esc {{ match mg_e.downcast::<{}>() {{ Ok(mg_b) => {{ {downcast_body} }} Err(_) => {{ eprintln!(\"MAGILINGUA_OK\\u{{1f}}Nil\\u{{1f}}\"); }} }} }} else {{ mgh_emit_trap(&mg_t); std::process::exit(1); }} }}\n",
                    entry_ret.rust()
                ));
            }
            Entry::BootOnly { .. } => {
                out.push_str(
                    "        Err(mg_t) => { mgh_emit_trap(&mg_t); std::process::exit(1); }\n",
                );
            }
        }
        out.push_str("    }\n");
        out.push_str("}\n");
        Ok(out)
    }

    fn gen_function(&self, decl: &FnDecl) -> Result<String, Trap> {
        let sig = self.checked.functions.get(&decl.name).ok_or_else(|| {
            e0705(
                format!(
                    "native backend: missing checked signature for `{}`",
                    decl.name
                ),
                decl.span,
            )
        })?;
        let ret = subset_ty(&sig.ret).expect("validated above");
        let params: Vec<(String, STy)> = sig
            .params
            .iter()
            .map(|(pname, pty, _)| (pname.clone(), subset_ty(pty).expect("validated above")))
            .collect();
        self.gen_fn_core(
            &format!("mgf_{}", rust_ident(&decl.name)),
            &decl.name,
            &params,
            &ret,
            &decl.requires,
            &decl.ensures,
            &decl.body,
            None,
            &[],
            &[],
        )
    }

    /// Shared body generation for named functions and
    /// lambda sites: params string from `params`,
    /// `prelude_binds` bound before them in scope 0,
    /// `extra_first` an optional leading parameter (the
    /// capture struct for lambdas), `prelude_lets` emitted
    /// verbatim after the signature line.
    #[allow(clippy::too_many_arguments)]
    fn gen_fn_core(
        &self,
        rust_name: &str,
        display_name: &str,
        params: &[(String, STy)],
        ret: &STy,
        requires: &[Expr],
        ensures: &[Expr],
        body: &Block,
        extra_first: Option<&str>,
        prelude_binds: &[(String, STy)],
        prelude_lets: &[String],
    ) -> Result<String, Trap> {
        for (_, sty) in params {
            self.register_fn_sigs(sty);
        }
        self.register_fn_sigs(ret);
        let mut fg = FnGen {
            g: self,
            scopes: vec![BTreeMap::new()],
            ret: ret.clone(),
            loop_labels: Vec::new(),
            expect: None,
            counter: 0,
            str_pat_guards: Vec::new(),
        };
        for (bname, bty) in prelude_binds {
            fg.bind(bname, bty.clone());
        }
        let mut params_str = String::from("st: &mut State");
        if let Some(extra) = extra_first {
            params_str.push_str(&format!(", {extra}"));
        }
        for (pname, sty) in params {
            fg.bind(pname, sty.clone());
            params_str.push_str(&format!(", v_{pname}: {}", sty.rust()));
        }
        let mut out = format!("fn {rust_name}( {} ) -> R<{}> {{\n", params_str, ret.rust());
        for line in prelude_lets {
            out.push_str(line);
        }
        // Requires (before body; scopes[0] holds params).
        for condition in requires {
            let (cond, ty) = fg.gen_expr(
                condition,
                Ctx {
                    stmt_pos: false,
                    breakable: false,
                    in_contract: true,
                },
            )?;
            if ty != STy::Bool {
                return Err(e0705(
                    "native backend: `requires` condition is not Bool".to_string(),
                    condition.span,
                ));
            }
            out.push_str(&format!(
                "    if !({cond}) {{ return Err(MgTrap::coded({E0501:?}, {msg:?}, {}, {}, None)); }}\n",
                condition.span.start,
                condition.span.end,
                msg = format!("`requires` of `{}` evaluated to false", display_name),
            ));
        }
        // Body as an immediately-invoked closure returning
        // R<Ret>: Magilingua `return` statements become closure
        // returns, so ensures below run on the produced value
        // (and are skipped on trap propagation), exactly like
        // the tree walker's Control::Return unwrapping.
        // Body stmts and tail share one scope (the tail is
        // generated before the scope pops).
        fg.scopes.push(BTreeMap::new());
        let mut body_stmts = String::new();
        for stmt in &body.stmts {
            body_stmts.push_str(&fg.gen_stmt(
                stmt,
                Ctx {
                    stmt_pos: true,
                    breakable: false,
                    in_contract: false,
                },
            )?);
            body_stmts.push('\n');
        }
        out.push_str(&format!(
            "    let mg_result = (|| -> R<{}> {{\n",
            ret.rust()
        ));
        out.push_str(&body_stmts);
        match &body.tail {
            Some(tail) => {
                fg.expect = Some(ret.clone());
                let (e, ty) = fg.gen_expr(
                    tail,
                    Ctx {
                        stmt_pos: true,
                        breakable: false,
                        in_contract: false,
                    },
                )?;
                if ty != *ret && ty != STy::Never {
                    return Err(e0705(
                        format!(
                            "native backend: body of `{}` does not produce its declared type",
                            display_name
                        ),
                        tail.span,
                    ));
                }
                out.push_str(&format!("    Ok({e})\n"));
            }
            None => {
                if *ret == STy::Nil {
                    out.push_str("    Ok(())\n");
                } else {
                    out.push_str(
                        &format!("    return Err(MgTrap::coded({E0606:?}, \"unreachable native result\", 0, 0, None));\n"),
                    );
                }
            }
        }
        out.push_str("    })();\n");
        fg.scopes.pop();
        out.push_str(&format!(
            "    let v_result = match mg_result {{ Ok(mg_v) => mg_v, Err(mg_t) => {{ if let Some(mg_e) = mg_t.esc {{ match mg_e.downcast::<{}>() {{ Ok(mg_b) => *mg_b, Err(mg_e2) => return Err(MgTrap {{ code: mg_t.code, message: mg_t.message, start: mg_t.start, end: mg_t.end, help: mg_t.help, esc: Some(mg_e2) }}) }} }} else {{ return Err(mg_t); }} }} }};\n",
            ret.rust()
        ));
        if ensures.is_empty() {
            out.push_str("    Ok(v_result)\n");
        } else {
            fg.scopes.push(BTreeMap::new());
            fg.bind("result", ret.clone());
            for condition in ensures {
                let (cond, ty) = fg.gen_expr(
                    condition,
                    Ctx {
                        stmt_pos: false,
                        breakable: false,
                        in_contract: true,
                    },
                )?;
                if ty != STy::Bool {
                    return Err(e0705(
                        "native backend: `ensures` condition is not Bool".to_string(),
                        condition.span,
                    ));
                }
                out.push_str(&format!(
                    "    if !({cond}) {{ return Err(MgTrap::coded({E0502:?}, {msg:?}, {}, {}, None)); }}\n",
                    condition.span.start,
                    condition.span.end,
                    msg = format!("`ensures` of `{}` evaluated to false", display_name),
                ));
            }
            fg.scopes.pop();
            out.push_str("    Ok(v_result)\n");
        }
        out.push_str("}\n");
        Ok(out)
    }

    /// Record every `fn` signature type inside `ty` (for
    /// `MgFn_<sig>` enum emission, including zero-site sigs
    /// that appear only in annotations).
    fn register_fn_sigs(&self, ty: &STy) {
        fn walk(ty: &STy, acc: &mut BTreeSet<STy>) {
            match ty {
                STy::Fn { params, ret, .. } => {
                    acc.insert(ty.clone());
                    for param in params {
                        walk(param, acc);
                    }
                    walk(ret, acc);
                }
                STy::List(e) | STy::Option(e) => walk(e, acc),
                STy::Map(k, v) => {
                    walk(k, acc);
                    walk(v, acc);
                }
                STy::Record(fields) => {
                    for (_, f) in fields {
                        walk(f, acc);
                    }
                }
                STy::Result(o, e) => {
                    walk(o, acc);
                    walk(e, acc);
                }
                _ => {}
            }
        }
        let mut acc = BTreeSet::new();
        walk(ty, &mut acc);
        self.fn_sigs.borrow_mut().extend(acc);
    }

    /// Site indices whose signature matches `sig` on
    /// parameters+result (effects do not affect dispatch).
    fn lambda_sites_for_sig(&self, sig: &STy) -> Vec<usize> {
        let (params, ret) = match sig {
            STy::Fn { params, ret, .. } => (params, ret),
            _ => return Vec::new(),
        };
        self.lambda_sites
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, site)| match &site.sig {
                Some(STy::Fn {
                    params: sp,
                    ret: sr,
                    ..
                }) => sp == params && sr == ret,
                _ => false,
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Dummy closure defaults per `fn` signature tag:
    /// registers one panic-bodied dummy site per signature
    /// reachable from globals (plus already-registered
    /// sigs) and returns each sig's constructor expression.
    /// Dummies exist only to give the startup State literal
    /// a finite value for `fn`-typed globals; initializers
    /// overwrite them before any user code runs, and a
    /// global initializer cannot observe its own dummy
    /// (checker rejects self-reference). Built once,
    /// lazily; `lambda_text` invokes it before emitting
    /// site functions so dummy sites are included.
    fn fn_dummies(&self) -> BTreeMap<String, String> {
        if let Some(map) = self.fn_dummy_exprs.borrow().as_ref() {
            return map.clone();
        }
        for ty in self.globals_ty.values() {
            self.register_fn_sigs(ty);
        }
        let sigs: Vec<STy> = self.fn_sigs.borrow().iter().cloned().collect();
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for sig in sigs {
            let tag = helper_tag(&sig);
            if map.contains_key(&tag) {
                continue;
            }
            let idx = {
                let mut reg = self.lambda_sites.borrow_mut();
                let idx = reg.len();
                reg.push(dummy_lambda_site(sig.clone()));
                idx
            };
            map.insert(
                tag.clone(),
                format!(
                    "std::rc::Rc::new(MgFn_{tag}::Site{idx}(std::rc::Rc::new({} {{}})))",
                    cap_struct_name(idx)
                ),
            );
        }
        *self.fn_dummy_exprs.borrow_mut() = Some(map.clone());
        map
    }

    fn gen_lambda_fn(&self, site_idx: usize, site: &LambdaSite) -> Result<String, Trap> {
        let Some(STy::Fn {
            params: param_tys,
            ret,
            ..
        }) = &site.sig
        else {
            return Err(e0705(
                "native backend: lambda type outside the native subset".to_string(),
                site.decl.span,
            ));
        };
        let sig_params: Vec<(String, STy)> = site
            .decl
            .params
            .iter()
            .zip(param_tys.iter())
            .map(|(p, t)| (p.name.clone(), t.clone()))
            .collect();
        let captures = site.captures_list();
        let prelude_lets: Vec<String> = captures
            .iter()
            .map(|(name, _)| format!("    let mut v_{name} = mg_cap.f_{name}.clone();\n"))
            .collect();
        self.gen_fn_core(
            &format!("mgf_lambda_{site_idx}"),
            "lambda",
            &sig_params,
            ret,
            &[],
            &[],
            &site.decl.body,
            Some(&format!("mg_cap: &{}", cap_struct_name(site_idx))),
            &captures,
            &prelude_lets,
        )
    }

    /// Capture structs, per-signature dispatch enums, and
    /// per-site body functions for every lambda site.
    /// Emitted before `sizes_text` so walker arms enumerate
    /// the final site registry.
    fn lambda_text(&self) -> Result<String, Trap> {
        // Register dummy sites for fn-typed globals first
        // (they are generated with every other site below).
        let _ = self.fn_dummies();
        // Generate site bodies first (re-reading each site
        // fresh: nested sites' captures fill during their
        // enclosing site's generation), then emit capture
        // structs and dispatch enums from the final registry.
        let mut site_fns: Vec<String> = Vec::new();
        let mut index = 0;
        while index < self.lambda_sites.borrow().len() {
            let site = self.lambda_sites.borrow()[index].clone();
            site_fns.push(self.gen_lambda_fn(index, &site)?);
            index += 1;
        }
        let sites: Vec<LambdaSite> = self.lambda_sites.borrow().clone();
        let sigs: BTreeSet<STy> = self.fn_sigs.borrow().clone();
        if sites.is_empty() && sigs.is_empty() {
            return Ok(String::new());
        }
        let mut out = String::new();
        for (index, site) in sites.iter().enumerate() {
            let fields: Vec<String> = site
                .captures_list()
                .iter()
                .map(|(name, ty)| format!("f_{name}: {}", ty.rust()))
                .collect();
            out.push_str(&format!(
                "#[derive(Clone, PartialEq)]\nstruct {} {{ {} }}\n",
                cap_struct_name(index),
                fields.join(", ")
            ));
        }
        for sig in &sigs {
            let tag = helper_tag(sig);
            let variants: Vec<String> = sites
                .iter()
                .enumerate()
                .filter(|(_, site)| match &site.sig {
                    Some(STy::Fn {
                        params: sp,
                        ret: sr,
                        ..
                    }) => match sig {
                        STy::Fn {
                            params: gp,
                            ret: gr,
                            ..
                        } => sp == gp && sr == gr,
                        _ => false,
                    },
                    _ => false,
                })
                .map(|(index, _)| format!("Site{index}(std::rc::Rc<{}>)", cap_struct_name(index)))
                .collect();
            out.push_str(&format!(
                "#[derive(Clone, PartialEq)]\nenum MgFn_{tag} {{ {} }}\n",
                variants.join(", ")
            ));
        }
        for site_fn in &site_fns {
            out.push_str(site_fn);
        }
        Ok(out)
    }

    fn gen_test_function(&self, decl: &TestDecl) -> Result<String, Trap> {
        let idx = self
            .checked
            .tests
            .iter()
            .position(|t| t.name == decl.name)
            .expect("test in checked");
        let mut fg = FnGen {
            g: self,
            scopes: vec![BTreeMap::new()],
            ret: STy::Nil,
            loop_labels: Vec::new(),
            expect: None,
            counter: 0,
            str_pat_guards: Vec::new(),
        };
        let mut out = format!("fn mgf_test_{idx}(st: &mut State) -> R<()> {{\n");
        let body = fg.gen_block_stmts(
            &decl.body,
            Ctx {
                stmt_pos: true,
                breakable: false,
                in_contract: false,
            },
            true,
        )?;
        out.push_str(&body);
        out.push_str("    Ok(())\n}\n");
        Ok(out)
    }
}

impl<'a> FnGen<'a> {
    fn fresh(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("mg_{prefix}{}", self.counter)
    }

    fn bind(&mut self, name: &str, ty: STy) {
        self.scopes
            .last_mut()
            .expect("scope")
            .insert(name.to_string(), ty);
    }

    fn lookup(&self, name: &str) -> Option<STy> {
        for scope in self.scopes.iter().rev() {
            if let Some(ty) = scope.get(name) {
                return Some(ty.clone());
            }
        }
        None
    }

    fn unsupported(&self, what: &str, span: Span) -> Trap {
        e0705(format!("native backend does not support {what}"), span)
    }
}

impl<'a> FnGen<'a> {
    fn float_lit(v: f64) -> String {
        if v.is_nan() {
            "f64::NAN".to_string()
        } else if v == f64::INFINITY {
            "f64::INFINITY".to_string()
        } else if v == f64::NEG_INFINITY {
            "f64::NEG_INFINITY".to_string()
        } else {
            format!("{v:?}")
        }
    }

    fn int_lit(v: i64) -> String {
        if v == i64::MIN {
            "i64::MIN".to_string()
        } else {
            format!("{v}i64")
        }
    }

    fn gen_block_value(&mut self, block: &Block, ctx: Ctx) -> Result<(String, STy), Trap> {
        let inner_breakable = ctx.breakable && ctx.stmt_pos;
        self.scopes.push(BTreeMap::new());
        let mut stmts = String::new();
        for stmt in &block.stmts {
            stmts.push_str(&self.gen_stmt(
                stmt,
                Ctx {
                    stmt_pos: true,
                    breakable: inner_breakable,
                    in_contract: ctx.in_contract,
                },
            )?);
            stmts.push('\n');
        }
        let (tail, ty) = match &block.tail {
            Some(tail) => self.gen_expr(
                tail,
                Ctx {
                    stmt_pos: true,
                    breakable: inner_breakable,
                    in_contract: ctx.in_contract,
                },
            )?,
            None => {
                let diverging = block
                    .stmts
                    .iter()
                    .any(|s| matches!(s, Stmt::Return { .. } | Stmt::Break(_) | Stmt::Continue(_)));
                (
                    if diverging {
                        String::new()
                    } else {
                        "()".to_string()
                    },
                    if diverging { STy::Never } else { STy::Nil },
                )
            }
        };
        self.scopes.pop();
        Ok((format!("{{ {stmts}{tail} }}"), ty))
    }

    fn gen_block_stmts(
        &mut self,
        block: &Block,
        ctx: Ctx,
        discard_tail: bool,
    ) -> Result<String, Trap> {
        self.scopes.push(BTreeMap::new());
        let mut out = String::new();
        for stmt in &block.stmts {
            out.push_str(&self.gen_stmt(stmt, ctx)?);
            out.push('\n');
        }
        if discard_tail && let Some(tail) = &block.tail {
            let (e, _ty) = self.gen_expr(tail, ctx)?;
            out.push_str(&format!("let _ = {e};\n"));
        }
        self.scopes.pop();
        Ok(out)
    }

    fn gen_stmt(&mut self, stmt: &Stmt, ctx: Ctx) -> Result<String, Trap> {
        let operand_ctx = Ctx {
            stmt_pos: false,
            breakable: false,
            in_contract: ctx.in_contract,
        };
        match stmt {
            Stmt::Let {
                name,
                value,
                span,
                ty: decl_ty,
                ..
            } => {
                let saved_expect = self.expect.take();
                if let Some(ann) = decl_ty {
                    self.expect = typeexpr_to_sty(ann, self.g.checked);
                    if let Some(sty) = &self.expect {
                        self.g.register(sty)?;
                    }
                }
                let (e, ty) = self.gen_expr(value, operand_ctx)?;
                self.expect = saved_expect;
                let out = if ty == STy::Never {
                    format!("let mut v_{name} = {e};")
                } else {
                    format!("let mut v_{name}: {} = {e};", ty.rust())
                };
                self.bind(name, ty);
                let _ = span;
                Ok(out)
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                // Empty-list values borrow the target's type as
                // their element hint (compile-time only; the
                // emitted evaluation order is unchanged).
                let saved_expect = self.expect.take();
                if let ExprKind::Path(path) = &target.kind
                    && path.len() == 1
                {
                    self.expect = self
                        .lookup(&path[0])
                        .or_else(|| self.g.globals_ty.get(&path[0]).cloned());
                }
                // Index targets: learn the indexed value type
                // first (codegen only) so empty-collection
                // values adopt it via expect; the emitted
                // evaluation order is unchanged.
                let index_pre: Option<(String, STy, String, STy)> = match &target.kind {
                    ExprKind::Index(base, index) => {
                        let (be, bt) = self.gen_expr(base, operand_ctx)?;
                        let (ie, ity) = self.gen_expr(index, operand_ctx)?;
                        Some((be, bt, ie, ity))
                    }
                    _ => None,
                };
                if let Some((_, bt, _, _)) = &index_pre {
                    self.expect = match bt {
                        STy::Map(_, v) => Some((**v).clone()),
                        STy::List(e) => Some((**e).clone()),
                        _ => None,
                    };
                }
                let guided = self.gen_expr(value, operand_ctx);
                self.expect = saved_expect;
                let (e, ty) = guided?;
                if let ExprKind::Index(base, index) = &target.kind {
                    let (be, bt, ie, ity) = index_pre.expect("pre-generated above");
                    if let STy::Map(kty, vty) = &bt {
                        if ty != **vty && ty != STy::Never {
                            return Err(self.unsupported("assignment of a mismatched type", *span));
                        }
                        if ity != **kty {
                            return Err(
                                self.unsupported("map index of mismatched type", index.span)
                            );
                        }
                        let vt = self.fresh("v");
                        let bt2 = self.fresh("b");
                        let it2 = self.fresh("i");
                        let charge = Self::key_charge_expr(kty, &it2);
                        let wrap = Self::key_wrap(kty, &it2, index.span);
                        return Ok(format!(
                            "{{ let {vt} = {e}; let {bt2} = {be}; let {it2} = {ie}; mgh_charge(st, {charge}, {}, {})?; {bt2}.borrow_mut().insert({wrap}, {vt}); }}",
                            index.span.start, index.span.end
                        ));
                    }
                    let elem = match &bt {
                        STy::List(elem) => (**elem).clone(),
                        _ => {
                            return Err(
                                self.unsupported("index assignment to a non-list value", base.span)
                            );
                        }
                    };
                    if ty != elem && ty != STy::Never {
                        return Err(self.unsupported("assignment of a mismatched type", *span));
                    }
                    if ity != STy::Int {
                        return Err(self.unsupported("non-Int list index", index.span));
                    }
                    let vt = self.fresh("v");
                    let bt2 = self.fresh("b");
                    let it2 = self.fresh("i");
                    return Ok(format!(
                        "{{ let {vt} = {e}; let {bt2} = {be}; let {it2} = {ie}; if {it2} < 0i64 || {it2} as usize >= {bt2}.borrow().len() {{ return Err(MgTrap::coded({E0603:?}, format!(\"list index {{}} out of bounds (length {{}})\", {it2}, {bt2}.borrow().len()), {}, {}, None)); }} {bt2}.borrow_mut()[{it2} as usize] = {vt}; }}",
                        target.span.start, target.span.end
                    ));
                }
                let ExprKind::Path(path) = &target.kind else {
                    return Err(self.unsupported("field assignment", target.span));
                };
                if path.len() != 1 {
                    return Err(self.unsupported("field assignment", target.span));
                }
                let name = &path[0];
                let place = if self.lookup(name).is_some() {
                    // Type must match the existing binding.
                    let existing = self.lookup(name).expect("checked above");
                    if ty != existing && ty != STy::Never {
                        return Err(self.unsupported("assignment of a mismatched type", *span));
                    }
                    format!("v_{name}")
                } else if let Some(gty) = self.g.globals_ty.get(name) {
                    if ty != *gty && ty != STy::Never {
                        return Err(self.unsupported("assignment of a mismatched type", *span));
                    }
                    format!("st.g_{}", rust_ident(name))
                } else {
                    return Err(self.unsupported("assignment to an unknown name", target.span));
                };
                Ok(format!("{place} = {e};"))
            }
            Stmt::Expr(expr) => {
                let saved_expect = self.expect.clone();
                if let Some(ph) = Self::empty_placeholder(expr) {
                    self.expect = Some(ph);
                }
                let guided = self.gen_expr(expr, ctx);
                self.expect = saved_expect;
                let (e, _ty) = guided?;
                Ok(format!("{e};"))
            }
            Stmt::Return { value, span } => {
                if ctx.in_contract {
                    return Err(self.unsupported("`return` in a contract condition", *span));
                }
                match value {
                    Some(expr) => {
                        let saved_expect = self.expect.replace(self.ret.clone());
                        let guided = self.gen_expr(expr, operand_ctx);
                        self.expect = saved_expect;
                        let (e, ty) = guided?;
                        if ty != self.ret && ty != STy::Never {
                            return Err(self.unsupported(
                                "returning a value outside the native subset types",
                                *span,
                            ));
                        }
                        Ok(format!("return Ok({e});"))
                    }
                    None => {
                        if self.ret != STy::Nil {
                            return Err(
                                self.unsupported("bare return in a non-Nil function", *span)
                            );
                        }
                        Ok("return Ok(());".to_string())
                    }
                }
            }
            Stmt::While { cond, body, span } => {
                let (c, cty) = self.gen_expr(cond, operand_ctx)?;
                if cty != STy::Bool {
                    return Err(self.unsupported("non-Bool while condition", cond.span));
                }
                self.loop_labels.push((String::new(), String::new()));
                let body_stmts = self.gen_block_stmts(
                    body,
                    Ctx {
                        stmt_pos: true,
                        breakable: true,
                        in_contract: ctx.in_contract,
                    },
                    true,
                );
                self.loop_labels.pop();
                let body_stmts = body_stmts?;
                let _ = span;
                Ok(format!(
                    "loop {{ mgh_tick(st, {}, {})?; if !({c}) {{ break; }} {body_stmts} }}",
                    cond.span.start, cond.span.end
                ))
            }
            Stmt::For {
                name, iter, body, ..
            } => {
                if !Self::is_lazy_range_call(iter) {
                    return self.gen_for_materialized(name, iter, body, ctx);
                }
                let (low, high) = self.lazy_range_bounds(iter)?;
                let n = self.counter;
                self.counter += 1;
                self.scopes.push(BTreeMap::new());
                self.bind(name, STy::Int);
                self.loop_labels
                    .push((format!("'mg_outer_{n}"), format!("'mg_body_{n}")));
                let body_stmts = self.gen_block_stmts(
                    body,
                    Ctx {
                        stmt_pos: true,
                        breakable: true,
                        in_contract: ctx.in_contract,
                    },
                    true,
                );
                self.loop_labels.pop();
                self.scopes.pop();
                let body_stmts = body_stmts?;
                Ok(format!(
                    "let mut mg_cur_{n}: i64 = {low}; let mg_high_{n}: i64 = {high}; \
                     'mg_outer_{n}: loop {{ mgh_tick(st, {}, {})?; if !(mg_cur_{n} < mg_high_{n}) {{ break; }} \
                     let mut v_{name}: i64 = mg_cur_{n}; \
                     'mg_body_{n}: loop {{ {body_stmts} break 'mg_body_{n}; }} \
                     mg_cur_{n} = mgh_add(st, mg_cur_{n}, 1i64, {}, {})?; }}",
                    iter.span.start, iter.span.end, iter.span.start, iter.span.end,
                ))
            }
            Stmt::Break(span) => {
                if ctx.in_contract {
                    return Err(self.unsupported("`break` in a contract condition", *span));
                }
                if !ctx.breakable {
                    return Err(self
                        .unsupported("`break` inside a nested expression (native subset)", *span));
                }
                let label = self
                    .loop_labels
                    .last()
                    .map(|(b, _)| b.as_str())
                    .unwrap_or("");
                Ok(if label.is_empty() {
                    "break;".to_string()
                } else {
                    format!("break {label};")
                })
            }
            Stmt::Continue(span) => {
                if ctx.in_contract {
                    return Err(self.unsupported("`continue` in a contract condition", *span));
                }
                if !ctx.breakable {
                    return Err(self.unsupported(
                        "`continue` inside a nested expression (native subset)",
                        *span,
                    ));
                }
                let label = self
                    .loop_labels
                    .last()
                    .map(|(_, c)| c.as_str())
                    .unwrap_or("");
                // For-range bodies run inside a labeled inner
                // loop whose fallthrough is the increment:
                // `continue` must BREAK that inner loop (not
                // continue it, which would spin without ticking).
                Ok(if label.is_empty() {
                    "continue;".to_string()
                } else {
                    format!("break {label};")
                })
            }
        }
    }

    fn is_lazy_range_call(iter: &Expr) -> bool {
        let ExprKind::Call(callee, args) = &iter.kind else {
            return false;
        };
        let ExprKind::Path(path) = &callee.kind else {
            return false;
        };
        path.len() == 1
            && Builtin::lookup(&path[0]) == Some(Builtin::Range)
            && args.len() == 2
            && args.iter().all(|a| a.name.is_none())
    }

    fn gen_for_materialized(
        &mut self,
        name: &str,
        iter: &Expr,
        body: &Block,
        ctx: Ctx,
    ) -> Result<String, Trap> {
        let operand_ctx = Ctx {
            stmt_pos: false,
            breakable: false,
            in_contract: ctx.in_contract,
        };
        let (ie, ity) = self.gen_expr(iter, operand_ctx)?;
        let elem = match &ity {
            STy::List(elem) => (**elem).clone(),
            _ => {
                return Err(
                    self.unsupported("`for` over a non-list iterable (native subset)", iter.span)
                );
            }
        };
        let n = self.counter;
        self.counter += 1;
        let snap = self.fresh("snap");
        let idx = self.fresh("idx");
        self.scopes.push(BTreeMap::new());
        self.bind(name, elem);
        self.loop_labels
            .push((format!("'mg_outer_{n}"), format!("'mg_body_{n}")));
        let body_stmts = self.gen_block_stmts(
            body,
            Ctx {
                stmt_pos: true,
                breakable: true,
                in_contract: ctx.in_contract,
            },
            true,
        );
        self.loop_labels.pop();
        self.scopes.pop();
        let body_stmts = body_stmts?;
        Ok(format!(
            "{{ let {snap} = {ie}.borrow().clone(); let mut {idx}: usize = 0; \
             'mg_outer_{n}: loop {{ mgh_tick(st, {}, {})?; if {idx} >= {snap}.len() {{ break; }} \
             let mut v_{name} = {snap}[{idx}].clone(); \
             'mg_body_{n}: loop {{ {body_stmts} break 'mg_body_{n}; }} \
             {idx} += 1; }} }}",
            iter.span.start, iter.span.end
        ))
    }

    fn lazy_range_bounds(&mut self, iter: &Expr) -> Result<(String, String), Trap> {
        let operand_ctx = Ctx {
            stmt_pos: false,
            breakable: false,
            in_contract: false,
        };
        let ExprKind::Call(callee, args) = &iter.kind else {
            return Err(self.unsupported(
                "`for` over non-range iterables (native subset is lazy range only)",
                iter.span,
            ));
        };
        let ExprKind::Path(path) = &callee.kind else {
            return Err(self.unsupported("`for` over non-range iterables", iter.span));
        };
        if path.len() != 1
            || Builtin::lookup(&path[0]) != Some(Builtin::Range)
            || args.len() != 2
            || args.iter().any(|a| a.name.is_some())
        {
            return Err(self.unsupported(
                "`for` over non-range iterables (native subset is lazy range only)",
                iter.span,
            ));
        }
        let (low, lty) = self.gen_expr(&args[0].value, operand_ctx)?;
        let (high, hty) = self.gen_expr(&args[1].value, operand_ctx)?;
        if lty != STy::Int || hty != STy::Int {
            return Err(self.unsupported("non-Int range bounds", iter.span));
        }
        Ok((low, high))
    }

    fn gen_expr(&mut self, expr: &Expr, ctx: Ctx) -> Result<(String, STy), Trap> {
        let operand_ctx = Ctx {
            stmt_pos: false,
            breakable: false,
            in_contract: ctx.in_contract,
        };
        match &expr.kind {
            ExprKind::Int(v) => Ok((Self::int_lit(*v), STy::Int)),
            ExprKind::Float(v) => Ok((Self::float_lit(*v), STy::Float)),
            ExprKind::Bool(v) => Ok((v.to_string(), STy::Bool)),
            ExprKind::Str(s) => Ok((
                format!(
                    "{{ mgh_charge(st, {}, {}, {})?; {s:?}.to_string() }}",
                    16 + s.len(),
                    expr.span.start,
                    expr.span.end
                ),
                STy::Str,
            )),
            ExprKind::Nil => Ok(("()".to_string(), STy::Nil)),
            ExprKind::Lambda(decl) => self.gen_lambda_creation(decl, expr.span),
            ExprKind::MapLit(entries) => {
                // Unify pass over value types (codegen only;
                // the main pass regenerates guided by the
                // unified type so ctor annotations line up,
                // e.g. `None` beside `Some(1)`).
                let mut vt_unified: Option<STy> = None;
                for (_, v_expr) in entries {
                    if Self::is_empty_coll(v_expr) {
                        continue;
                    }
                    let (_, vty) = self.gen_expr(v_expr, operand_ctx)?;
                    if vty == STy::Never {
                        continue;
                    }
                    match &vt_unified {
                        None => vt_unified = Some(vty),
                        Some(prev) => match unify_ty(prev.clone(), vty) {
                            Some(u) => vt_unified = Some(u),
                            None => {
                                return Err(self.unsupported(
                                    "map literal with mixed value types",
                                    v_expr.span,
                                ));
                            }
                        },
                    }
                }
                // An outer Map expect unifies into the value
                // type (Eq-regen guidance), mirroring ListLit.
                if let Some(STy::Map(_, ev)) = &self.expect {
                    vt_unified = match vt_unified {
                        Some(u) => unify_ty(u, (**ev).clone()),
                        None => Some((**ev).clone()),
                    };
                }
                let map_tmp = self.fresh("map");
                let mut kt_opt: Option<STy> = None;
                let mut chunks: Vec<String> = Vec::new();
                for (k_expr, v_expr) in entries {
                    let (ke, kty) = self.gen_expr(k_expr, operand_ctx)?;
                    match &kty {
                        STy::Int | STy::Bool | STy::Str | STy::Float => {}
                        _ => {
                            return Err(self.unsupported(
                                "map literal with a non-scalar key type",
                                k_expr.span,
                            ));
                        }
                    }
                    match &kt_opt {
                        None => kt_opt = Some(kty.clone()),
                        Some(prev) if *prev == kty => {}
                        Some(_) => {
                            return Err(
                                self.unsupported("map literal with mixed key types", k_expr.span)
                            );
                        }
                    }
                    let ktmp = self.fresh("k");
                    let key_charge = Self::key_charge_expr(&kty, &ktmp);
                    let key_wrap = Self::key_wrap(&kty, &ktmp, k_expr.span);
                    let saved = match &vt_unified {
                        Some(u) => self.expect.replace(u.clone()),
                        None => None,
                    };
                    let guided = self.gen_expr(v_expr, operand_ctx);
                    if vt_unified.is_some() {
                        self.expect = saved;
                    }
                    let (ve0, vty) = guided?;
                    let ve = if let Some(u) = &vt_unified
                        && vty != *u
                        && vty != STy::Never
                    {
                        self.widen_or_err(
                            &ve0,
                            &vty,
                            u,
                            v_expr.span,
                            "map literal with mixed value types",
                            true,
                        )?
                    } else {
                        ve0
                    };
                    if vty != STy::Never && !nested_elem_ok(&vty) {
                        return Err(self.unsupported(
                            "map literal with a non-scalar value type (native subset)",
                            v_expr.span,
                        ));
                    }
                    let vtmp = self.fresh("v");
                    chunks.push(format!(
                        "let {ktmp} = {ke}; mgh_charge(st, {key_charge}, {}, {})?; let mg_key = {key_wrap}; let {vtmp} = {ve}; {map_tmp}.insert(mg_key, {vtmp}); ",
                        k_expr.span.start, k_expr.span.end
                    ));
                }
                let (kt, vt) = match (kt_opt, vt_unified) {
                    (Some(k), Some(v)) => (k, v),
                    _ => match &self.expect {
                        Some(STy::Map(k, v)) => ((**k).clone(), (**v).clone()),
                        _ => (STy::Int, STy::Int),
                    },
                };
                let mut stmts = format!(
                    "let mut {map_tmp}: std::collections::BTreeMap<MgKey, {}> = std::collections::BTreeMap::new(); ",
                    vt.rust()
                );
                for chunk in &chunks {
                    stmts.push_str(chunk);
                }
                Ok((
                    format!(
                        "{{ {stmts}mgh_charge(st, {}, {}, {})?; std::rc::Rc::new(std::cell::RefCell::new({map_tmp})) }}",
                        16 + 32 * entries.len() as u64,
                        expr.span.start,
                        expr.span.end
                    ),
                    STy::Map(Box::new(kt), Box::new(vt)),
                ))
            }
            ExprKind::List(items) => {
                // Two-phase generation (codegen order only;
                // emitted temps stay in source order): non-empty
                // items first for element-type evidence, then
                // empty items guided by it — so `[["a"], []]`
                // typechecks its empty inner list as List<Str>.
                let mut results: Vec<Option<(String, STy)>> =
                    (0..items.len()).map(|_| None).collect();
                for (idx, item) in items.iter().enumerate() {
                    if !Self::is_empty_coll(item) {
                        results[idx] = Some(self.gen_expr(item, operand_ctx)?);
                    }
                }
                let mut elem_ty: Option<STy> = None;
                for (idx, res) in results.iter().enumerate() {
                    if let Some((_, ty)) = res {
                        match &elem_ty {
                            None => elem_ty = Some(ty.clone()),
                            Some(prev) => match unify_ty(prev.clone(), ty.clone()) {
                                Some(u) => elem_ty = Some(u),
                                None => {
                                    return Err(self.unsupported(
                                        "list literal with mixed element types",
                                        items[idx].span,
                                    ));
                                }
                            },
                        }
                    }
                }
                // Evidence-based element type, if any: from
                // non-empty items, else the expect hint. With
                // no evidence at all (e.g. `[[]]`), empty items
                // generate unguided (their own placeholder
                // types) and define the element type by
                // consensus — the placeholder is only sound
                // where the element type is unobservable
                // downstream, as before.
                // Fold evidence unifies with an outer List
                // expect when present (e.g. Eq-regenerated
                // `[Ok(1)]` against `List<Result<Int, Str>>`),
                // so item regenerations line up in Rust types.
                let expect_elem: Option<STy> = match &self.expect {
                    Some(STy::List(elem)) => Some((**elem).clone()),
                    _ => None,
                };
                let guided: Option<STy> = match (&elem_ty, &expect_elem) {
                    (Some(t), Some(e)) if *t != STy::Never => {
                        Some(unify_ty(t.clone(), e.clone()).unwrap_or_else(|| t.clone()))
                    }
                    (Some(t), _) if *t != STy::Never => Some(t.clone()),
                    (_, Some(e)) => Some(e.clone()),
                    _ => None,
                };
                if let Some(et) = &guided {
                    if *et == STy::Never {
                        return Err(
                            self.unsupported("list literal with diverging elements", expr.span)
                        );
                    }
                    if !nested_elem_ok(et) {
                        return Err(self.unsupported(
                            "list literal with non-scalar elements (native subset)",
                            expr.span,
                        ));
                    }
                }
                let mut final_elem: Option<STy> = guided.clone();
                let mut temps: Vec<String> = Vec::new();
                let mut stmts = String::new();
                for (idx, item) in items.iter().enumerate() {
                    // Items whose inferred type differs from the
                    // unified element type (e.g. `None` beside
                    // `Some(1)`) regenerate guided by it so ctor
                    // annotations line up.
                    let (e, _ty) = match &results[idx] {
                        Some(r) => match &guided {
                            Some(et) if r.1 != *et && r.1 != STy::Never => {
                                let saved = self.expect.replace(et.clone());
                                let regen = self.gen_expr(item, operand_ctx);
                                self.expect = saved;
                                let (e0, ty) = regen?;
                                let e = if ty != *et && ty != STy::Never {
                                    self.widen_or_err(
                                        &e0,
                                        &ty,
                                        et,
                                        item.span,
                                        "list literal with mixed element types",
                                        true,
                                    )?
                                } else {
                                    e0
                                };
                                (e, ty)
                            }
                            _ => r.clone(),
                        },
                        None => match &guided {
                            Some(et) => {
                                // The item's own type is the
                                // element type; empty-list items
                                // read their hint from expect.
                                let saved = self.expect.replace(et.clone());
                                let guided_item = self.gen_expr(item, operand_ctx);
                                self.expect = saved;
                                let (e, ty) = guided_item?;
                                if ty != *et {
                                    return Err(self.unsupported(
                                        "list literal with mixed element types",
                                        item.span,
                                    ));
                                }
                                (e, ty)
                            }
                            None => {
                                let saved = self.expect.take();
                                let unguided = self.gen_expr(item, operand_ctx);
                                self.expect = saved;
                                let (e, ty) = unguided?;
                                match &final_elem {
                                    None => final_elem = Some(ty.clone()),
                                    Some(et) if *et == ty => {}
                                    Some(_) => {
                                        return Err(self.unsupported(
                                            "list literal with mixed element types",
                                            item.span,
                                        ));
                                    }
                                }
                                (e, ty)
                            }
                        },
                    };
                    let tmp = self.fresh("e");
                    stmts.push_str(&format!("let {tmp} = {e}; "));
                    temps.push(tmp);
                }
                let elem_ty = final_elem.unwrap_or(STy::Int);
                if elem_ty == STy::Never {
                    return Err(self.unsupported("list literal with diverging elements", expr.span));
                }
                if !nested_elem_ok(&elem_ty) {
                    return Err(self.unsupported(
                        "list literal with non-scalar elements (native subset)",
                        expr.span,
                    ));
                }
                let vec_ty = elem_ty.rust();
                let vec_expr = if temps.is_empty() {
                    format!("Vec::<{vec_ty}>::new()")
                } else {
                    format!("Vec::from([{}])", temps.join(", "))
                };
                Ok((
                    format!(
                        "{{ {stmts}mgh_charge(st, {}, {}, {})?; std::rc::Rc::new(std::cell::RefCell::new({vec_expr})) }}",
                        16 + 8 * items.len() as u64,
                        expr.span.start,
                        expr.span.end
                    ),
                    STy::List(Box::new(elem_ty)),
                ))
            }
            ExprKind::Index(base, index) => {
                let (b, bt) = self.gen_expr(base, operand_ctx)?;
                if let STy::Map(kty, vty) = &bt {
                    let (ie, ity) = self.gen_expr(index, operand_ctx)?;
                    if ity != **kty {
                        return Err(self.unsupported("map index of mismatched type", index.span));
                    }
                    let bt2 = self.fresh("b");
                    let it2 = self.fresh("i");
                    let ktmp = self.fresh("k");
                    let ot = self.fresh("o");
                    let charge = Self::key_charge_expr(kty, &it2);
                    let wrap = Self::key_wrap(kty, &it2, index.span);
                    return Ok((
                        format!(
                            "{{ let {bt2} = {b}; let {it2} = {ie}; mgh_charge(st, {charge}, {}, {})?; let {ktmp} = {wrap}; let {ot} = {bt2}.borrow().get(&{ktmp}).cloned(); match {ot} {{ Some({ot}) => {ot}, None => return Err(MgTrap::coded({E0604:?}, format!(\"map has no key {{}}\", mgh_key_render(&{ktmp})), {}, {}, Some(\"Use `get(map, key)` when a missing key is expected.\".to_string()))) }} }}",
                            index.span.start, index.span.end, expr.span.start, expr.span.end
                        ),
                        (**vty).clone(),
                    ));
                }
                let elem = match &bt {
                    STy::List(elem) => (**elem).clone(),
                    _ => {
                        return Err(self.unsupported("indexing a non-list value", base.span));
                    }
                };
                let (i, ity) = self.gen_expr(index, operand_ctx)?;
                if ity != STy::Int {
                    return Err(self.unsupported("non-Int list index", index.span));
                }
                let bt2 = self.fresh("b");
                let it2 = self.fresh("i");
                let vt2 = self.fresh("v");
                Ok((
                    format!(
                        "{{ let {bt2} = {b}; let {it2} = {i}; if {it2} < 0i64 || {it2} as usize >= {bt2}.borrow().len() {{ return Err(MgTrap::coded({E0603:?}, format!(\"list index {{}} out of bounds (length {{}})\", {it2}, {bt2}.borrow().len()), {}, {}, None)); }} let {vt2} = {bt2}.borrow()[{it2} as usize].clone(); {vt2} }}",
                        expr.span.start, expr.span.end
                    ),
                    elem,
                ))
            }
            ExprKind::Field(base, field, field_span) => {
                let (b, bt) = self.gen_expr(base, operand_ctx)?;
                let fields = match &bt {
                    STy::Record(fields) => fields.clone(),
                    _ => {
                        return Err(
                            self.unsupported("field access on a non-record value", expr.span)
                        );
                    }
                };
                let fty = fields
                    .iter()
                    .find(|(n, _)| n == field)
                    .map(|(_, t)| t.clone())
                    .ok_or_else(|| {
                        self.unsupported(
                            &format!("accessing unknown record field `{field}`"),
                            *field_span,
                        )
                    })?;
                self.g.register(&bt)?;
                let bt2 = self.fresh("b");
                let vt = self.fresh("v");
                Ok((
                    format!("{{ let {bt2} = {b}; let {vt} = {bt2}.f_{field}.clone(); {vt} }}"),
                    fty,
                ))
            }
            ExprKind::Path(path) => {
                if path.len() == 2 && path[0] == "Option" && path[1] == "None" {
                    let ty = match &self.expect {
                        Some(t @ STy::Option(_)) => t.clone(),
                        _ => STy::Option(Box::new(STy::Never)),
                    };
                    let inner = match &ty {
                        STy::Option(inner) => inner.rust(),
                        _ => unreachable!("Option ty"),
                    };
                    return Ok((format!("None::<{inner}>"), ty));
                }
                if path.len() == 2 && self.g.enums.contains_key(&path[0]) {
                    let ns = path[0].clone();
                    let member = path[1].clone();
                    let variants = self.g.enums.get(&ns).expect("checked above");
                    let payload = variants
                        .iter()
                        .find(|(n, _)| *n == member)
                        .map(|(_, p)| p.clone());
                    return match payload {
                        Some(p) if p.is_empty() => Ok((
                            format!(
                                "std::rc::Rc::new(MgEnum_{}::{})",
                                rust_ident(&ns),
                                enum_variant_rust(&member)
                            ),
                            STy::Enum(ns),
                        )),
                        _ => Err(self.unsupported(
                            &format!("enum variant `{ns}.{member}` as a value"),
                            expr.span,
                        )),
                    };
                }
                if path.len() > 1 {
                    // Record field chain rooted at a variable or
                    // global (`p.x`, `g.x.y`): walk fields through
                    // successive record temps.
                    let root = &path[0];
                    let (root_place, root_ty) = if let Some(ty) = self.lookup(root) {
                        (format!("v_{root}"), ty)
                    } else if let Some(ty) = self.g.globals_ty.get(root) {
                        (format!("st.g_{}", rust_ident(root)), ty.clone())
                    } else {
                        return Err(self.unsupported("dotted paths", expr.span));
                    };
                    let mut cur = if needs_clone_read(&root_ty) {
                        format!("{root_place}.clone()")
                    } else {
                        root_place
                    };
                    let mut cur_ty = root_ty;
                    for seg in &path[1..] {
                        let fields = match &cur_ty {
                            STy::Record(fields) => fields.clone(),
                            _ => {
                                return Err(self
                                    .unsupported("field access on a non-record value", expr.span));
                            }
                        };
                        self.g.register(&cur_ty)?;
                        let fty = fields
                            .iter()
                            .find(|(n, _)| n == seg)
                            .map(|(_, t)| t.clone())
                            .ok_or_else(|| {
                                self.unsupported(
                                    &format!("accessing unknown record field `{seg}`"),
                                    expr.span,
                                )
                            })?;
                        let bt = self.fresh("b");
                        let vt = self.fresh("v");
                        cur = format!(
                            "{{ let {bt} = {cur}; let {vt} = {bt}.f_{seg}.clone(); {vt} }}"
                        );
                        cur_ty = fty;
                    }
                    return Ok((cur, cur_ty));
                }
                let name = &path[0];
                if let Some(ty) = self.lookup(name) {
                    let place = if needs_clone_read(&ty) {
                        format!("v_{name}.clone()")
                    } else {
                        format!("v_{name}")
                    };
                    Ok((place, ty))
                } else if let Some(ty) = self.g.globals_ty.get(name) {
                    let place = if needs_clone_read(ty) {
                        format!("st.g_{}.clone()", rust_ident(name))
                    } else {
                        format!("st.g_{}", rust_ident(name))
                    };
                    Ok((place, ty.clone()))
                } else if name == "None" {
                    let ty = match &self.expect {
                        Some(t @ STy::Option(_)) => t.clone(),
                        _ => STy::Option(Box::new(STy::Never)),
                    };
                    let inner = match &ty {
                        STy::Option(inner) => inner.rust(),
                        _ => unreachable!("Option ty"),
                    };
                    Ok((format!("None::<{inner}>"), ty))
                } else {
                    Err(self.unsupported(
                        &format!("resolving the name `{name}` as a value"),
                        expr.span,
                    ))
                }
            }
            ExprKind::Unary(op, operand) => {
                let (e, ty) = self.gen_expr(operand, operand_ctx)?;
                match (op, ty) {
                    (UnOp::Not, STy::Bool) => Ok((format!("!({e})"), STy::Bool)),
                    (UnOp::Neg, STy::Float) => Ok((format!("-({e})"), STy::Float)),
                    (UnOp::Neg, STy::Int) => {
                        let vt = self.fresh("l");
                        Ok((
                            format!(
                                "{{ let {vt} = {e}; mgh_neg(st, {vt}, {}, {})? }}",
                                expr.span.start, expr.span.end
                            ),
                            STy::Int,
                        ))
                    }
                    _ => Err(self.unsupported("this unary operation on these types", expr.span)),
                }
            }
            ExprKind::Binary(op, lhs, rhs) => {
                self.gen_binary(*op, lhs, rhs, expr.span, operand_ctx)
            }
            ExprKind::Call(callee, args) => self.gen_call(callee, args, expr.span, operand_ctx),
            ExprKind::If(cond, then_block, else_block) => {
                let (c, cty) = self.gen_expr(cond, operand_ctx)?;
                if cty != STy::Bool {
                    return Err(self.unsupported("non-Bool `if` condition", cond.span));
                }
                // Evidence pre-pass (codegen only): branch types
                // from non-empty-tailed branches guide
                // empty-collection tails in the real pass.
                fn tail_empty(b: &Block) -> bool {
                    b.stmts.is_empty() && b.tail.as_ref().is_some_and(|t| expr_is_empty_coll(t))
                }
                let mut evidence: Option<STy> = None;
                if !tail_empty(then_block) {
                    let (_, t) = self.gen_block_value(then_block, ctx)?;
                    if t != STy::Never {
                        evidence = Some(t);
                    }
                }
                if let Some(eb) = else_block
                    && !tail_empty(eb)
                {
                    let (_, t) = self.gen_block_value(eb, ctx)?;
                    if t != STy::Never {
                        evidence = match evidence {
                            None => Some(t),
                            Some(prev) => unify_ty(prev, t),
                        };
                    }
                }
                let (mut then_s, then_ty) = self.gen_branch_guided(then_block, ctx, &evidence)?;
                let (mut else_s, else_ty) = match else_block {
                    Some(block) => self.gen_branch_guided(block, ctx, &evidence)?,
                    None => ("{ () }".to_string(), STy::Nil),
                };
                // Guidance cannot retype branches that ignore
                // expect (variables carrying Never-sided types):
                // widen by conversion when possible, else fail
                // closed rather than emit mismatched Rust types.
                if let Some(ev) = &evidence {
                    if then_ty != *ev && then_ty != STy::Never {
                        then_s = self.widen_or_err(
                            &then_s,
                            &then_ty,
                            ev,
                            expr.span,
                            "`if` branches of different types",
                            true,
                        )?;
                    }
                    if else_block.is_some() && else_ty != *ev && else_ty != STy::Never {
                        else_s = self.widen_or_err(
                            &else_s,
                            &else_ty,
                            ev,
                            expr.span,
                            "`if` branches of different types",
                            true,
                        )?;
                    }
                }
                let ty = unify_ty(then_ty, else_ty).ok_or_else(|| {
                    self.unsupported("`if` branches of different types", expr.span)
                })?;
                Ok((format!("if ({c}) {then_s} else {else_s}"), ty))
            }
            ExprKind::Match(scrutinee, arms) => self.gen_match(scrutinee, arms, expr.span, ctx),
            ExprKind::Interp(parts) => {
                // String interpolation: parts evaluate in order
                // into temps; the built string is charged at its
                // size (tree parity). Nil renders as "nil".
                let mut fmt = String::new();
                let mut temps: Vec<String> = Vec::new();
                let mut stmts = String::new();
                for part in parts {
                    match part {
                        StrPart::Text(text) => {
                            fmt.push_str(&text.replace('{', "{{").replace('}', "}}"));
                        }
                        StrPart::Expr(inner) => {
                            let saved_expect = self.expect.clone();
                            if let Some(ph) = Self::empty_placeholder(inner) {
                                self.expect = Some(ph);
                            }
                            let guided = self.gen_expr(inner, operand_ctx);
                            self.expect = saved_expect;
                            let (e, ty) = guided?;
                            match ty {
                                STy::Nil => {
                                    // Still evaluates the part
                                    // (side effects/traps), like
                                    // the tree walker; discarded.
                                    let tmp = self.fresh("p");
                                    stmts.push_str(&format!("let {tmp} = {e}; "));
                                    fmt.push_str("nil");
                                }
                                STy::Never => {
                                    let tmp = self.fresh("p");
                                    stmts.push_str(&format!("let {tmp} = {e}; "));
                                }
                                _ => {
                                    let tmp = self.fresh("p");
                                    stmts.push_str(&format!("let {tmp} = {e}; "));
                                    fmt.push_str("{}");
                                    // Floats render via the
                                    // format_float port, not Display;
                                    // lists render NOW (a later part
                                    // may mutate the shared cell —
                                    // tree renders each part as it
                                    // evaluates); options are owned
                                    // temps, rendered at format time.
                                    if matches!(ty, STy::List(_) | STy::Map(_, _) | STy::Record(_))
                                    {
                                        let helper =
                                            self.g.str_helper_for(&ty).ok_or_else(|| {
                                                self.unsupported(
                                                    "this type (native subset)",
                                                    inner.span,
                                                )
                                            })?;
                                        let rtmp = self.fresh("p");
                                        stmts.push_str(&format!("let {rtmp} = {helper}(&{tmp}); "));
                                        temps.push(rtmp);
                                    } else if ty == STy::Float {
                                        temps.push(format!("mgh_str_float({tmp})"));
                                    } else if matches!(&ty, STy::Option(inner) if **inner == STy::Never)
                                    {
                                        temps.push(format!(
                                            "match {tmp} {{ Some(_) => unreachable!(), None => \"Option.None\" }}"
                                        ));
                                    } else if let Some(helper) = self.g.str_helper_for(&ty) {
                                        temps.push(format!("{helper}(&{tmp})"));
                                    } else {
                                        temps.push(tmp);
                                    }
                                }
                            }
                        }
                    }
                }
                let stmp = self.fresh("s");
                Ok((
                    format!(
                        "{{ {stmts}let {stmp} = format!({fmt:?}{args}); mgh_charge(st, 16 + {stmp}.len() as u64, {}, {})?; {stmp} }}",
                        expr.span.start,
                        expr.span.end,
                        args = if temps.is_empty() {
                            String::new()
                        } else {
                            format!(", {}", temps.join(", "))
                        }
                    ),
                    STy::Str,
                ))
            }
            ExprKind::Try(inner) => {
                let (e, ty) = self.gen_expr(inner, operand_ctx)?;
                let t = self.fresh("t");
                // The checker (E0314) guarantees Err-side
                // compatibility with the enclosing function's
                // return type and ignores the Ok side: `?` may
                // unwrap `Result<Bool, E>` inside a function
                // returning `Result<Str, E>` (or a
                // `Result<Int, Never>` variable). The escape
                // value is therefore rebuilt typed as the
                // return type — the Err payload type matches
                // by the checker's guarantee, `Never` payloads
                // coerce — so the boundary downcast succeeds.
                // For Option the escape is `None` of the
                // return type's inner. Contract `?` uses the
                // same construction; it exits at fn level
                // (straight-line contracts), bypassing the
                // boundary structurally.
                match (&ty, &self.ret) {
                    (STy::Result(ok, err), STy::Result(ret_ok, ret_err)) => {
                        if **err != **ret_err && **err != STy::Never {
                            return Err(self.unsupported(
                                "`?` whose error type differs from the function's return error type",
                                expr.span,
                            ));
                        }
                        // A `Never` Ok side (operand is an
                        // `Err` ctor/variable) unwraps to `!`:
                        // coerce through the return Ok type and
                        // report that type, so the value is
                        // concrete in every downstream context
                        // (comparisons, bindings, ordering).
                        let (ok_arm, value_ty) =
                            if **ok == STy::Never && **ret_ok != STy::Never {
                                (
                                    format!("{{ let mg_c: {} = mg_v; mg_c }}", ret_ok.rust()),
                                    (**ret_ok).clone(),
                                )
                            } else {
                                ("mg_v".to_string(), (**ok).clone())
                            };
                        Ok((
                            format!(
                                "{{ let {t} = {e}; match {t} {{ Ok(mg_v) => {ok_arm}, Err(mg_e) => return Err(mgh_escape_box(Err::<{}, {}>(mg_e))) }} }}",
                                ret_ok.rust(),
                                ret_err.rust()
                            ),
                            value_ty,
                        ))
                    }
                    (STy::Option(inner_ty), STy::Option(ret_inner)) => {
                        // As above for a `Never` inner (`None`
                        // operand): coerce to the return inner.
                        let (some_arm, value_ty) =
                            if **inner_ty == STy::Never && **ret_inner != STy::Never {
                                (
                                    format!(
                                        "{{ let mg_c: {} = mg_v; mg_c }}",
                                        ret_inner.rust()
                                    ),
                                    (**ret_inner).clone(),
                                )
                            } else {
                                ("mg_v".to_string(), (**inner_ty).clone())
                            };
                        Ok((
                            format!(
                                "{{ let {t} = {e}; match {t} {{ Some(mg_v) => {some_arm}, None => return Err(mgh_escape_box(None::<{}>)) }} }}",
                                ret_inner.rust()
                            ),
                            value_ty,
                        ))
                    }
                    _ => Err(self.unsupported(
                        "`?` on a non-Result/Option value or in a function returning a different kind",
                        expr.span,
                    )),
                }
            }
            ExprKind::Block(block) => {
                if ctx.in_contract {
                    return Err(self.unsupported("blocks in contracts", expr.span));
                }
                self.gen_block_value(block, ctx)
            }
        }
    }

    /// Runtime expression computing total charged size of the
    /// elements produced by `iter_expr` (an iterator expression).
    fn elem_charge_expr(elem: &STy, iter_expr: &str) -> String {
        match elem {
            STy::Str => {
                format!("{iter_expr}.map(|e| 16 + e.len() as u64).sum::<u64>()")
            }
            _ => format!("16 * ({iter_expr}.count() as u64)"),
        }
    }

    fn empty_placeholder(expr: &Expr) -> Option<STy> {
        match &expr.kind {
            ExprKind::List(items) if items.is_empty() => Some(STy::List(Box::new(STy::Int))),
            ExprKind::MapLit(entries) if entries.is_empty() => {
                Some(STy::Map(Box::new(STy::Int), Box::new(STy::Int)))
            }
            _ => None,
        }
    }

    fn is_empty_coll(expr: &Expr) -> bool {
        Self::empty_placeholder(expr).is_some()
    }

    fn key_wrap(kty: &STy, temp: &str, span: Span) -> String {
        match kty {
            STy::Int => format!("MgKey::I({temp})"),
            STy::Bool => format!("MgKey::B({temp})"),
            STy::Str => format!("MgKey::S({temp})"),
            // Float keys trap E0312 at runtime in the tree
            // walker (after the key charge, mirroring order);
            // the checker rejects Float keys in literals/set
            // statically, so this arm serves get/has/index on
            // empty Float-keyed maps from signatures.
            STy::Float => format!(
                "{{ return Err(MgTrap::coded({E0312:?}, \"Float cannot be a map key\", {}, {}, None)); }}",
                span.start, span.end
            ),
            _ => unreachable!("scalar key types only"),
        }
    }

    fn key_charge_expr(kty: &STy, temp: &str) -> String {
        match kty {
            STy::Str => format!("16 + {temp}.len() as u64"),
            _ => "16".to_string(),
        }
    }

    fn gen_binary(
        &mut self,
        op: BinOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        // Empty-list operands borrow the other side's type as
        // their element hint (compile-time gen order only; the
        // emitted temps still evaluate left-to-right).
        let (l, lt, r, rt) = if Self::is_empty_coll(lhs) && !Self::is_empty_coll(rhs) {
            let (r0, rt0) = self.gen_expr(rhs, operand_ctx)?;
            let saved = self.expect.replace(rt0.clone());
            let lhs_gen = self.gen_expr(lhs, operand_ctx);
            self.expect = saved;
            let (l0, lt0) = lhs_gen?;
            (l0, lt0, r0, rt0)
        } else if Self::is_empty_coll(rhs) {
            let (l0, lt0) = self.gen_expr(lhs, operand_ctx)?;
            let saved = self.expect.replace(lt0.clone());
            let rhs_gen = self.gen_expr(rhs, operand_ctx);
            self.expect = saved;
            let (r0, rt0) = rhs_gen?;
            (l0, lt0, r0, rt0)
        } else {
            let (l0, lt0) = self.gen_expr(lhs, operand_ctx)?;
            let (r0, rt0) = self.gen_expr(rhs, operand_ctx)?;
            (l0, lt0, r0, rt0)
        };
        // `Ok(3) == Err("x")`: ctor sides infer Never payloads
        // (`Result<Int, Never>` vs `Result<Never, Str>`). When
        // the Eq/Ne operand types unify componentwise,
        // regenerate both sides guided by the unified type so
        // ctor annotations match (temps still emit L-to-R).
        let (l, lt, r, rt) = if matches!(op, BinOp::Eq | BinOp::Ne) && lt != rt {
            match unify_ty(lt.clone(), rt.clone()) {
                Some(u) => {
                    let saved = self.expect.replace(u.clone());
                    let lg = self.gen_expr(lhs, operand_ctx);
                    let rg = self.gen_expr(rhs, operand_ctx);
                    self.expect = saved;
                    let (l2v, lt2) = lg?;
                    let (r2v, rt2) = rg?;
                    // Guidance cannot retype expect-ignoring
                    // operands (variables carrying Never-sided
                    // types): widen them by conversion when
                    // possible, else fail closed cleanly.
                    let l2 = self.widen_or_err(
                        &l2v,
                        &lt2,
                        &u,
                        span,
                        "comparison of these types",
                        false,
                    )?;
                    let r2 = self.widen_or_err(
                        &r2v,
                        &rt2,
                        &u,
                        span,
                        "comparison of these types",
                        false,
                    )?;
                    (l2, u.clone(), r2, u)
                }
                None => (l, lt, r, rt),
            }
        } else {
            (l, lt, r, rt)
        };
        let (s, e) = (span.start, span.end);
        match op {
            BinOp::And | BinOp::Or => {
                if lt != STy::Bool || rt != STy::Bool {
                    return Err(self.unsupported("`and`/`or` on non-Bool operands", span));
                }
                let sym = if op == BinOp::And { "&&" } else { "||" };
                Ok((format!("({l} {sym} {r})"), STy::Bool))
            }
            BinOp::Eq | BinOp::Ne => {
                if matches!(
                    lt,
                    STy::List(_)
                        | STy::Option(_)
                        | STy::Map(_, _)
                        | STy::Record(_)
                        | STy::Enum(_)
                        | STy::Json
                        | STy::Result(_, _)
                        | STy::Fn { .. }
                ) && lt == rt
                {
                    // Borrow-compare through the cells (Rc eq is
                    // pointer equality only).
                    let lt2 = self.fresh("l");
                    let rt2 = self.fresh("r");
                    let sym = if op == BinOp::Eq { "==" } else { "!=" };
                    // Recursive types compare through the
                    // iterative walker (values can nest
                    // unboundedly; the generated expression
                    // recursion and derived PartialEq would
                    // overflow the generated binary's stack).
                    let walker = self.g.walker_adaptors().contains(&lt);
                    let cmp = if walker {
                        self.g.value_eq_expr(&lt, &lt2, &rt2, span)
                    } else {
                        match &lt {
                            // Tree values_equal short-circuits ptr_eq
                            // lists (a NaN-containing list equals
                            // itself); mirror before element compare.
                            STy::List(_) => self.g.value_eq_expr(&lt, &lt2, &rt2, span),
                            STy::Map(_, _) => self.g.value_eq_expr(&lt, &lt2, &rt2, span),
                            STy::Enum(_) => self.g.value_eq_expr(&lt, &lt2, &rt2, span),
                            STy::Result(_, _) => self.g.value_eq_expr(&lt, &lt2, &rt2, span),
                            STy::Fn { .. } => self.g.value_eq_expr(&lt, &lt2, &rt2, span),
                            STy::Record(fields) => {
                                if fields.is_empty() {
                                    "true".to_string()
                                } else {
                                    format!(
                                        "std::rc::Rc::ptr_eq(&{lt2}, &{rt2}) || ({})",
                                        self.g.fields_eq_expr(fields, &lt2, &rt2, span)
                                    )
                                }
                            }
                            STy::Json => {
                                format!("mgh_json_eq(&{lt2}, &{rt2}, 0, {s}, {e})?")
                            }
                            _ => format!("{lt2} {sym} {rt2}"),
                        }
                    };
                    let cmp = if (matches!(
                        &lt,
                        STy::List(_)
                            | STy::Map(_, _)
                            | STy::Record(_)
                            | STy::Enum(_)
                            | STy::Json
                            | STy::Result(_, _)
                            | STy::Fn { .. }
                    ) || walker)
                        && op == BinOp::Ne
                    {
                        format!("!({cmp})")
                    } else {
                        cmp
                    };
                    // Bind before the tail: Ref temporaries in
                    // tail position outlive block locals (E0597).
                    let ct = self.fresh("c");
                    return Ok((
                        format!("{{ let {lt2} = {l}; let {rt2} = {r}; let {ct} = {cmp}; {ct} }}"),
                        STy::Bool,
                    ));
                }
                if lt != rt
                    || !matches!(lt, STy::Int | STy::Bool | STy::Str | STy::Float | STy::Nil)
                {
                    return Err(self.unsupported("comparison of these types", span));
                }
                let sym = if op == BinOp::Eq { "==" } else { "!=" };
                Ok((format!("({l} {sym} {r})"), STy::Bool))
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                if lt == STy::Float && rt == STy::Float {
                    let lt2 = self.fresh("l");
                    let rt2 = self.fresh("r");
                    let kind = match op {
                        BinOp::Lt => 0,
                        BinOp::Le => 1,
                        BinOp::Gt => 2,
                        _ => 3,
                    };
                    let (s2, e2) = (span.start, span.end);
                    return Ok((
                        format!(
                            "{{ let {lt2} = {l}; let {rt2} = {r}; mgh_ford_cmp({lt2}, {rt2}, {kind}, {s2}, {e2})? }}"
                        ),
                        STy::Bool,
                    ));
                }
                if !((lt == STy::Int && rt == STy::Int) || (lt == STy::Str && rt == STy::Str)) {
                    return Err(self.unsupported("ordering of these operands", span));
                }
                let sym = match op {
                    BinOp::Lt => "<",
                    BinOp::Le => "<=",
                    BinOp::Gt => ">",
                    _ => ">=",
                };
                Ok((format!("({l} {sym} {r})"), STy::Bool))
            }
            BinOp::Add if matches!((&lt, &rt), (STy::List(a), STy::List(b)) if a == b) => {
                let elem = match &lt {
                    STy::List(e) => (**e).clone(),
                    _ => unreachable!("guarded above"),
                };
                let lt2 = self.fresh("l");
                let rt2 = self.fresh("r");
                let mt = self.fresh("s");
                let rc = self.fresh("rc");
                let charge = self.g.size_call(&lt, &rc);
                Ok((
                    format!(
                        "{{ let {lt2} = {l}; let {rt2} = {r}; let mut {mt} = {lt2}.borrow().clone(); {mt}.extend({rt2}.borrow().iter().cloned()); let {rc} = std::rc::Rc::new(std::cell::RefCell::new({mt})); mgh_charge(st, {charge}, {s}, {e})?; {rc} }}"
                    ),
                    STy::List(Box::new(elem)),
                ))
            }
            BinOp::Add if lt == STy::Str && rt == STy::Str => {
                // Concatenation: operands eval left-to-right into
                // temps, result charged at its size (tree parity).
                let lt2 = self.fresh("l");
                let rt2 = self.fresh("r");
                let mt = self.fresh("s");
                Ok((
                    format!(
                        "{{ let {lt2} = {l}; let {rt2} = {r}; let mut {mt} = {lt2}; {mt}.push_str(&{rt2}); mgh_charge(st, 16 + {mt}.len() as u64, {s}, {e})?; {mt} }}"
                    ),
                    STy::Str,
                ))
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div
                if lt == STy::Float && rt == STy::Float =>
            {
                let helper = match op {
                    BinOp::Add => "mgh_fadd",
                    BinOp::Sub => "mgh_fsub",
                    BinOp::Mul => "mgh_fmul",
                    _ => "mgh_fdiv",
                };
                let lt2 = self.fresh("l");
                let rt2 = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {lt2} = {l}; let {rt2} = {r}; {helper}(st, {lt2}, {rt2}, {s}, {e})? }}"
                    ),
                    STy::Float,
                ))
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                if lt != STy::Int || rt != STy::Int {
                    return Err(self.unsupported("arithmetic on non-Int operands", span));
                }
                let helper = match op {
                    BinOp::Add => "mgh_add",
                    BinOp::Sub => "mgh_sub",
                    BinOp::Mul => "mgh_mul",
                    BinOp::Div => "mgh_div",
                    _ => "mgh_rem",
                };
                // Operands into temps first: the helper call also
                // borrows `st` mutably (and tree order is
                // left-then-right evaluation).
                let lt2 = self.fresh("l");
                let rt2 = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {lt2} = {l}; let {rt2} = {r}; {helper}(st, {lt2}, {rt2}, {s}, {e})? }}"
                    ),
                    STy::Int,
                ))
            }
        }
    }

    /// Generate a closure value: capture struct from the
    /// currently visible locals (by-value clones), charged
    /// exactly like the tree walker's creation charge.
    fn gen_lambda_creation(
        &mut self,
        decl: &LambdaDecl,
        span: Span,
    ) -> Result<(String, STy), Trap> {
        let site_idx = self
            .g
            .lambda_sites
            .borrow()
            .iter()
            .position(|site| site.decl.span == decl.span)
            .ok_or_else(|| self.unsupported("a lambda outside the collected sites", span))?;
        let sig = self.g.lambda_sites.borrow()[site_idx]
            .sig
            .clone()
            .ok_or_else(|| self.unsupported("a lambda type outside the native subset", span))?;
        let free = lambda_free_vars(decl);
        let mut captures: Vec<(String, STy)> = Vec::new();
        for name in &free {
            if let Some(ty) = self.lookup(name) {
                captures.push((name.clone(), ty));
            }
        }
        self.g.lambda_sites.borrow_mut()[site_idx].captures = Some(captures.clone());
        self.g.register_fn_sigs(&sig);
        let (s, e) = (span.start, span.end);
        let mut charge = "16".to_string();
        for (name, ty) in &captures {
            charge.push_str(&format!(
                " + {}",
                self.g.size_call(ty, &format!("v_{name}"))
            ));
        }
        let fields: Vec<String> = captures
            .iter()
            .map(|(name, _)| format!("f_{name}: (v_{name}).clone()"))
            .collect();
        let tag = helper_tag(&sig);
        let code = format!(
            "{{ mgh_charge(st, {charge}, {s}, {e})?; std::rc::Rc::new(MgFn_{tag}::Site{site_idx}(std::rc::Rc::new({} {{ {} }}))) }}",
            cap_struct_name(site_idx),
            fields.join(", ")
        );
        Ok((code, sig))
    }

    /// Call through an `fn`-typed callee value: tick, gate
    /// per effect in the type's set, evaluate arguments,
    /// enter depth, dispatch on the closure site.
    fn gen_closure_call(
        &mut self,
        callee_code: String,
        ty: &STy,
        args: &[Arg],
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        let STy::Fn { params, ret } = ty else {
            return Err(self.unsupported("calling a non-closure value", span));
        };
        if args.len() != params.len() {
            return Err(self.unsupported("calling a closure with the wrong argument count", span));
        }
        let (s, e) = (span.start, span.end);
        let n = self.counter;
        self.counter += 1;
        // No pre-gate by type effects: the body's own
        // builtin gates fire at identical spans (tree parity
        // for argument evaluation order and for declared-
        // but-unused effects in the type).
        let mut out = format!("{{ mgh_tick(st, {s}, {e})?; ");
        out.push_str(&format!("let mg_cl{n} = ({callee_code}).clone(); "));
        let mut temps = Vec::new();
        let outer_expect = self.expect.clone();
        for (i, arg) in args.iter().enumerate() {
            self.expect = Some(params[i].clone());
            let guided = self.gen_expr(&arg.value, operand_ctx);
            self.expect = outer_expect.clone();
            let (ae, aty) = guided?;
            if aty != params[i] && aty != STy::Never {
                return Err(self.unsupported(
                    "argument of a mismatched/outside-subset type",
                    arg.value.span,
                ));
            }
            out.push_str(&format!("let mg_a{n}_{i} = {ae}; "));
            temps.push(format!("mg_a{n}_{i}"));
        }
        out.push_str(&format!("mgh_enter(st, {s}, {e})?; "));
        let sig = STy::Fn {
            params: params.to_vec(),
            ret: ret.clone(),
        };
        self.g.register_fn_sigs(&sig);
        let tag = helper_tag(&sig);
        let temps_str = if temps.is_empty() {
            String::new()
        } else {
            format!(", {}", temps.join(", "))
        };
        let mut arms: Vec<String> = self
            .g
            .lambda_sites_for_sig(&sig)
            .iter()
            .map(|i| {
                format!("MgFn_{tag}::Site{i}(mg_cap) => mgf_lambda_{i}(st, mg_cap{temps_str})")
            })
            .collect();
        // Dummy sites (registered after this call was
        // generated) are covered by the unreachable arm.
        arms.push("_ => unreachable!()".to_string());
        out.push_str(&format!(
            "let mg_r{n} = match &*mg_cl{n} {{ {} }}; st.depth -= 1; mg_r{n}? }}",
            arms.join(", ")
        ));
        Ok((out, (**ret).clone()))
    }

    fn gen_call(
        &mut self,
        callee: &Expr,
        args: &[Arg],
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        let ExprKind::Path(path) = &callee.kind else {
            let (code, ty) = self.gen_expr(callee, operand_ctx)?;
            if !matches!(ty, STy::Fn { .. }) {
                return Err(self.unsupported("calling a computed expression", callee.span));
            }
            return self.gen_closure_call(code, &ty, args, span, operand_ctx);
        };
        if path.len() == 2 {
            let (ns, member) = (path[0].as_str(), path[1].as_str());
            return match (ns, member) {
                ("Option", "Some") => self.gen_ctor_call(Ctor::Some, args, span, operand_ctx),
                ("Option", "None") => self.gen_none_call(args, span),
                ("Result", "Ok") => self.gen_ctor_call(Ctor::Ok, args, span, operand_ctx),
                ("Result", "Err") => self.gen_ctor_call(Ctor::Err, args, span, operand_ctx),
                _ if self.g.enums.contains_key(ns) => {
                    self.gen_enum_ctor(ns, member, args, span, operand_ctx)
                }
                _ => Err(self.unsupported("calling a dotted path", callee.span)),
            };
        }
        if path.len() != 1 {
            return Err(self.unsupported("calling a dotted path", callee.span));
        }
        let name = &path[0];
        let (s, e) = (span.start, span.end);
        if let Some(builtin) = Builtin::lookup(name) {
            return self.gen_builtin_call(builtin, args, span, operand_ctx);
        }
        // Builtin constructors Some/Ok/Err (single-segment
        // spellings), mirroring eval_call's order.
        if !self.g.checked.functions.contains_key(name) {
            match name.as_str() {
                "Some" => return self.gen_ctor_call(Ctor::Some, args, span, operand_ctx),
                "Ok" => return self.gen_ctor_call(Ctor::Ok, args, span, operand_ctx),
                "Err" => return self.gen_ctor_call(Ctor::Err, args, span, operand_ctx),
                _ => {}
            }
        }
        // Record constructors (alias to a record type) after
        // builtin/user-fn resolution, mirroring eval_call order.
        if !self.g.checked.functions.contains_key(name)
            && let Some(Type::Record(fields_map)) = self.g.checked.aliases.get(name)
        {
            return self.gen_record_ctor(name, fields_map, args, span, operand_ctx);
        }
        // Closure variables (checker admits only `fn`-typed
        // callees; named functions win above, mirroring it).
        if !self.g.checked.functions.contains_key(name)
            && let Some(ty) = self
                .lookup(name)
                .or_else(|| self.g.globals_ty.get(name).cloned())
            && matches!(ty, STy::Fn { .. })
        {
            let (code, _) = self.gen_expr(callee, operand_ctx)?;
            return self.gen_closure_call(code, &ty, args, span, operand_ctx);
        }
        let Some(sig) = self.g.checked.functions.get(name).cloned() else {
            return Err(self.unsupported(&format!("calling `{name}`"), span));
        };
        if args.len() != sig.params.len() {
            return Err(self.unsupported(
                &format!("calling `{name}` with the wrong argument count"),
                span,
            ));
        }
        let ret = subset_ty(&sig.ret)
            .ok_or_else(|| self.unsupported("a function outside the native subset types", span))?;
        let n = self.counter;
        self.counter += 1;
        let mut out = format!("{{ mgh_tick(st, {s}, {e})?; ");
        let mut temps = Vec::new();
        let outer_expect = self.expect.clone();
        for (i, arg) in args.iter().enumerate() {
            self.expect = subset_ty(&sig.params[i].1);
            let guided = self.gen_expr(&arg.value, operand_ctx);
            self.expect = outer_expect.clone();
            let (ae, aty) = guided?;
            let expected = subset_ty(&sig.params[i].1).expect("validated above");
            if aty != expected && aty != STy::Never {
                return Err(self.unsupported(
                    "argument of a mismatched/outside-subset type",
                    arg.value.span,
                ));
            }
            out.push_str(&format!("let mg_a{n}_{i} = {ae}; "));
            temps.push(format!("mg_a{n}_{i}"));
        }
        out.push_str(&format!("mgh_enter(st, {s}, {e})?; "));
        out.push_str(&format!(
            "let mg_r{n} = mgf_{}(st{}); st.depth -= 1; mg_r{n}? }}",
            rust_ident(name),
            if temps.is_empty() {
                String::new()
            } else {
                format!(", {}", temps.join(", "))
            }
        ));
        Ok((out, ret))
    }

    fn gen_ctor_call(
        &mut self,
        kind: Ctor,
        args: &[Arg],
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        if args.len() != 1 {
            return Err(self.unsupported(
                &format!("constructor `{}` with this arity", kind.name()),
                span,
            ));
        }
        // Propagate the expected inner type so nested
        // ctors/`None` adopt the right type (e.g. `Some(None)`
        // for an `Option<Option<T>>` parameter).
        let inner_expect: Option<STy> = match (kind, &self.expect) {
            (Ctor::Some, Some(STy::Option(i))) => Some((**i).clone()),
            (Ctor::Ok, Some(STy::Result(ok, _))) => Some((**ok).clone()),
            (Ctor::Err, Some(STy::Result(_, e))) => Some((**e).clone()),
            _ => None,
        };
        let (ae, aty) = match inner_expect {
            Some(ie) => {
                let saved = self.expect.replace(ie);
                let guided = self.gen_expr(&args[0].value, operand_ctx);
                self.expect = saved;
                guided?
            }
            None => self.gen_expr(&args[0].value, operand_ctx)?,
        };
        let (s, e) = (span.start, span.end);
        let at = self.fresh("a");
        let (ctor_expr, ty) = match kind {
            Ctor::Some => {
                let expr_ty = match &self.expect {
                    Some(o @ STy::Option(inner)) if **inner == aty || aty == STy::Never => {
                        o.clone()
                    }
                    _ => STy::Option(Box::new(aty.clone())),
                };
                (format!("Some({at})"), expr_ty)
            }
            Ctor::Ok => {
                let expr_ty = match &self.expect {
                    Some(r @ STy::Result(ok, _)) if **ok == aty || aty == STy::Never => r.clone(),
                    _ => STy::Result(Box::new(aty.clone()), Box::new(STy::Never)),
                };
                (format!("Ok({at})"), expr_ty)
            }
            Ctor::Err => {
                let expr_ty = match &self.expect {
                    Some(r @ STy::Result(_, err)) if **err == aty || aty == STy::Never => r.clone(),
                    _ => STy::Result(Box::new(STy::Never), Box::new(aty.clone())),
                };
                (format!("Err({at})"), expr_ty)
            }
        };
        let ct = self.fresh("c");
        Ok((
            format!(
                "{{ let {at} = {ae}; mgh_charge(st, 16, {s}, {e})?; let {ct}: {} = {ctor_expr}; {ct} }}",
                ty.rust()
            ),
            ty,
        ))
    }

    fn gen_none_call(&mut self, args: &[Arg], span: Span) -> Result<(String, STy), Trap> {
        if !args.is_empty() {
            return Err(self.unsupported("`Option.None` with arguments", span));
        }
        let ty = match &self.expect {
            Some(t @ STy::Option(_)) => t.clone(),
            _ => STy::Option(Box::new(STy::Never)),
        };
        let inner = match &ty {
            STy::Option(inner) => inner.rust(),
            _ => unreachable!("Option ty"),
        };
        Ok((format!("None::<{inner}>"), ty))
    }

    fn gen_enum_ctor(
        &mut self,
        ns: &str,
        variant: &str,
        args: &[Arg],
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        let variants = self
            .g
            .enums
            .get(ns)
            .ok_or_else(|| self.unsupported(&format!("enum `{ns}`"), span))?;
        let payload_tys = variants
            .iter()
            .find(|(n, _)| n == variant)
            .map(|(_, p)| p.clone())
            .ok_or_else(|| self.unsupported(&format!("variant `{ns}.{variant}`"), span))?;
        if args.len() != payload_tys.len() {
            return Err(self.unsupported(
                &format!("enum constructor `{ns}.{variant}` with the wrong argument count"),
                span,
            ));
        }
        let mut stmts = String::new();
        let mut temps: Vec<String> = Vec::new();
        for (arg, expected) in args.iter().zip(payload_tys.iter()) {
            if arg.name.is_some() {
                return Err(
                    self.unsupported("enum constructor with named arguments", arg.value.span)
                );
            }
            let saved = self.expect.replace(expected.clone());
            let guided = self.gen_expr(&arg.value, operand_ctx);
            self.expect = saved;
            let (ae, aty) = guided?;
            if aty != *expected && aty != STy::Never {
                return Err(self.unsupported("enum payload of a mismatched type", arg.value.span));
            }
            let tmp = self.fresh("e");
            stmts.push_str(&format!("let {tmp} = {ae}; "));
            temps.push(tmp);
        }
        let (s, e) = (span.start, span.end);
        let charge = 16 + ns.len() as u64 + variant.len() as u64 + 8 * args.len() as u64;
        let ctor = if temps.is_empty() {
            format!("MgEnum_{}::{}", rust_ident(ns), enum_variant_rust(variant))
        } else {
            format!(
                "MgEnum_{}::{}({})",
                rust_ident(ns),
                enum_variant_rust(variant),
                temps.join(", ")
            )
        };
        Ok((
            format!("{{ {stmts}mgh_charge(st, {charge}, {s}, {e})?; std::rc::Rc::new({ctor}) }}"),
            STy::Enum(ns.to_string()),
        ))
    }

    fn gen_record_ctor(
        &mut self,
        alias: &str,
        fields_map: &BTreeMap<String, Type>,
        args: &[Arg],
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        let mut fields: Vec<(String, STy)> = Vec::new();
        for (fname, fty) in fields_map {
            match subset_ty(fty) {
                Some(s) => fields.push((fname.clone(), s)),
                _ => {
                    return Err(self.unsupported(
                        &format!("record field `{fname}` of `{alias}` outside the native subset"),
                        span,
                    ));
                }
            }
        }
        let sty = STy::Record(fields.clone());
        self.g.register(&sty)?;
        // Evaluate args in source order into per-field temps.
        let mut by_field: BTreeMap<String, String> = BTreeMap::new();
        let mut stmts = String::new();
        for arg in args {
            let Some(fname) = &arg.name else {
                return Err(
                    self.unsupported("record constructor without named arguments", arg.value.span)
                );
            };
            let Some((_, fty)) = fields.iter().find(|(n, _)| n == fname) else {
                return Err(self.unsupported(
                    &format!("record constructor with unknown field `{fname}`"),
                    arg.value.span,
                ));
            };
            if by_field.contains_key(fname) {
                return Err(self.unsupported(
                    &format!("record constructor with duplicate field `{fname}`"),
                    arg.value.span,
                ));
            }
            self.expect = Some(fty.clone());
            let guided = self.gen_expr(&arg.value, operand_ctx);
            self.expect = None;
            let (ae, aty) = guided?;
            if aty != *fty && aty != STy::Never {
                return Err(
                    self.unsupported("record field value of a mismatched type", arg.value.span)
                );
            }
            let tmp = self.fresh("f");
            stmts.push_str(&format!("let {tmp} = {ae}; "));
            by_field.insert(fname.clone(), tmp);
        }
        if by_field.len() != fields.len() {
            return Err(self.unsupported("record constructor with missing fields", span));
        }
        let inits: Vec<String> = fields
            .iter()
            .map(|(fname, _)| format!("f_{fname}: {}", by_field[fname]))
            .collect();
        let (s, e) = (span.start, span.end);
        Ok((
            format!(
                "{{ {stmts}mgh_charge(st, {}, {s}, {e})?; std::rc::Rc::new({} {{ {} }}) }}",
                16 + 32 * fields.len() as u64,
                record_name(&fields),
                inits.join(", ")
            ),
            sty,
        ))
    }

    fn gen_builtin_call(
        &mut self,
        builtin: Builtin,
        args: &[Arg],
        span: Span,
        operand_ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        let (s, e) = (span.start, span.end);
        let one_arg = |fg: &mut Self| -> Result<(String, STy), Trap> {
            if args.len() != 1 {
                return Err(fg.unsupported(
                    &format!("builtin `{}` with this arity", builtin.name()),
                    span,
                ));
            }
            fg.gen_expr(&args[0].value, operand_ctx)
        };
        match builtin {
            Builtin::Print => {
                let _ = one_arg(self)?;
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(self.unsupported(
                        "`print` of a non-string expression (use `str(...)`)",
                        args[0].value.span,
                    ));
                }
                let at = self.fresh("a");
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; mgh_gate_io(st, {s}, {e})?; let {at} = {ae}; mgh_charge(st, 16 + {at}.len() as u64, {s}, {e})?; mgh_write(st, &{at})?; mgh_charge(st, 16, {s}, {e})?; () }}"
                    ),
                    STy::Nil,
                ))
            }
            Builtin::Str => {
                let (ae, aty) = one_arg(self)?;
                // The argument always evaluates (side effects and
                // traps preserved, incl. Nil/Never args); the
                // result string is charged like the tree walker's
                // builtin-result charge.
                let at = self.fresh("a");
                let st2 = self.fresh("s");
                let rendered = match &aty {
                    STy::Int => format!("mgh_str_int({at})"),
                    STy::Float => format!("mgh_str_float({at})"),
                    STy::Bool => format!("mgh_str_bool({at})"),
                    STy::Nil | STy::Never => "\"nil\".to_string()".to_string(),
                    STy::Option(inner) if **inner == STy::Never => {
                        "\"Option.None\".to_string()".to_string()
                    }
                    STy::Option(inner) if **inner == STy::Never => {
                        "\"Option.None\".to_string()".to_string()
                    }
                    STy::Str => format!("{at}.to_string()"),
                    STy::Fn { .. } => "\"fn\".to_string()".to_string(),
                    STy::List(_)
                    | STy::Option(_)
                    | STy::Map(_, _)
                    | STy::Record(_)
                    | STy::Enum(_)
                    | STy::Json
                    | STy::Result(_, _) => {
                        let helper = self.g.str_helper_for(&aty).ok_or_else(|| {
                            self.unsupported("this type (native subset)", args[0].value.span)
                        })?;
                        format!("{helper}(&{at})")
                    }
                };
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {st2} = {rendered}; mgh_charge(st, 16 + {st2}.len() as u64, {s}, {e})?; {st2} }}"
                    ),
                    STy::Str,
                ))
            }
            Builtin::Assert => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Bool {
                    return Err(self.unsupported("`assert` of a non-Bool", args[0].value.span));
                }
                Ok((
                    format!(
                        "{{ if !({ae}) {{ return Err(MgTrap::coded({E0503:?}, \"assertion failed\", {s}, {e}, None)); }} mgh_charge(st, 16, {s}, {e})?; () }}"
                    ),
                    STy::Nil,
                ))
            }
            Builtin::AssertEq => {
                if args.len() != 2 {
                    return Err(self.unsupported("`assert_eq` with this arity", span));
                }
                let (le, lt, re, rt) = if Self::is_empty_coll(&args[0].value)
                    && !Self::is_empty_coll(&args[1].value)
                {
                    let (re0, rt0) = self.gen_expr(&args[1].value, operand_ctx)?;
                    let saved = self.expect.replace(rt0.clone());
                    let lhs_gen = self.gen_expr(&args[0].value, operand_ctx);
                    self.expect = saved;
                    let (le0, lt0) = lhs_gen?;
                    (le0, lt0, re0, rt0)
                } else {
                    let (le0, lt0) = self.gen_expr(&args[0].value, operand_ctx)?;
                    let saved = self.expect.replace(lt0.clone());
                    let rhs_gen = self.gen_expr(&args[1].value, operand_ctx);
                    self.expect = saved;
                    let (re0, rt0) = rhs_gen?;
                    (le0, lt0, re0, rt0)
                };
                // Ctor sides with Never payloads (`Ok(3)` vs
                // `Err("x")`) unify componentwise; regenerate
                // guided by the unified type (as in gen_binary).
                let (le, lt, re, rt) = if lt != rt {
                    match unify_ty(lt.clone(), rt.clone()) {
                        Some(u) => {
                            let saved = self.expect.replace(u.clone());
                            let lg = self.gen_expr(&args[0].value, operand_ctx);
                            let rg = self.gen_expr(&args[1].value, operand_ctx);
                            self.expect = saved;
                            let (le2v, lt2) = lg?;
                            let (re2v, rt2) = rg?;
                            let le2 = self.widen_or_err(
                                &le2v,
                                &lt2,
                                &u,
                                span,
                                "`assert_eq` on these types",
                                false,
                            )?;
                            let re2 = self.widen_or_err(
                                &re2v,
                                &rt2,
                                &u,
                                span,
                                "`assert_eq` on these types",
                                false,
                            )?;
                            (le2, u.clone(), re2, u)
                        }
                        None => (le, lt, re, rt),
                    }
                } else {
                    (le, lt, re, rt)
                };
                if lt != rt
                    || !matches!(
                        lt,
                        STy::Int
                            | STy::Bool
                            | STy::Str
                            | STy::Float
                            | STy::List(_)
                            | STy::Option(_)
                            | STy::Map(_, _)
                            | STy::Record(_)
                            | STy::Enum(_)
                            | STy::Json
                            | STy::Result(_, _)
                            | STy::Nil
                    )
                {
                    return Err(self.unsupported("`assert_eq` on these types", span));
                }
                // Tree messages render operands with debug():
                // strings are raw-quoted ("...") with NO escaping
                // (unlike Rust {:?}); Int/Bool debug == display;
                // Float renders via the format_float port.
                let (oa, ob) = if lt == STy::Str {
                    ("\\\"{}\\\"", "\\\"{}\\\"")
                } else {
                    ("{}", "{}")
                };
                let (fa, fb): (String, String) = if matches!(&lt, STy::Option(inner) if **inner == STy::Never)
                {
                    (
                        "match mg_a { Some(_) => unreachable!(), None => \"Option.None\" }"
                            .to_string(),
                        "match mg_b { Some(_) => unreachable!(), None => \"Option.None\" }"
                            .to_string(),
                    )
                } else if lt == STy::Nil {
                    // () has no Display; the failure path is
                    // unreachable (Nil == Nil always) but must
                    // compile. Tree renders Nil as `nil`.
                    (
                        "\"nil\".to_string()".to_string(),
                        "\"nil\".to_string()".to_string(),
                    )
                } else if lt == STy::Float {
                    (
                        "mgh_str_float(mg_a)".to_string(),
                        "mgh_str_float(mg_b)".to_string(),
                    )
                } else if let Some(helper) = self.g.str_helper_for(&lt) {
                    (format!("{helper}(&mg_a)"), format!("{helper}(&mg_b)"))
                } else {
                    ("mg_a".to_string(), "mg_b".to_string())
                };
                // Lists compare with the tree walker's ptr_eq
                // shortcut (NaN self-equality); other types use
                // plain inequality on the temps.
                let cond = if self.g.walker_adaptors().contains(&lt) {
                    format!("!({})", self.g.value_eq_expr(&lt, "mg_a", "mg_b", span))
                } else if let STy::Record(fields) = &lt {
                    // Records compare fieldwise (Rc deref) with
                    // the ptr_eq shortcut (NaN field self-eq).
                    if fields.is_empty() {
                        "false".to_string()
                    } else {
                        format!(
                            "!(std::rc::Rc::ptr_eq(&mg_a, &mg_b) || ({}))",
                            self.g.fields_eq_expr(fields, "mg_a", "mg_b", span)
                        )
                    }
                } else if matches!(
                    lt,
                    STy::List(_)
                        | STy::Map(_, _)
                        | STy::Result(_, _)
                        | STy::Enum(_)
                        | STy::Json
                        | STy::Fn { .. }
                ) {
                    format!("!({})", self.g.value_eq_expr(&lt, "mg_a", "mg_b", span))
                } else {
                    "mg_a != mg_b".to_string()
                };
                Ok((
                    format!(
                        "{{ let mg_a = {le}; let mg_b = {re}; if {cond} {{ let mg_m = format!(\"assertion failed: {oa} != {ob}\", {fa}, {fb}); mgh_charge(st, mg_m.len() as u64, {s}, {e})?; return Err(MgTrap::coded({E0503:?}, mg_m, {s}, {e}, None)); }} mgh_charge(st, 16, {s}, {e})?; () }}"
                    ),
                    STy::Nil,
                ))
            }
            Builtin::Len => {
                let saved_expect = self.expect.clone();
                if args.len() == 1
                    && let Some(ph) = Self::empty_placeholder(&args[0].value)
                {
                    self.expect = Some(ph);
                }
                let guided = one_arg(self);
                self.expect = saved_expect;
                let (ae, aty) = guided?;
                let at = self.fresh("a");
                let lt2 = self.fresh("l");
                let len_expr = match &aty {
                    STy::Str => format!("{at}.chars().count() as i64"),
                    STy::List(_) | STy::Map(_, _) => {
                        format!("{{ let {lt2} = {at}.borrow().len(); {lt2} as i64 }}")
                    }
                    _ => {
                        return Err(self.unsupported(
                            "`len` of a non-Str/non-List (native subset)",
                            args[0].value.span,
                        ));
                    }
                };
                Ok((
                    format!("{{ let {at} = {ae}; mgh_charge(st, 16, {s}, {e})?; {len_expr} }}"),
                    STy::Int,
                ))
            }
            Builtin::TypeOf => {
                let (ae, aty) = one_arg(self)?;
                let at = self.fresh("a");
                let lt = self.fresh("s");
                let label_expr = self.type_label_expr(&aty, &at);
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {lt} = {label_expr}; mgh_charge(st, 16 + {lt}.len() as u64, {s}, {e})?; {lt} }}"
                    ),
                    STy::Str,
                ))
            }
            Builtin::Float => {
                let (ae, aty) = one_arg(self)?;
                if !matches!(aty, STy::Int | STy::Float) {
                    return Err(
                        self.unsupported("`float` of a non-numeric value", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                Ok((
                    format!("{{ let {at} = {ae}; mgh_charge(st, 16, {s}, {e})?; {at} as f64 }}"),
                    STy::Float,
                ))
            }
            Builtin::Int => {
                let (ae, aty) = one_arg(self)?;
                let at = self.fresh("a");
                let vt = self.fresh("r");
                let expr = match aty {
                    STy::Int => {
                        format!("{{ let {at} = {ae}; mgh_charge(st, 16, {s}, {e})?; {at} }}")
                    }
                    STy::Float => format!(
                        "{{ let {at} = {ae}; let {vt} = mgh_to_int({at}, {s}, {e})?; mgh_charge(st, 16, {s}, {e})?; {vt} }}"
                    ),
                    _ => {
                        return Err(
                            self.unsupported("`int` of a non-numeric value", args[0].value.span)
                        );
                    }
                };
                Ok((expr, STy::Int))
            }
            Builtin::Push => {
                if args.len() != 2 {
                    return Err(self.unsupported("`push` with this arity", span));
                }
                let (le, lt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let elem = match &lt {
                    STy::List(elem) => (**elem).clone(),
                    _ => return Err(self.unsupported("`push` on a non-List", args[0].value.span)),
                };
                let saved = self.expect.replace(elem.clone());
                let guided = self.gen_expr(&args[1].value, operand_ctx);
                self.expect = saved;
                let (ee, et) = guided?;
                if et != elem && et != STy::Never {
                    return Err(
                        self.unsupported("`push` of a mismatched element type", args[1].value.span)
                    );
                }
                let lt2 = self.fresh("l");
                let et2 = self.fresh("e");
                Ok((
                    format!(
                        "{{ let {lt2} = {le}; let {et2} = {ee}; {lt2}.borrow_mut().push({et2}); mgh_charge(st, 16, {s}, {e})?; mgh_charge(st, 8, {s}, {e})?; () }}"
                    ),
                    STy::Nil,
                ))
            }
            Builtin::Pop => {
                let (ae, aty) = one_arg(self)?;
                let elem = match &aty {
                    STy::List(elem) => (**elem).clone(),
                    _ => return Err(self.unsupported("`pop` on a non-List", args[0].value.span)),
                };
                let at = self.fresh("a");
                let vt = self.fresh("v");
                let size_expr = self.g.size_call(&elem, &vt);
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {ot} = {at}.borrow_mut().pop(); match {ot} {{ Some({vt}) => {{ mgh_charge(st, 16 + ({size_expr}), {s}, {e})?; Some({vt}) }} None => {{ mgh_charge(st, 16, {s}, {e})?; None }} }} }}"
                    ),
                    STy::Option(Box::new(elem)),
                ))
            }
            Builtin::Range => {
                if args.len() != 2 || args.iter().any(|a| a.name.is_some()) {
                    return Err(
                        self.unsupported("`range` with these arguments (native subset)", span)
                    );
                }
                let (le, lt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (he, ht) = self.gen_expr(&args[1].value, operand_ctx)?;
                if lt != STy::Int || ht != STy::Int {
                    return Err(self.unsupported("`range` with non-Int bounds", span));
                }
                let lot = self.fresh("lo");
                let hit = self.fresh("hi");
                let vt = self.fresh("v");
                let ct = self.fresh("c");
                Ok((
                    format!(
                        "{{ let {lot} = {le}; let {hit} = {he}; let mut {vt}: Vec<i64> = Vec::new(); let mut {ct} = {lot}; while {ct} < {hit} {{ mgh_tick(st, {s}, {e})?; {vt}.push({ct}); match {ct}.checked_add(1i64) {{ Some(mg_n) => {ct} = mg_n, None => break }} }} mgh_charge(st, 16 + 24 * {vt}.len() as u64, {s}, {e})?; std::rc::Rc::new(std::cell::RefCell::new({vt})) }}"
                    ),
                    STy::List(Box::new(STy::Int)),
                ))
            }
            Builtin::ReadFile => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(
                        self.unsupported("`read_file` of a non-string path", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; mgh_gate_fs(st, {s}, {e})?; let {at} = {ae}; mgh_read_file(st, &{at}, {s}, {e})? }}"
                    ),
                    STy::Result(Box::new(STy::Str), Box::new(STy::Str)),
                ))
            }
            Builtin::WriteFile => {
                if args.len() != 2 {
                    return Err(self.unsupported("`write_file` with this arity", span));
                }
                let (pe, pty) = self.gen_expr(&args[0].value, operand_ctx)?;
                if pty != STy::Str {
                    return Err(
                        self.unsupported("`write_file` of a non-string path", args[0].value.span)
                    );
                }
                let (ce, cty) = self.gen_expr(&args[1].value, operand_ctx)?;
                if cty != STy::Str {
                    return Err(
                        self.unsupported("`write_file` of non-string contents", args[1].value.span)
                    );
                }
                let pt = self.fresh("p");
                let ct = self.fresh("c");
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; mgh_gate_fs(st, {s}, {e})?; let {pt} = {pe}; let {ct} = {ce}; mgh_write_file(st, &{pt}, &{ct}, {s}, {e})? }}"
                    ),
                    STy::Result(Box::new(STy::Nil), Box::new(STy::Str)),
                ))
            }
            Builtin::Trim => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(self.unsupported("`trim` of a non-string", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("s");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {ot} = {at}.trim().to_string(); mgh_charge(st, 16 + {ot}.len() as u64, {s}, {e})?; {ot} }}"
                    ),
                    STy::Str,
                ))
            }
            Builtin::Contains | Builtin::StartsWith | Builtin::EndsWith => {
                if args.len() != 2 {
                    return Err(self.unsupported(
                        &format!("builtin `{}` with this arity", builtin.name()),
                        span,
                    ));
                }
                let (ae, aty) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (be, bty) = self.gen_expr(&args[1].value, operand_ctx)?;
                if aty != STy::Str || bty != STy::Str {
                    return Err(self
                        .unsupported(&format!("`{}` on non-Str arguments", builtin.name()), span));
                }
                let meth = match builtin {
                    Builtin::Contains => "contains",
                    Builtin::StartsWith => "starts_with",
                    _ => "ends_with",
                };
                let at = self.fresh("a");
                let bt = self.fresh("b");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {bt} = {be}; let {rt} = {at}.{meth}(&{bt}); mgh_charge(st, 16, {s}, {e})?; {rt} }}"
                    ),
                    STy::Bool,
                ))
            }
            Builtin::Chars => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(self.unsupported("`chars` of a non-string", args[0].value.span));
                }
                let at = self.fresh("a");
                let pt = self.fresh("p");
                let charge = Self::elem_charge_expr(&STy::Str, &format!("{pt}.iter()"));
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {pt}: Vec<String> = {at}.chars().map(|c| c.to_string()).collect(); mgh_charge(st, 16 + 8 * {pt}.len() as u64 + ({charge}), {s}, {e})?; std::rc::Rc::new(std::cell::RefCell::new({pt})) }}"
                    ),
                    STy::List(Box::new(STy::Str)),
                ))
            }
            Builtin::ParseInt => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(self.unsupported("`parse_int` of a non-string", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {ot} = {at}.trim().parse::<i64>().ok(); mgh_charge(st, 16 + match &{ot} {{ Some(_) => 16, None => 0 }}, {s}, {e})?; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Int)),
                ))
            }
            Builtin::ParseFloat => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(
                        self.unsupported("`parse_float` of a non-string", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {ot} = {at}.trim().parse::<f64>().ok().filter(|v| v.is_finite()); mgh_charge(st, 16 + match &{ot} {{ Some(_) => 16, None => 0 }}, {s}, {e})?; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Float)),
                ))
            }
            Builtin::Abs => {
                let (ae, aty) = one_arg(self)?;
                let at = self.fresh("a");
                match aty {
                    STy::Int => Ok((
                        format!(
                            "{{ let {at}: i64 = {ae}; match {at}.checked_abs() {{ Some(mg_v) => {{ mgh_charge(st, 16, {s}, {e})?; mg_v }}, None => return Err(MgTrap::coded({E0601:?}, \"integer overflow\", {s}, {e}, Some(\"Magilingua never wraps silently; restructure the computation or use Float.\".to_string()))) }} }}"
                        ),
                        STy::Int,
                    )),
                    STy::Float => Ok((
                        format!(
                            "{{ let {at}: f64 = {ae}; let mg_v = {at}.abs(); mgh_charge(st, 16, {s}, {e})?; mg_v }}"
                        ),
                        STy::Float,
                    )),
                    _ => Err(self.unsupported("`abs` of a non-numeric value", args[0].value.span)),
                }
            }
            Builtin::Min | Builtin::Max => {
                if args.len() != 2 {
                    return Err(self.unsupported(
                        &format!("builtin `{}` with this arity", builtin.name()),
                        span,
                    ));
                }
                let (ae, aty) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (be, bty) = self.gen_expr(&args[1].value, operand_ctx)?;
                if aty != bty {
                    return Err(self
                        .unsupported(&format!("`{}` of mismatched types", builtin.name()), span));
                }
                let at = self.fresh("a");
                let bt = self.fresh("b");
                let rt = self.fresh("r");
                let is_min = builtin == Builtin::Min;
                let (expr, charge) = match &aty {
                    STy::Int => {
                        let cond = if is_min {
                            format!("{at} <= {bt}")
                        } else {
                            format!("{at} >= {bt}")
                        };
                        (
                            format!(
                                "{{ let {at} = {ae}; let {bt} = {be}; let {rt} = if {cond} {{ {at} }} else {{ {bt} }}; mgh_charge(st, 16, {s}, {e})?; {rt} }}"
                            ),
                            aty.clone(),
                        )
                    }
                    STy::Float => {
                        let other = if is_min { "Greater" } else { "Less" };
                        let name = builtin.name();
                        (
                            format!(
                                "{{ let {at} = {ae}; let {bt} = {be}; let {rt} = match {at}.partial_cmp(&{bt}) {{ None => return Err(MgTrap::coded({E0611:?}, \"`{name}` cannot compare its arguments\", {s}, {e}, None)), Some(mg_o) => if mg_o == std::cmp::Ordering::{other} {{ {bt} }} else {{ {at} }} }}; mgh_charge(st, 16, {s}, {e})?; {rt} }}"
                            ),
                            aty.clone(),
                        )
                    }
                    STy::Str => {
                        let cond = if is_min {
                            format!("{at} <= {bt}")
                        } else {
                            format!("{at} >= {bt}")
                        };
                        (
                            format!(
                                "{{ let {at} = {ae}; let {bt} = {be}; let {rt} = if {cond} {{ {at} }} else {{ {bt} }}; mgh_charge(st, 16 + {rt}.len() as u64, {s}, {e})?; {rt} }}"
                            ),
                            aty.clone(),
                        )
                    }
                    _ => {
                        return Err(self.unsupported(
                            &format!("`{}` of unsupported types (native subset)", builtin.name()),
                            span,
                        ));
                    }
                };
                Ok((expr, charge))
            }
            Builtin::Sort => {
                if args.len() != 1 {
                    return Err(self.unsupported("`sort` with this arity (native subset)", span));
                }
                let (ae, aty) = self.gen_expr(&args[0].value, operand_ctx)?;
                let inner = match &aty {
                    STy::List(inner) if matches!(**inner, STy::Int | STy::Float | STy::Str) => {
                        (**inner).clone()
                    }
                    _ => {
                        return Err(
                            self.unsupported("`sort` of unsupported type (native subset)", span)
                        );
                    }
                };
                let xt = self.fresh("xs");
                let yt = self.fresh("ys");
                let elem_rust = inner.rust();
                let sort_stmt = match &inner {
                    STy::Float => format!(
                        "if {yt}.iter().any(|v| v.is_nan()) {{ return Err(MgTrap::coded({E0611:?}, \"`sort` cannot compare its arguments\", {s}, {e}, None)); }} {yt}.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));"
                    ),
                    _ => format!("{yt}.sort_unstable();"),
                };
                let charge = match &inner {
                    STy::Str => {
                        format!("16 + {yt}.iter().map(|v| 24 + v.len() as u64).sum::<u64>()")
                    }
                    _ => format!("16 + 24 * {yt}.len() as u64"),
                };
                Ok((
                    format!(
                        "{{ let {xt} = {ae}; let mut {yt}: Vec<{elem_rust}> = {xt}.borrow().clone(); for _ in 0..{yt}.len() {{ mgh_tick(st, {s}, {e})?; }} {sort_stmt} mgh_charge(st, {charge}, {s}, {e})?; std::rc::Rc::new(std::cell::RefCell::new({yt})) }}"
                    ),
                    STy::List(Box::new(inner)),
                ))
            }
            Builtin::SortBy => {
                if args.len() != 2 {
                    return Err(self.unsupported("`sort_by` with this arity", span));
                }
                let (xe, xt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let elem = match &xt {
                    STy::List(e) => (**e).clone(),
                    _ => {
                        return Err(self.unsupported("`sort_by` of a non-List", args[0].value.span));
                    }
                };
                let (le, lt) = self.gen_expr(&args[1].value, operand_ctx)?;
                let (params, ret_ty) = match &lt {
                    STy::Fn { params, ret, .. } => (params.clone(), (**ret).clone()),
                    _ => {
                        return Err(self.unsupported(
                            "`sort_by` with a non-fn comparator",
                            args[1].value.span,
                        ));
                    }
                };
                if params != vec![elem.clone(), elem.clone()] || ret_ty != STy::Bool {
                    return Err(self.unsupported(
                        "`sort_by` comparator signature mismatch",
                        args[1].value.span,
                    ));
                }
                self.g.register_fn_sigs(&lt);
                let tag = helper_tag(&lt);
                let sites = self.g.lambda_sites_for_sig(&lt);
                let arms_fwd: Vec<String> = sites
                    .iter()
                    .map(|i| {
                        format!(
                            "MgFn_{tag}::Site{i}(mg_cap) => mgf_lambda_{i}(st, mg_cap, mg_x.clone(), mg_y.clone())"
                        )
                    })
                    .collect();
                let arms_rev: Vec<String> = sites
                    .iter()
                    .map(|i| {
                        format!(
                            "MgFn_{tag}::Site{i}(mg_cap) => mgf_lambda_{i}(st, mg_cap, mg_y.clone(), mg_x.clone())"
                        )
                    })
                    .collect();
                let xt2 = self.fresh("xs");
                let lt2 = self.fresh("less");
                let yt = self.fresh("ys");
                let et = self.fresh("err");
                let rt = self.fresh("rc");
                let size_expr = self.g.size_call(&STy::List(Box::new(elem.clone())), &rt);
                Ok((
                    format!(
                        "{{ let {xt2} = {xe}; let {lt2} = {le}; let mut {yt}: Vec<{}> = {xt2}.borrow().clone(); for _ in 0..{yt}.len() {{ mgh_tick(st, {s}, {e})?; }} let mut {et}: Option<MgTrap> = None; {yt}.sort_by(|mg_x, mg_y| {{ if {et}.is_some() {{ return std::cmp::Ordering::Equal; }} let mg_ord = (|| -> Result<std::cmp::Ordering, MgTrap> {{ mgh_tick(st, {s}, {e})?; mgh_enter(st, {s}, {e})?; let mg_r1 = match &*{lt2} {{ {}, _ => unreachable!() }}; st.depth -= 1; let mg_b1 = mg_r1?; if mg_b1 {{ return Ok(std::cmp::Ordering::Less); }} mgh_tick(st, {s}, {e})?; mgh_enter(st, {s}, {e})?; let mg_r2 = match &*{lt2} {{ {}, _ => unreachable!() }}; st.depth -= 1; let mg_b2 = mg_r2?; if mg_b2 {{ return Ok(std::cmp::Ordering::Greater); }} Ok(std::cmp::Ordering::Equal) }})(); match mg_ord {{ Ok(mg_o) => mg_o, Err(mg_t) => {{ {et} = Some(mg_t); std::cmp::Ordering::Equal }} }} }}); if let Some(mg_t) = {et} {{ return Err(mg_t); }} let {rt} = std::rc::Rc::new(std::cell::RefCell::new({yt})); mgh_charge(st, {size_expr}, {s}, {e})?; {rt} }}",
                        elem.rust(),
                        arms_fwd.join(", "),
                        arms_rev.join(", ")
                    ),
                    STy::List(Box::new(elem)),
                ))
            }
            Builtin::ParseJson => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(self.unsupported("`parse_json` of a non-Str", args[0].value.span));
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {rt} = mgh_json_parse(st, &{at}, {s}, {e})?; mgh_charge(st, match &{rt} {{ Ok(mg_v) => 16 + mgh_json_size(mg_v), Err(mg_m) => 32 + mg_m.len() as u64 }}, {s}, {e})?; {rt} }}"
                    ),
                    STy::Result(Box::new(STy::Json), Box::new(STy::Str)),
                ))
            }
            Builtin::ToJson => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`to_json` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let mut {ot} = String::new(); mgh_json_emit(st, &{at}, {s}, {e}, &mut {ot})?; mgh_charge(st, 16 + {ot}.len() as u64, {s}, {e})?; {ot} }}"
                    ),
                    STy::Str,
                ))
            }
            Builtin::JsonType => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_type` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {rt}: String = match &*{at} {{ MgJson::Null => \"null\".to_string(), MgJson::Bool(_) => \"bool\".to_string(), MgJson::Int(_) => \"int\".to_string(), MgJson::Float(_) => \"float\".to_string(), MgJson::Str(_) => \"string\".to_string(), MgJson::List(_) => \"array\".to_string(), MgJson::Map(_) => \"object\".to_string() }}; mgh_charge(st, 16 + {rt}.len() as u64, {s}, {e})?; {rt} }}"
                    ),
                    STy::Str,
                ))
            }
            Builtin::JsonGet => {
                if args.len() != 2 {
                    return Err(self.unsupported("`json_get` with this arity", span));
                }
                let (je, jt) = self.gen_expr(&args[0].value, operand_ctx)?;
                if jt != STy::Json {
                    return Err(self.unsupported("`json_get` of a non-Json", args[0].value.span));
                }
                let (ke, kt) = self.gen_expr(&args[1].value, operand_ctx)?;
                if kt != STy::Str {
                    return Err(
                        self.unsupported("`json_get` with a non-Str key", args[1].value.span)
                    );
                }
                let jt2 = self.fresh("j");
                let kt2 = self.fresh("k");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {jt2} = {je}; let {kt2} = {ke}; mgh_tick(st, {s}, {e})?; let {ot}: Option<std::rc::Rc<MgJson>> = match &*{jt2} {{ MgJson::Map(mg_m) => mg_m.get(&{kt2}).cloned(), _ => None }}; match &{ot} {{ Some(mg_v) => mgh_charge(st, 16 + mgh_json_size(mg_v), {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Json)),
                ))
            }
            Builtin::JsonIndex => {
                if args.len() != 2 {
                    return Err(self.unsupported("`json_index` with this arity", span));
                }
                let (je, jt) = self.gen_expr(&args[0].value, operand_ctx)?;
                if jt != STy::Json {
                    return Err(self.unsupported("`json_index` of a non-Json", args[0].value.span));
                }
                let (ke, kt) = self.gen_expr(&args[1].value, operand_ctx)?;
                if kt != STy::Int {
                    return Err(
                        self.unsupported("`json_index` with a non-Int index", args[1].value.span)
                    );
                }
                let jt2 = self.fresh("j");
                let kt2 = self.fresh("k");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {jt2} = {je}; let {kt2} = {ke}; mgh_tick(st, {s}, {e})?; let {ot}: Option<std::rc::Rc<MgJson>> = match &*{jt2} {{ MgJson::List(mg_items) => usize::try_from({kt2}).ok().and_then(|mg_idx| mg_items.get(mg_idx)).cloned(), _ => None }}; match &{ot} {{ Some(mg_v) => mgh_charge(st, 16 + mgh_json_size(mg_v), {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Json)),
                ))
            }
            Builtin::JsonStr => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_str` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {ot}: Option<String> = match &*{at} {{ MgJson::Str(mg_s) => Some(mg_s.clone()), _ => None }}; match &{ot} {{ Some(mg_v) => mgh_charge(st, 32 + mg_v.len() as u64, {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Str)),
                ))
            }
            Builtin::JsonInt => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_int` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {ot}: Option<i64> = match &*{at} {{ MgJson::Int(mg_v) => Some(*mg_v), _ => None }}; match &{ot} {{ Some(_) => mgh_charge(st, 32, {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Int)),
                ))
            }
            Builtin::JsonFloat => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_float` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {ot}: Option<f64> = match &*{at} {{ MgJson::Float(mg_v) => Some(*mg_v), MgJson::Int(mg_v) => Some(*mg_v as f64), _ => None }}; match &{ot} {{ Some(_) => mgh_charge(st, 32, {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Float)),
                ))
            }
            Builtin::JsonBool => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_bool` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {ot}: Option<bool> = match &*{at} {{ MgJson::Bool(mg_v) => Some(*mg_v), _ => None }}; match &{ot} {{ Some(_) => mgh_charge(st, 32, {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Bool)),
                ))
            }
            Builtin::JsonLen => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_len` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {ot}: Option<i64> = match &*{at} {{ MgJson::List(mg_items) => Some(mg_items.len() as i64), MgJson::Map(mg_m) => Some(mg_m.len() as i64), _ => None }}; match &{ot} {{ Some(_) => mgh_charge(st, 32, {s}, {e})?, None => mgh_charge(st, 16, {s}, {e})? }}; {ot} }}"
                    ),
                    STy::Option(Box::new(STy::Int)),
                ))
            }
            Builtin::JsonKeys => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Json {
                    return Err(self.unsupported("`json_keys` of a non-Json", args[0].value.span));
                }
                let at = self.fresh("a");
                let ot = self.fresh("o");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {ot}: Option<Vec<String>> = match &*{at} {{ MgJson::Map(mg_m) => Some(mg_m.keys().cloned().collect()), _ => None }}; match {ot} {{ Some(mg_ks) => {{ mgh_charge(st, 32 + 8 * mg_ks.len() as u64 + mg_ks.iter().map(|mg_k| 16 + mg_k.len() as u64).sum::<u64>(), {s}, {e})?; Some(std::rc::Rc::new(std::cell::RefCell::new(mg_ks))) }}, None => {{ mgh_charge(st, 16, {s}, {e})?; None }} }} }}"
                    ),
                    STy::Option(Box::new(STy::List(Box::new(STy::Str)))),
                ))
            }
            Builtin::JsonNull => {
                if !args.is_empty() {
                    return Err(self.unsupported("`json_null` with arguments", span));
                }
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; let {rt} = std::rc::Rc::new(MgJson::Null); mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::JsonFromBool => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Bool {
                    return Err(
                        self.unsupported("`json_from_bool` of a non-Bool", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {rt} = std::rc::Rc::new(MgJson::Bool({at})); mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::JsonFromInt => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Int {
                    return Err(
                        self.unsupported("`json_from_int` of a non-Int", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {rt} = std::rc::Rc::new(MgJson::Int({at})); mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::JsonFromFloat => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Float {
                    return Err(
                        self.unsupported("`json_from_float` of a non-Float", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at}: f64 = {ae}; mgh_tick(st, {s}, {e})?; if !{at}.is_finite() {{ return Err(MgTrap::coded({E0611:?}, \"`json_from_float` cannot represent a non-finite Float\", {s}, {e}, None)); }} let {rt} = std::rc::Rc::new(MgJson::Float({at})); mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::JsonFromStr => {
                let (ae, aty) = one_arg(self)?;
                if aty != STy::Str {
                    return Err(
                        self.unsupported("`json_from_str` of a non-Str", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ let {at} = {ae}; mgh_tick(st, {s}, {e})?; let {rt} = std::rc::Rc::new(MgJson::Str({at})); mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::JsonArray => {
                let (ae, aty) = one_arg(self)?;
                // Unannotated `[]` infers a default element type
                // here (List<Int>); the checker accepted it
                // against List<Json>. An empty literal has no
                // elements (and no side effects) to convert.
                let empty_never = Self::is_empty_coll(&args[0].value);
                if aty != STy::List(Box::new(STy::Json)) && !empty_never {
                    return Err(
                        self.unsupported("`json_array` of a non-List<Json>", args[0].value.span)
                    );
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                let coll = if empty_never {
                    "&vec![]".to_string()
                } else {
                    format!("&*{at}.borrow()")
                };
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {rt} = mgh_json_array(st, {coll}, {s}, {e})?; mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::JsonObject => {
                let (ae, aty) = one_arg(self)?;
                // Unannotated `[:]` gets default key/value types
                // here; the checker accepted it against
                // Map<Str, Json>. An empty literal has no
                // entries to convert.
                let empty_never = Self::is_empty_coll(&args[0].value);
                if aty != STy::Map(Box::new(STy::Str), Box::new(STy::Json)) && !empty_never {
                    return Err(self
                        .unsupported("`json_object` of a non-Map<Str, Json>", args[0].value.span));
                }
                let at = self.fresh("a");
                let rt = self.fresh("r");
                let coll = if empty_never {
                    "&std::collections::BTreeMap::new()".to_string()
                } else {
                    format!("&*{at}.borrow()")
                };
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {rt} = mgh_json_object(st, {coll}, {s}, {e})?; mgh_charge(st, mgh_json_size(&{rt}), {s}, {e})?; {rt} }}"
                    ),
                    STy::Json,
                ))
            }
            Builtin::Panic => {
                let (ae, aty) = one_arg(self)?;
                let at = self.fresh("a");
                let mt = self.fresh("m");
                let rendered = match &aty {
                    STy::Str => format!("{at}.clone()"),
                    STy::Int => format!("mgh_str_int({at})"),
                    STy::Float => format!("mgh_str_float({at})"),
                    STy::Bool => format!("mgh_str_bool({at})"),
                    STy::Nil | STy::Never => "\"nil\".to_string()".to_string(),
                    STy::Option(inner) if **inner == STy::Never => {
                        "\"Option.None\".to_string()".to_string()
                    }
                    _ => {
                        let helper = self.g.str_helper_for(&aty).ok_or_else(|| {
                            self.unsupported("this type (native subset)", args[0].value.span)
                        })?;
                        format!("{helper}(&{at})")
                    }
                };
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; let {at} = {ae}; let {mt} = {rendered}; return Err(MgTrap::coded({E0605:?}, {mt}, {s}, {e}, None)) }}"
                    ),
                    STy::Never,
                ))
            }
            Builtin::ClockMs => {
                if !args.is_empty() {
                    return Err(self.unsupported("`clock_ms` with arguments", span));
                }
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; mgh_gate_time(st, {s}, {e})?; let {rt} = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0); mgh_charge(st, 16, {s}, {e})?; {rt} }}"
                    ),
                    STy::Int,
                ))
            }
            Builtin::RandInt => {
                if args.len() != 2 {
                    return Err(self.unsupported("`rand_int` with this arity", span));
                }
                let (le, lt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (he, ht) = self.gen_expr(&args[1].value, operand_ctx)?;
                if lt != STy::Int || ht != STy::Int {
                    return Err(self.unsupported("`rand_int` with non-Int bounds", span));
                }
                let lot = self.fresh("lo");
                let hit = self.fresh("hi");
                let wt = self.fresh("w");
                let ot = self.fresh("o");
                let rt = self.fresh("r");
                Ok((
                    format!(
                        "{{ mgh_tick(st, {s}, {e})?; mgh_gate_rand(st, {s}, {e})?; let {lot} = {le}; let {hit} = {he}; if {hit} <= {lot} {{ return Err(MgTrap::coded({E0611:?}, format!(\"\x60rand_int\x60 requires low < high, found [{{}}, {{}})\", {lot}, {hit}), {s}, {e}, None)); }} let {wt} = ({hit} as i128 - {lot} as i128) as u64; let {ot} = (mgh_next_rand(st) % {wt}) as i128; let {rt} = ({lot} as i128 + {ot}) as i64; mgh_charge(st, 16, {s}, {e})?; {rt} }}"
                    ),
                    STy::Int,
                ))
            }
            Builtin::Get => {
                if args.len() != 2 {
                    return Err(self.unsupported("`get` with this arity", span));
                }
                let (me, mt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (kty, vty) = match &mt {
                    STy::Map(k, v) => ((**k).clone(), (**v).clone()),
                    _ => return Err(self.unsupported("`get` on a non-Map", args[0].value.span)),
                };
                let (ke, kty2) = self.gen_expr(&args[1].value, operand_ctx)?;
                if kty2 != kty {
                    return Err(
                        self.unsupported("`get` with a mismatched key type", args[1].value.span)
                    );
                }
                let mt2 = self.fresh("m");
                let kt2 = self.fresh("k");
                let ot = self.fresh("o");
                let charge = Self::key_charge_expr(&kty, &kt2);
                let wrap = Self::key_wrap(&kty, &kt2, args[1].value.span);
                let size_expr = self.g.size_call(&vty, "mg_v");
                Ok((
                    format!(
                        "{{ let {mt2} = {me}; let {kt2} = {ke}; mgh_charge(st, {charge}, {}, {})?; let mg_key = {wrap}; let {ot} = {mt2}.borrow().get(&mg_key).cloned(); match {ot} {{ Some(mg_v) => {{ mgh_charge(st, 16 + ({size_expr}), {s}, {e})?; Some(mg_v) }} None => {{ mgh_charge(st, 16, {s}, {e})?; None }} }} }}",
                        args[1].value.span.start, args[1].value.span.end
                    ),
                    STy::Option(Box::new(vty)),
                ))
            }
            Builtin::Has => {
                if args.len() != 2 {
                    return Err(self.unsupported("`has` with this arity", span));
                }
                let (me, mt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let kty = match &mt {
                    STy::Map(k, _) => (**k).clone(),
                    _ => return Err(self.unsupported("`has` on a non-Map", args[0].value.span)),
                };
                let (ke, kty2) = self.gen_expr(&args[1].value, operand_ctx)?;
                if kty2 != kty {
                    return Err(
                        self.unsupported("`has` with a mismatched key type", args[1].value.span)
                    );
                }
                let mt2 = self.fresh("m");
                let kt2 = self.fresh("k");
                let rt2 = self.fresh("r");
                let charge = Self::key_charge_expr(&kty, &kt2);
                let wrap = Self::key_wrap(&kty, &kt2, args[1].value.span);
                Ok((
                    format!(
                        "{{ let {mt2} = {me}; let {kt2} = {ke}; mgh_charge(st, {charge}, {}, {})?; let mg_key = {wrap}; let {rt2} = {mt2}.borrow().contains_key(&mg_key); mgh_charge(st, 16, {s}, {e})?; {rt2} }}",
                        args[1].value.span.start, args[1].value.span.end
                    ),
                    STy::Bool,
                ))
            }
            Builtin::Set => {
                if args.len() != 3 {
                    return Err(self.unsupported("`set` with this arity", span));
                }
                let (me, mt) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (kty, vty) = match &mt {
                    STy::Map(k, v) => ((**k).clone(), (**v).clone()),
                    _ => return Err(self.unsupported("`set` on a non-Map", args[0].value.span)),
                };
                let (ke, kty2) = self.gen_expr(&args[1].value, operand_ctx)?;
                if kty2 != kty {
                    return Err(
                        self.unsupported("`set` with a mismatched key type", args[1].value.span)
                    );
                }
                let saved = self.expect.replace(vty.clone());
                let guided = self.gen_expr(&args[2].value, operand_ctx);
                self.expect = saved;
                let (ve, vty2) = guided?;
                if vty2 != vty && vty2 != STy::Never {
                    return Err(
                        self.unsupported("`set` with a mismatched value type", args[2].value.span)
                    );
                }
                let mt2 = self.fresh("m");
                let kt2 = self.fresh("k");
                let vt2 = self.fresh("v");
                let charge = Self::key_charge_expr(&kty, &kt2);
                let wrap = Self::key_wrap(&kty, &kt2, args[1].value.span);
                Ok((
                    format!(
                        "{{ let {mt2} = {me}; let {kt2} = {ke}; let {vt2} = {ve}; mgh_charge(st, {charge}, {}, {})?; let mg_key = {wrap}; {mt2}.borrow_mut().insert(mg_key, {vt2}); mgh_charge(st, 16, {s}, {e})?; () }}",
                        args[1].value.span.start, args[1].value.span.end
                    ),
                    STy::Nil,
                ))
            }
            Builtin::Keys => {
                let (ae, aty) = one_arg(self)?;
                let kty = match &aty {
                    STy::Map(k, _) => (**k).clone(),
                    _ => return Err(self.unsupported("`keys` on a non-Map", args[0].value.span)),
                };
                let at = self.fresh("a");
                let ks = self.fresh("ks");
                let charge = Self::elem_charge_expr(&kty, &format!("{ks}.iter()"));
                let unwrap = match &kty {
                    STy::Int => "mgh_key_as_int",
                    STy::Bool => "mgh_key_as_bool",
                    STy::Str => "mgh_key_as_str",
                    STy::Float => "mgh_key_as_float",
                    _ => unreachable!("scalar keys only"),
                };
                Ok((
                    format!(
                        "{{ let {at} = {ae}; let {ks}: Vec<{}> = {at}.borrow().keys().map(|k| {unwrap}(k)).collect(); mgh_charge(st, 16 + 8 * {ks}.len() as u64 + ({charge}), {s}, {e})?; std::rc::Rc::new(std::cell::RefCell::new({ks})) }}",
                        kty.rust()
                    ),
                    STy::List(Box::new(kty)),
                ))
            }
            Builtin::Split => {
                if args.len() != 2 {
                    return Err(self.unsupported("`split` with this arity", span));
                }
                let (te, tty) = self.gen_expr(&args[0].value, operand_ctx)?;
                let (se, sty2) = self.gen_expr(&args[1].value, operand_ctx)?;
                if tty != STy::Str || sty2 != STy::Str {
                    return Err(self.unsupported("`split` on non-Str arguments", span));
                }
                let tt = self.fresh("t");
                let st2 = self.fresh("s");
                let pt = self.fresh("p");
                let charge = Self::elem_charge_expr(&STy::Str, &format!("{pt}.iter()"));
                Ok((
                    format!(
                        "{{ let {tt} = {te}; let {st2} = {se}; let {pt}: Vec<String> = if {st2}.is_empty() {{ {tt}.chars().map(|c| c.to_string()).collect() }} else {{ {tt}.split(&{st2}).map(|s| s.to_string()).collect() }}; mgh_charge(st, 16 + 8 * {pt}.len() as u64 + ({charge}), {s}, {e})?; std::rc::Rc::new(std::cell::RefCell::new({pt})) }}"
                    ),
                    STy::List(Box::new(STy::Str)),
                ))
            }
            Builtin::Join => {
                if args.len() != 2 {
                    return Err(self.unsupported("`join` with this arity", span));
                }
                let saved_expect = self.expect.clone();
                if Self::is_empty_coll(&args[0].value) {
                    self.expect = Some(STy::List(Box::new(STy::Str)));
                }
                let guided = self.gen_expr(&args[0].value, operand_ctx);
                self.expect = saved_expect;
                let (le, lt) = guided?;
                let elem = match &lt {
                    STy::List(elem) => (**elem).clone(),
                    _ => return Err(self.unsupported("`join` on a non-List", args[0].value.span)),
                };
                if elem != STy::Str {
                    return Err(self.unsupported(
                        "`join` of a non-Str list (native subset)",
                        args[0].value.span,
                    ));
                }
                let (se, sty2) = self.gen_expr(&args[1].value, operand_ctx)?;
                if sty2 != STy::Str {
                    return Err(
                        self.unsupported("`join` with a non-Str separator", args[1].value.span)
                    );
                }
                let lt2 = self.fresh("l");
                let st2 = self.fresh("s");
                let jt = self.fresh("j");
                Ok((
                    format!(
                        "{{ let {lt2} = {le}; let {st2} = {se}; let {jt} = {lt2}.borrow().join(&{st2}); mgh_charge(st, 16 + {jt}.len() as u64, {s}, {e})?; {jt} }}"
                    ),
                    STy::Str,
                ))
            }
        }
    }

    /// Rust expression computing the `type_of` label for a
    /// value at `place`, mirroring `value_type_label`
    /// (lists recurse on the first element).
    /// Wrap `expr` (typed `from`) with a Never-widening
    /// conversion to `to` when `from` unifies to `to`;
    /// identity when already equal/Never; else fail closed.
    /// `preserve_rc` restricts to conversions that rebuild no
    /// List/Map Rc (required at value-escaping sites).
    fn widen_or_err(
        &self,
        expr: &str,
        from: &STy,
        to: &STy,
        span: Span,
        msg: &str,
        preserve_rc: bool,
    ) -> Result<String, Trap> {
        if from == to || *from == STy::Never {
            return Ok(expr.to_string());
        }
        // Widening conversions do not rebuild closure
        // values (site identity would be lost); unequal `fn`
        // types fail closed at escaping sites and convert
        // only via the identity path above.
        if matches!(from, STy::Fn { .. }) || matches!(to, STy::Fn { .. }) {
            return Err(self.unsupported(msg, span));
        }
        if preserve_rc && !widen_preserves_rc(from, to) {
            return Err(self.unsupported(msg, span));
        }
        match unify_ty(from.clone(), to.clone()) {
            Some(u) if u == *to => Ok(format!(
                "{{ let mg_w = {expr}; {} }}",
                self.g.widen_call(from, to, "&mg_w")
            )),
            _ => Err(self.unsupported(msg, span)),
        }
    }

    /// Generate a block, guiding empty-collection tails by
    /// the evidence type when present (see gen_if/gen_match).
    fn gen_branch_guided(
        &mut self,
        block: &Block,
        ctx: Ctx,
        evidence: &Option<STy>,
    ) -> Result<(String, STy), Trap> {
        match evidence {
            Some(ev) => {
                let saved = self.expect.replace(ev.clone());
                let r = self.gen_block_value(block, ctx);
                self.expect = saved;
                r
            }
            None => self.gen_block_value(block, ctx),
        }
    }

    fn type_label_expr(&mut self, ty: &STy, place: &str) -> String {
        match ty {
            STy::List(elem) => {
                let p = self.fresh("p");
                let e = self.fresh("e");
                let inner = self.type_label_expr(elem, &e);
                format!(
                    "{{ let {p} = {place}; if {p}.borrow().is_empty() {{ \"List\".to_string() }} else {{ let {e} = {p}.borrow()[0].clone(); format!(\"List<{{}}>\", {inner}) }} }}"
                )
            }
            STy::Enum(name) => format!("{name:?}.to_string()"),
            other => format!("{:?}.to_string()", other.label()),
        }
    }

    fn gen_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        _span: Span,
        ctx: Ctx,
    ) -> Result<(String, STy), Trap> {
        let operand_ctx = Ctx {
            stmt_pos: false,
            breakable: false,
            in_contract: ctx.in_contract,
        };
        let (se, sty) = self.gen_expr(scrutinee, operand_ctx)?;
        if !matches!(
            sty,
            STy::Int
                | STy::Bool
                | STy::Str
                | STy::Float
                | STy::List(_)
                | STy::Option(_)
                | STy::Map(_, _)
                | STy::Record(_)
                | STy::Enum(_)
                | STy::Result(_, _)
                | STy::Fn { .. }
                | STy::Nil
        ) {
            return Err(self.unsupported("match on a non-scalar value", scrutinee.span));
        }
        let tmp = self.fresh("scrut");
        // Enum values are Rc-wrapped: match on an owned clone so
        // bindings move payloads by value.
        let (se, sty) = match &sty {
            STy::Enum(name) => (format!("(*{se}).clone()"), STy::Enum(name.clone())),
            _ => (se, sty),
        };
        let scrut_decl_ty = match &sty {
            STy::Enum(name) => format!("MgEnum_{}", rust_ident(name)),
            other => other.rust(),
        };
        // Evidence pre-pass (codegen only): types of
        // non-empty arm bodies guide empty-collection bodies
        // in the main pass.
        let mut match_evidence: Option<STy> = None;
        for arm in arms {
            if expr_is_empty_coll(&arm.body) {
                continue;
            }
            self.scopes.push(BTreeMap::new());
            self.str_pat_guards.clear();
            let pat_res = self.gen_pattern(&arm.pattern, sty.clone());
            let body_res = match pat_res {
                Ok(_) => {
                    let _ = std::mem::take(&mut self.str_pat_guards);
                    self.gen_expr(
                        &arm.body,
                        Ctx {
                            stmt_pos: false,
                            breakable: false,
                            in_contract: ctx.in_contract,
                        },
                    )
                }
                Err(t) => Err(t),
            };
            self.scopes.pop();
            let (_, bty) = body_res?;
            if bty != STy::Never {
                match_evidence = match match_evidence {
                    None => Some(bty),
                    Some(prev) => unify_ty(prev, bty),
                };
            }
        }
        let mut result_ty: Option<STy> = None;
        let mut rust_arms = String::new();
        for arm in arms {
            self.scopes.push(BTreeMap::new());
            self.str_pat_guards.clear();
            let pat = self.gen_pattern(&arm.pattern, sty.clone());
            let pat = match pat {
                Ok(p) => p,
                Err(trap) => {
                    self.scopes.pop();
                    return Err(trap);
                }
            };
            // Synthetic string-pattern guards are part of the
            // pattern match and compose before any user guard.
            let synth_guards = std::mem::take(&mut self.str_pat_guards);
            let user_guard = match &arm.guard {
                Some(guard) => {
                    let (g, gty) = match self.gen_expr(guard, operand_ctx) {
                        Ok(v) => v,
                        Err(trap) => {
                            self.scopes.pop();
                            return Err(trap);
                        }
                    };
                    if gty != STy::Bool {
                        self.scopes.pop();
                        return Err(self.unsupported("non-Bool match guard", guard.span));
                    }
                    Some(g)
                }
                None => None,
            };
            let guard_s = match (synth_guards.is_empty(), user_guard) {
                (true, None) => String::new(),
                (true, Some(g)) => format!(" if {g}"),
                (false, None) => format!(" if {}", synth_guards.join(" && ")),
                (false, Some(g)) => format!(" if {} && {g}", synth_guards.join(" && ")),
            };
            let body_ctx = Ctx {
                stmt_pos: false,
                breakable: false,
                in_contract: ctx.in_contract,
            };
            let body = if expr_is_empty_coll(&arm.body) {
                match &match_evidence {
                    Some(ev) => {
                        let saved = self.expect.replace(ev.clone());
                        let r = self.gen_expr(&arm.body, body_ctx);
                        self.expect = saved;
                        r
                    }
                    None => self.gen_expr(&arm.body, body_ctx),
                }
            } else {
                self.gen_expr(&arm.body, body_ctx)
            };
            let (mut body_s, mut body_ty) = match body {
                Ok(v) => v,
                Err(trap) => {
                    self.scopes.pop();
                    return Err(trap);
                }
            };
            // Bodies whose inferred type differs from the
            // evidence type (e.g. `[Ok(1)]` beside `[Err("x")]`)
            // regenerate guided by it so arm Rust types line
            // up (codegen only; the discarded generation emits
            // nothing).
            if let Some(ev) = &match_evidence
                && body_ty != *ev
                && body_ty != STy::Never
            {
                let saved = self.expect.replace(ev.clone());
                let regen = self.gen_expr(&arm.body, body_ctx);
                self.expect = saved;
                match regen {
                    Ok((s2, t2)) if t2 == *ev || t2 == STy::Never => {
                        body_s = s2;
                        body_ty = t2;
                    }
                    Ok((s2, t2)) => {
                        // Guidance cannot retype this body
                        // (e.g. a variable carrying a Never-sided
                        // type): widen by conversion when
                        // possible, else fail closed cleanly.
                        match self.widen_or_err(
                            &s2,
                            &t2,
                            ev,
                            arm.span,
                            "match arms of different types",
                            true,
                        ) {
                            Ok(w) => {
                                body_s = w;
                                body_ty = ev.clone();
                            }
                            Err(trap) => {
                                self.scopes.pop();
                                return Err(trap);
                            }
                        }
                    }
                    Err(trap) => {
                        self.scopes.pop();
                        return Err(trap);
                    }
                }
            }
            self.scopes.pop();
            result_ty = Some(match result_ty {
                None => body_ty,
                Some(prev) => unify_ty(prev, body_ty)
                    .ok_or_else(|| self.unsupported("match arms of different types", arm.span))?,
            });
            rust_arms.push_str(&format!("{pat}{guard_s} => {body_s}, "));
        }
        let ty = result_ty.unwrap_or(STy::Nil);
        Ok((
            format!(
                "{{ let {tmp}: {} = {se}; match {tmp} {{ {rust_arms} }} }}",
                scrut_decl_ty
            ),
            ty,
        ))
    }

    fn gen_pattern(&mut self, pattern: &Pattern, scrut_ty: STy) -> Result<String, Trap> {
        match pattern {
            Pattern::Int(v, _) => {
                if scrut_ty != STy::Int {
                    return Err(
                        self.unsupported("Int pattern on a non-Int scrutinee", pattern.span())
                    );
                }
                Ok(Self::int_lit(*v))
            }
            Pattern::Bool(v, _) => {
                if scrut_ty != STy::Bool {
                    return Err(
                        self.unsupported("Bool pattern on a non-Bool scrutinee", pattern.span())
                    );
                }
                Ok(v.to_string())
            }
            Pattern::Float(v, _) => {
                if scrut_ty != STy::Float {
                    return Err(
                        self.unsupported("Float pattern on a non-Float scrutinee", pattern.span())
                    );
                }
                Ok(Self::float_lit(*v))
            }
            Pattern::Bind(name, _) => {
                self.bind(name, scrut_ty);
                Ok(format!("v_{name}"))
            }
            Pattern::Variant { path, args, .. } => {
                let last = path.last().map(String::as_str).unwrap_or("");
                match &scrut_ty {
                    STy::Option(inner) => {
                        if last == "Some" && args.len() == 1 {
                            let inner_pat = self.gen_pattern(&args[0], (**inner).clone())?;
                            return Ok(format!("Some({inner_pat})"));
                        }
                        if last == "None" && args.is_empty() {
                            return Ok("None".to_string());
                        }
                    }
                    STy::Result(ok, err) => {
                        if last == "Ok" && args.len() == 1 {
                            let inner_pat = self.gen_pattern(&args[0], (**ok).clone())?;
                            return Ok(format!("Ok({inner_pat})"));
                        }
                        if last == "Err" && args.len() == 1 {
                            let inner_pat = self.gen_pattern(&args[0], (**err).clone())?;
                            return Ok(format!("Err({inner_pat})"));
                        }
                    }
                    STy::Enum(name) => {
                        let variants = self.g.enums.get(name).expect("registered");
                        if let Some((_, payload)) = variants.iter().find(|(n, _)| n == last) {
                            if args.len() != payload.len() {
                                return Err(self.unsupported(
                                    "variant pattern with the wrong arity",
                                    pattern.span(),
                                ));
                            }
                            let mut subs: Vec<String> = Vec::new();
                            for (sub, pty) in args.iter().zip(payload.iter()) {
                                subs.push(self.gen_pattern(sub, pty.clone())?);
                            }
                            if subs.is_empty() {
                                return Ok(format!(
                                    "MgEnum_{}::{}",
                                    rust_ident(name),
                                    enum_variant_rust(last)
                                ));
                            }
                            return Ok(format!(
                                "MgEnum_{}::{}({})",
                                rust_ident(name),
                                enum_variant_rust(last),
                                subs.join(", ")
                            ));
                        }
                    }
                    _ => {}
                }
                Err(self.unsupported("this pattern (native subset)", pattern.span()))
            }
            Pattern::Str(s, _) => {
                if scrut_ty != STy::Str {
                    return Err(
                        self.unsupported("string pattern on a non-Str scrutinee", pattern.span())
                    );
                }
                // Rust has no `String` literal patterns (and on
                // `&str` the binding modes would change types):
                // bind the value to a synthetic temp — the
                // `mg_sp*` name cannot collide with user
                // bindings, which are `v_`-prefixed, and is not
                // registered in Magilingua scope — and let
                // `gen_match` compose the equality as a guard.
                // Works at any pattern depth (Option/Enum/Result
                // payloads); the guard is pure, so composition
                // order vs a user guard is unobservable except
                // charges, of which the synthetic side has none.
                let tmp = self.fresh("sp");
                self.str_pat_guards.push(format!("{tmp} == {s:?}"));
                Ok(tmp)
            }
            Pattern::Nil(_) => {
                if scrut_ty != STy::Nil {
                    return Err(
                        self.unsupported("Nil pattern on a non-Nil scrutinee", pattern.span())
                    );
                }
                Ok("()".to_string())
            }
            Pattern::Wild(_) => Ok("_".to_string()),
        }
    }
}

/// Rust boolean expression for equality of two places of the
/// given subset type, mirroring `values_equal_at`: shared
/// containers (List/Map/Enum/Record) shortcut on `ptr_eq`
/// (so NaN-containing shared values self-equal), then compare
/// contents. Used for record fieldwise comparison, where a
/// plain `==` on an `Rc` field would be pointer equality.
impl<'a> Gen<'a> {
    fn value_eq_expr(&self, ty: &STy, a: &str, b: &str, span: Span) -> String {
        if self.walker_adaptors().contains(ty) {
            return format!(
                "mgh_eq_walk({}, {}, {}, {})?",
                self.node_expr(ty, a),
                self.node_expr(ty, b),
                span.start,
                span.end
            );
        }
        let enums = &self.enums;
        match ty {
            // Lists compare elementwise (zip) after the ptr_eq
            // shortcut: derived Vec equality would miss the
            // shortcut for shared NaN-containing elements. The
            // loop (not `.all()`) keeps element `?` propagations
            // (walker/Json equality) in the enclosing Result
            // function — a bool closure cannot use `?` (E0277).
            STy::List(elem) => format!(
                "std::rc::Rc::ptr_eq(&{a}, &{b}) || {{ let mg_b1 = {a}.borrow(); let mg_b2 = {b}.borrow(); if mg_b1.len() != mg_b2.len() {{ false }} else {{ let mut mg_ok = true; for (mg_x, mg_y) in mg_b1.iter().zip(mg_b2.iter()) {{ if !({}) {{ mg_ok = false; break; }} }} mg_ok }} }}",
                self.value_eq_expr(elem, "mg_x", "mg_y", span)
            ),
            // Maps compare entrywise in key order (both sides are
            // BTreeMaps over the same MgKey order) after the
            // ptr_eq shortcut. Loop form for the same `?` reason
            // as lists; key mismatch short-circuits before the
            // value comparison, matching the tree walker's
            // missing-key false.
            STy::Map(_, v) => format!(
                "std::rc::Rc::ptr_eq(&{a}, &{b}) || {{ let mg_b1 = {a}.borrow(); let mg_b2 = {b}.borrow(); if mg_b1.len() != mg_b2.len() {{ false }} else {{ let mut mg_ok = true; for ((mg_k1, mg_v1), (mg_k2, mg_v2)) in mg_b1.iter().zip(mg_b2.iter()) {{ if mg_k1 != mg_k2 || !({}) {{ mg_ok = false; break; }} }} mg_ok }} }}",
                self.value_eq_expr(v, "mg_v1", "mg_v2", span)
            ),
            STy::Option(inner) => format!(
                "match (&{a}, &{b}) {{ (Some(mg_x), Some(mg_y)) => {}, (None, None) => true, _ => false }}",
                self.value_eq_expr(inner, "mg_x", "mg_y", span)
            ),
            STy::Json => format!(
                "std::rc::Rc::ptr_eq(&{a}, &{b}) || mgh_json_eq(&{a}, &{b}, 0, {}, {})?",
                span.start, span.end
            ),
            STy::Result(ok, err) => format!(
                "match (&{a}, &{b}) {{ (Ok(mg_x), Ok(mg_y)) => {}, (Err(mg_x), Err(mg_y)) => {}, _ => false }}",
                self.value_eq_expr(ok, "mg_x", "mg_y", span),
                self.value_eq_expr(err, "mg_x", "mg_y", span)
            ),
            STy::Enum(name) => match enums.get(name) {
                Some(variants) => {
                    // `.as_ref()` normalizes owned Rc places and
                    // reference places alike to `&MgEnum_<name>`.
                    let mut arms = format!("match ({a}.as_ref(), {b}.as_ref()) {{ ");
                    for (vname, payload) in variants {
                        let rv = enum_variant_rust(vname);
                        let pbinds: Vec<String> =
                            (0..payload.len()).map(|i| format!("p{i}")).collect();
                        let qbinds: Vec<String> =
                            (0..payload.len()).map(|i| format!("q{i}")).collect();
                        let er = rust_ident(name);
                        let pat = |binds: &[String]| {
                            if binds.is_empty() {
                                format!("MgEnum_{er}::{rv}")
                            } else {
                                format!("MgEnum_{er}::{rv}({})", binds.join(", "))
                            }
                        };
                        let conj: Vec<String> = payload
                            .iter()
                            .enumerate()
                            .map(|(i, pty)| {
                                format!(
                                    "({})",
                                    self.value_eq_expr(pty, &pbinds[i], &qbinds[i], span)
                                )
                            })
                            .collect();
                        let body = if conj.is_empty() {
                            "true".to_string()
                        } else {
                            conj.join(" && ")
                        };
                        arms.push_str(&format!(
                            "({}, {}) => {}, ",
                            pat(&pbinds),
                            pat(&qbinds),
                            body
                        ));
                    }
                    arms.push_str("_ => false }");
                    format!("std::rc::Rc::ptr_eq(&{a}, &{b}) || {arms}")
                }
                None => format!("std::rc::Rc::ptr_eq(&{a}, &{b}) || *{a} == *{b}"),
            },
            STy::Record(fields) => {
                if fields.is_empty() {
                    "true".to_string()
                } else {
                    format!(
                        "std::rc::Rc::ptr_eq(&{a}, &{b}) || ({})",
                        self.fields_eq_expr(fields, a, b, span)
                    )
                }
            }
            STy::Fn { .. } => {
                // Site identity + capture values (tree
                // parity): same-site closures compare capture
                // fields with the shared-captures ptr
                // shortcut; different sites are unequal.
                let tag = helper_tag(ty);
                // `.as_ref()` normalizes owned Rc places and
                // reference places (list/map iterator items are
                // `&Rc<MgFn<..>>`, where `&*` would yield
                // `&Rc<..>` and the Site patterns mismatch).
                let mut arms = format!("match ({a}.as_ref(), {b}.as_ref()) {{ ");
                for site_idx in self.lambda_sites_for_sig(ty) {
                    let site = self.lambda_sites.borrow()[site_idx].clone();
                    let fields: Vec<(String, STy)> = site.captures_list();
                    let body = if fields.is_empty() {
                        "true".to_string()
                    } else {
                        format!(
                            "std::rc::Rc::ptr_eq(mg_ca, mg_cb) || ({})",
                            self.fields_eq_expr(&fields, "mg_ca", "mg_cb", span)
                        )
                    };
                    arms.push_str(&format!(
                        "(MgFn_{tag}::Site{site_idx}(mg_ca), MgFn_{tag}::Site{site_idx}(mg_cb)) => {body}, "
                    ));
                }
                arms.push_str("_ => false }");
                format!("std::rc::Rc::ptr_eq(&{a}, &{b}) || {arms}")
            }
            _ => format!("{a} == {b}"),
        }
    }

    fn fields_eq_expr(&self, fields: &[(String, STy)], a: &str, b: &str, span: Span) -> String {
        // Each conjunct is parenthesized: field comparisons may
        // be top-level `||` forms, and `&&` binds tighter.
        fields
            .iter()
            .map(|(n, ty)| {
                format!(
                    "({})",
                    self.value_eq_expr(ty, &format!("{a}.f_{n}"), &format!("{b}.f_{n}"), span)
                )
            })
            .collect::<Vec<_>>()
            .join(" && ")
    }
}

fn unify_ty(a: STy, b: STy) -> Option<STy> {
    match (a, b) {
        (x, y) if x == y => Some(x),
        (STy::Never, other) | (other, STy::Never) => Some(other),
        (STy::Option(x), STy::Option(y)) => unify_ty(*x, *y).map(|u| STy::Option(Box::new(u))),
        (STy::Result(ok_a, err_a), STy::Result(ok_b, err_b)) => {
            match (unify_ty(*ok_a, *ok_b), unify_ty(*err_a, *err_b)) {
                (Some(ok), Some(err)) => Some(STy::Result(Box::new(ok), Box::new(err))),
                _ => None,
            }
        }
        (STy::Map(k_a, v_a), STy::Map(k_b, v_b)) => {
            match (unify_ty(*k_a, *k_b), unify_ty(*v_a, *v_b)) {
                (Some(k), Some(v)) => Some(STy::Map(Box::new(k), Box::new(v))),
                _ => None,
            }
        }
        (STy::List(a), STy::List(b)) => unify_ty(*a, *b).map(|u| STy::List(Box::new(u))),
        _ => None,
    }
}
