//! The Magilingua surface AST. Every node carries an exact byte span: diagnostics,
//! contracts, and effect errors all point at the node that caused them.

use crate::span::Span;
use crate::token::Comment;

pub struct Program {
    pub items: Vec<Item>,
    pub comments: Vec<Comment>,
}

#[derive(Clone, Debug)]
pub enum Item {
    Fn(FnDecl),
    Test(TestDecl),
    Enum(EnumDecl),
    Alias(AliasDecl),
    Global(GlobalDecl),
}

impl Item {
    pub fn span(&self) -> Span {
        match self {
            Item::Fn(x) => x.span,
            Item::Test(x) => x.span,
            Item::Enum(x) => x.span,
            Item::Alias(x) => x.span,
            Item::Global(x) => x.span,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Item::Fn(x) => &x.name,
            Item::Test(x) => &x.name,
            Item::Enum(x) => &x.name,
            Item::Alias(x) => &x.name,
            Item::Global(x) => &x.name,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FnDecl {
    pub name: String,
    pub name_span: Span,
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    pub effects: Option<Vec<String>>,
    /// Span of each declared effect name, parallel to `effects`.
    pub effect_spans: Vec<Span>,
    pub requires: Vec<Expr>,
    pub ensures: Vec<Expr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub name_span: Span,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TestDecl {
    pub name: String,
    pub name_span: Span,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EnumDecl {
    pub name: String,
    pub name_span: Span,
    pub variants: Vec<Variant>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    pub name_span: Span,
    pub payload: Vec<TypeExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct AliasDecl {
    pub name: String,
    pub name_span: Span,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct GlobalDecl {
    pub name: String,
    pub name_span: Span,
    pub ty: Option<TypeExpr>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Let {
        name: String,
        name_span: Span,
        mutable: bool,
        ty: Option<TypeExpr>,
        value: Expr,
        span: Span,
    },
    Assign {
        target: Expr,
        value: Expr,
        span: Span,
    },
    Expr(Expr),
    Return {
        value: Option<Expr>,
        span: Span,
    },
    While {
        cond: Expr,
        body: Block,
        span: Span,
    },
    For {
        name: String,
        name_span: Span,
        iter: Expr,
        body: Block,
        span: Span,
    },
    Break(Span),
    Continue(Span),
}

impl Stmt {
    pub fn span(&self) -> Span {
        match self {
            Stmt::Let { span, .. }
            | Stmt::Assign { span, .. }
            | Stmt::Return { span, .. }
            | Stmt::While { span, .. }
            | Stmt::For { span, .. } => *span,
            Stmt::Expr(e) => e.span,
            Stmt::Break(s) | Stmt::Continue(s) => *s,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    pub fn new(kind: ExprKind, span: Span) -> Self {
        Expr { kind, span }
    }
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    Nil,
    Interp(Vec<StrPart>),
    /// A dotted name: `x`, `p.x`, `Shape.Circle`, `Option.Some`.
    Path(Vec<String>),
    List(Vec<Expr>),
    /// `["a": 1, "b": 2]`; the empty map is `[:]`.
    MapLit(Vec<(Expr, Expr)>),
    Field(Box<Expr>, String, Span),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Arg>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    If(Box<Expr>, Block, Option<Block>),
    Match(Box<Expr>, Vec<MatchArm>),
    Block(Block),
    Try(Box<Expr>),
}

/// Syntactic shape of a dotted path (`x`, `p.x`, `Shape.Circle`,
/// `Option.Some`). Whether the first segment roots a variable, an
/// enum namespace, or a built-in namespace depends on the resolver
/// (checker scopes vs runtime frames); this classification is the
/// shared, environment-free half of path dispatch, so checker and
/// runtime stop re-deriving segment counts and constructor names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathClass<'a> {
    /// One segment: `x`, `Some`, `None`.
    Single(&'a str),
    /// Exactly two segments: candidate namespace + member.
    Pair(&'a str, &'a str),
    /// Three or more segments: a variable field chain, or an
    /// invalid nested-namespace path (resolvers decide; both treat
    /// it as a chain rooted at the first segment).
    Chain(&'a [String]),
}

pub fn classify_path(path: &[String]) -> PathClass<'_> {
    match path.len() {
        1 => PathClass::Single(path[0].as_str()),
        2 => PathClass::Pair(path[0].as_str(), path[1].as_str()),
        _ => PathClass::Chain(path),
    }
}

/// The built-in constructors, named once: single-segment (`Some`,
/// `Ok`, ...) and qualified (`Option.Some`, `Result.Ok`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinCtor {
    Some,
    None,
    Ok,
    Err,
}

impl BuiltinCtor {
    pub fn from_single(name: &str) -> Option<Self> {
        Some(match name {
            "Some" => Self::Some,
            "None" => Self::None,
            "Ok" => Self::Ok,
            "Err" => Self::Err,
            _ => return None,
        })
    }

    pub fn from_qualified(namespace: &str, member: &str) -> Option<Self> {
        Some(match (namespace, member) {
            ("Option", "Some") => Self::Some,
            ("Option", "None") => Self::None,
            ("Result", "Ok") => Self::Ok,
            ("Result", "Err") => Self::Err,
            _ => return None,
        })
    }

    /// The single-segment spelling (`Some`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Some => "Some",
            Self::None => "None",
            Self::Ok => "Ok",
            Self::Err => "Err",
        }
    }

    /// The qualified spelling (`Option.Some`).
    pub fn qualified_name(self) -> &'static str {
        match self {
            Self::Some => "Option.Some",
            Self::None => "Option.None",
            Self::Ok => "Result.Ok",
            Self::Err => "Result.Err",
        }
    }
}

#[derive(Clone, Debug)]
pub enum StrPart {
    Text(String),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub struct Arg {
    pub name: Option<String>,
    pub name_span: Option<Span>,
    pub value: Expr,
}

#[derive(Clone, Debug)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Box<Expr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum Pattern {
    Wild(Span),
    Bind(String, Span),
    Int(i64, Span),
    Float(f64, Span),
    Str(String, Span),
    Bool(bool, Span),
    Nil(Span),
    Variant {
        path: Vec<String>,
        args: Vec<Pattern>,
        span: Span,
    },
}

impl Pattern {
    pub fn span(&self) -> Span {
        match self {
            Pattern::Wild(s)
            | Pattern::Bind(_, s)
            | Pattern::Int(_, s)
            | Pattern::Float(_, s)
            | Pattern::Str(_, s)
            | Pattern::Bool(_, s)
            | Pattern::Nil(s) => *s,
            Pattern::Variant { span, .. } => *span,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Or => "or",
            BinOp::And => "and",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
        }
    }

    pub fn precedence(self) -> u8 {
        match self {
            BinOp::Or => 1,
            BinOp::And => 2,
            BinOp::Eq | BinOp::Ne => 3,
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => 4,
            BinOp::Add | BinOp::Sub => 5,
            BinOp::Mul | BinOp::Div | BinOp::Rem => 6,
        }
    }
}

#[derive(Clone, Debug)]
pub enum TypeExpr {
    Named {
        name: String,
        args: Vec<TypeExpr>,
        span: Span,
    },
    Record {
        fields: Vec<FieldType>,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub struct FieldType {
    pub name: String,
    pub name_span: Span,
    pub ty: TypeExpr,
    pub span: Span,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(segments: &[&str]) -> Vec<String> {
        segments.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classify_path_shapes() {
        assert_eq!(classify_path(&owned(&["x"])), PathClass::Single("x"));
        assert_eq!(
            classify_path(&owned(&["Shape", "Circle"])),
            PathClass::Pair("Shape", "Circle")
        );
        let deep = owned(&["p", "x", "y"]);
        assert_eq!(classify_path(&deep), PathClass::Chain(&deep));
    }

    #[test]
    fn builtin_ctor_spellings() {
        assert_eq!(BuiltinCtor::from_single("Some"), Some(BuiltinCtor::Some));
        assert_eq!(BuiltinCtor::from_single("None"), Some(BuiltinCtor::None));
        assert_eq!(BuiltinCtor::from_single("Ok"), Some(BuiltinCtor::Ok));
        assert_eq!(BuiltinCtor::from_single("Err"), Some(BuiltinCtor::Err));
        assert_eq!(BuiltinCtor::from_single("Some2"), None);
        assert_eq!(
            BuiltinCtor::from_qualified("Option", "Some"),
            Some(BuiltinCtor::Some)
        );
        assert_eq!(
            BuiltinCtor::from_qualified("Result", "Err"),
            Some(BuiltinCtor::Err)
        );
        assert_eq!(BuiltinCtor::from_qualified("Option", "Ok"), None);
        assert_eq!(BuiltinCtor::from_qualified("Shape", "Circle"), None);
        assert_eq!(BuiltinCtor::Some.qualified_name(), "Option.Some");
        assert_eq!(BuiltinCtor::Err.name(), "Err");
    }
}
