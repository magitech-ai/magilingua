//! Checked, resolved types and the semantic interface that agents consume.

use std::collections::{BTreeMap, BTreeSet};

use crate::span::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Int,
    Float,
    Bool,
    Str,
    Nil,
    List(Box<Type>),
    Map(Box<Type>, Box<Type>),
    Option(Box<Type>),
    Result(Box<Type>, Box<Type>),
    Record(BTreeMap<String, Type>),
    Enum(String),
    /// A JSON value tree (the `Json` dynamic type): produced by
    /// `parse_json`, consumed by the `json_*` accessors and
    /// `to_json`. Not a map key, not ordered; equality is
    /// structural. See `crate::runtime::JsonValue`.
    Json,
    /// A callable value: parameter types, result type, and
    /// the effect set a call through this type may perform
    /// (the lambda's declared effects, or its inferred set
    /// when undeclared). Calling through an `Fn` type adds
    /// exactly this set to the caller's inferred effects.
    Fn {
        params: Vec<Type>,
        ret: Box<Type>,
        effects: BTreeSet<Effect>,
    },
    /// The type of expressions that never produce a value (`return`, `panic`).
    /// `Never` is assignable to every type, which keeps control-flow code
    /// predictable without requiring the checker to prove termination.
    Never,
}

impl Type {
    pub fn render(&self) -> String {
        match self {
            Type::Int => "Int".into(),
            Type::Float => "Float".into(),
            Type::Bool => "Bool".into(),
            Type::Str => "Str".into(),
            Type::Nil => "Nil".into(),
            Type::List(t) => format!("List<{}>", t.render()),
            Type::Map(k, v) => format!("Map<{}, {}>", k.render(), v.render()),
            Type::Option(t) => format!("Option<{}>", t.render()),
            Type::Result(t, e) => format!("Result<{}, {}>", t.render(), e.render()),
            Type::Record(fields) => {
                let inner = fields
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v.render()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{{ {inner} }}")
            }
            Type::Enum(name) => name.clone(),
            Type::Json => "Json".into(),
            Type::Fn {
                params,
                ret,
                effects,
            } => {
                let params = params
                    .iter()
                    .map(Type::render)
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut rendered = format!("fn({params}) -> {}", ret.render());
                if !effects.is_empty() {
                    rendered.push_str(&format!(" effects({})", Effect::list(effects)));
                }
                rendered
            }
            Type::Never => "Never".into(),
        }
    }

    pub fn is_map_key(&self) -> bool {
        matches!(self, Type::Int | Type::Bool | Type::Str)
    }
}

pub(crate) fn compatible(actual: &Type, expected: &Type) -> bool {
    if actual == expected || matches!(actual, Type::Never) {
        return true;
    }
    match (actual, expected) {
        (Type::List(a), Type::List(b)) => compatible(a, b),
        (Type::Map(ak, av), Type::Map(bk, bv)) => compatible(ak, bk) && compatible(av, bv),
        (Type::Option(a), Type::Option(b)) => compatible(a, b),
        (Type::Result(ok_a, err_a), Type::Result(ok_b, err_b)) => {
            compatible(ok_a, ok_b) && compatible(err_a, err_b)
        }
        (Type::Record(a), Type::Record(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| compatible(v, other)))
        }
        (
            Type::Fn {
                params: pa,
                ret: ra,
                effects: ea,
            },
            Type::Fn {
                params: pb,
                ret: rb,
                effects: eb,
            },
        ) => {
            pa.len() == pb.len()
                && pa.iter().zip(pb.iter()).all(|(x, y)| compatible(x, y))
                && compatible(ra, rb)
                && ea.is_subset(eb)
        }
        _ => false,
    }
}

/// Least upper bound used for `if` branches, list literals and match arms.
pub(crate) fn join(a: &Type, b: &Type) -> Option<Type> {
    if a == b {
        return Some(a.clone());
    }
    if matches!(a, Type::Never) {
        return Some(b.clone());
    }
    if matches!(b, Type::Never) {
        return Some(a.clone());
    }
    match (a, b) {
        (Type::List(a), Type::List(b)) => join(a, b).map(|t| Type::List(Box::new(t))),
        (Type::Map(ak, av), Type::Map(bk, bv)) => {
            let k = join(ak, bk)?;
            let v = join(av, bv)?;
            Some(Type::Map(Box::new(k), Box::new(v)))
        }
        (Type::Option(a), Type::Option(b)) => join(a, b).map(|t| Type::Option(Box::new(t))),
        (Type::Result(oa, ea), Type::Result(ob, eb)) => {
            let ok = join(oa, ob)?;
            let err = join(ea, eb)?;
            Some(Type::Result(Box::new(ok), Box::new(err)))
        }
        (Type::Record(a), Type::Record(b)) if a.len() == b.len() => {
            let mut fields = BTreeMap::new();
            for (key, value) in a {
                let other = b.get(key)?;
                fields.insert(key.clone(), join(value, other)?);
            }
            Some(Type::Record(fields))
        }
        (
            Type::Fn {
                params: pa,
                ret: ra,
                effects: ea,
            },
            Type::Fn {
                params: pb,
                ret: rb,
                effects: eb,
            },
        ) if pa.len() == pb.len()
            && pa
                .iter()
                .zip(pb.iter())
                .all(|(x, y)| compatible(x, y) && compatible(y, x)) =>
        {
            let ret = join(ra, rb)?;
            let mut params = Vec::new();
            for (x, y) in pa.iter().zip(pb.iter()) {
                params.push(join(x, y)?);
            }
            Some(Type::Fn {
                params,
                ret: Box::new(ret),
                effects: ea.union(eb).copied().collect(),
            })
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct EnumInfo {
    pub name: String,
    pub variants: Vec<(String, Vec<Type>, Span)>,
    pub span: Span,
}

impl EnumInfo {
    pub fn variant(&self, name: &str) -> Option<&(String, Vec<Type>, Span)> {
        self.variants.iter().find(|(n, _, _)| n == name)
    }
}

#[derive(Clone, Debug)]
pub struct FnSig {
    pub name: String,
    pub params: Vec<(String, Type, Span)>,
    pub ret: Type,
    pub declared_effects: Option<BTreeSet<Effect>>,
    pub effect_spans: Vec<Span>,
    pub requires_spans: Vec<Span>,
    pub ensures_spans: Vec<Span>,
    pub span: Span,
    pub name_span: Span,
    pub doc: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TestInfo {
    pub name: String,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Checked {
    pub enums: BTreeMap<String, EnumInfo>,
    pub aliases: BTreeMap<String, Type>,
    pub functions: BTreeMap<String, FnSig>,
    pub globals: BTreeMap<String, Type>,
    pub tests: Vec<TestInfo>,
    pub docs: BTreeMap<String, String>,
    pub effects: BTreeMap<String, BTreeSet<Effect>>,
    pub startup_effects: BTreeSet<Effect>,
    pub main_effects: BTreeSet<Effect>,
}

macro_rules! effects {
    ($( $variant:ident => $name:literal ),+ $(,)?) => {
        /// Capabilities in lexical order, as exposed by describe and its interface hash.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub enum Effect { $( $variant ),+ }

        impl Effect {
            pub const ALL: &'static [Self] = &[ $( Self::$variant ),+ ];

            pub fn name(self) -> &'static str {
                match self { $( Self::$variant => $name, )+ }
            }

            pub fn parse(name: &str) -> Option<Self> {
                match name {
                    $( $name => Some(Self::$variant), )+
                    _ => None,
                }
            }
        }
    };
}

effects! {
    Fs => "fs",
    Io => "io",
    Rand => "rand",
    Time => "time",
}

impl Effect {
    pub fn list<'a>(effects: impl IntoIterator<Item = &'a Self>) -> String {
        effects
            .into_iter()
            .map(|effect| effect.name())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl std::fmt::Display for Effect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(fields: &[(&str, Type)]) -> Type {
        Type::Record(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn compatible_never_is_assignable_to_everything_not_from() {
        assert!(compatible(&Type::Never, &Type::Int));
        assert!(compatible(&Type::Never, &Type::List(Box::new(Type::Str))));
        assert!(!compatible(&Type::Int, &Type::Never));
        assert!(!compatible(
            &Type::List(Box::new(Type::Int)),
            &Type::List(Box::new(Type::Never))
        ));
    }

    #[test]
    fn compatible_structural() {
        assert!(compatible(&Type::Int, &Type::Int));
        assert!(!compatible(&Type::Int, &Type::Float));
        assert!(compatible(
            &Type::List(Box::new(Type::Int)),
            &Type::List(Box::new(Type::Int))
        ));
        assert!(!compatible(
            &Type::Map(Box::new(Type::Str), Box::new(Type::Int)),
            &Type::Map(Box::new(Type::Str), Box::new(Type::Bool))
        ));
        assert!(compatible(
            &record(&[("x", Type::Int)]),
            &record(&[("x", Type::Int)])
        ));
        assert!(!compatible(
            &record(&[("x", Type::Int)]),
            &record(&[("y", Type::Int)])
        ));
        assert!(!compatible(
            &record(&[("x", Type::Int)]),
            &record(&[("x", Type::Int), ("y", Type::Bool)])
        ));
    }

    #[test]
    fn join_least_upper_bound() {
        assert_eq!(join(&Type::Int, &Type::Int), Some(Type::Int));
        assert_eq!(join(&Type::Never, &Type::Bool), Some(Type::Bool));
        assert_eq!(join(&Type::Str, &Type::Never), Some(Type::Str));
        assert_eq!(join(&Type::Int, &Type::Float), None);
        assert_eq!(
            join(
                &Type::List(Box::new(Type::Never)),
                &Type::List(Box::new(Type::Int))
            ),
            Some(Type::List(Box::new(Type::Int)))
        );
        assert_eq!(
            join(
                &Type::Option(Box::new(Type::Int)),
                &Type::Option(Box::new(Type::Str))
            ),
            None
        );
        assert_eq!(
            join(
                &record(&[("x", Type::Never), ("y", Type::Bool)]),
                &record(&[("x", Type::Int), ("y", Type::Bool)])
            ),
            Some(record(&[("x", Type::Int), ("y", Type::Bool)]))
        );
        // Disjoint keys at equal length cannot join.
        assert_eq!(
            join(&record(&[("x", Type::Int)]), &record(&[("y", Type::Int)])),
            None
        );
        assert_eq!(
            join(
                &Type::Result(Box::new(Type::Int), Box::new(Type::Str)),
                &Type::Result(Box::new(Type::Int), Box::new(Type::Bool))
            ),
            None
        );
    }
}
