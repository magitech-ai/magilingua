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
    /// `import "path/to/file.magilingua"` — expanded by the
    /// loader (`crate::load`) into the merged program; the
    /// checker rejects raw Import items (E0316). With
    /// `alias` (`import "..." as lib`), the file's top-level
    /// declarations are namespaced under the alias instead of
    /// spliced into the importing file's namespace (see the
    /// loader's namespace rewrite).
    Import {
        path: String,
        alias: Option<String>,
        span: Span,
    },
}

impl Item {
    pub fn span(&self) -> Span {
        match self {
            Item::Fn(x) => x.span,
            Item::Test(x) => x.span,
            Item::Enum(x) => x.span,
            Item::Alias(x) => x.span,
            Item::Global(x) => x.span,
            Item::Import { span, .. } => *span,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Item::Fn(x) => &x.name,
            Item::Test(x) => &x.name,
            Item::Enum(x) => &x.name,
            Item::Alias(x) => &x.name,
            Item::Global(x) => &x.name,
            Item::Import { path, .. } => path,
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

/// A lambda literal: `fn(x: Int) -> Int { x + 1 }` as an
/// expression. Unlike named functions it has no name and no
/// contracts; it captures enclosing locals by value at
/// creation and is called through its `fn` type (whose
/// effect set travels with the type).
#[derive(Clone, Debug)]
pub struct LambdaDecl {
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    pub effects: Option<Vec<String>>,
    /// Span of each declared effect name, parallel to `effects`.
    pub effect_spans: Vec<Span>,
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
    Lambda(Box<LambdaDecl>),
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
    /// `fn(Int, Str) -> Bool effects(io)` — a function type.
    /// The `effects` clause is optional in syntax; absent
    /// means the pure (empty) effect set.
    Fn {
        params: Vec<TypeExpr>,
        ret: Box<TypeExpr>,
        effects: Vec<String>,
        effect_spans: Vec<Span>,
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

/// Maximum tree depth accepted from a caller-built AST at the
/// checker, formatter, and runtime entry points. Parser-produced
/// programs are gated to this same bound at parse completion
/// (exact iterative walk in `parser::parse`), so every
/// parser-legal tree satisfies it by construction — per-sub-parser
/// counters alone cannot guarantee that across interpolation
/// boundaries. The bound exists for host-constructed `Program`
/// values whose depth no parser ever saw, and sits below the
/// depth at which the recursive checker/formatter/runtime walks
/// risk stack overflow on 2 MiB worker threads in release builds.
pub const MAX_AST_DEPTH: usize = 1024;

enum DepthNode<'a> {
    Expr(&'a Expr),
    Block(&'a Block),
    Stmt(&'a Stmt),
    Type(&'a TypeExpr),
    Pattern(&'a Pattern),
}

impl DepthNode<'_> {
    fn span(&self) -> Span {
        match self {
            DepthNode::Expr(expr) => expr.span,
            DepthNode::Block(block) => block.span,
            DepthNode::Stmt(stmt) => stmt.span(),
            DepthNode::Type(ty) => match ty {
                TypeExpr::Named { span, .. }
                | TypeExpr::Record { span, .. }
                | TypeExpr::Fn { span, .. } => *span,
            },
            DepthNode::Pattern(pattern) => pattern.span(),
        }
    }
}

/// Iteratively measure the deepest point of a program tree without
/// recursing (the walk itself must be safe on hostile input).
/// Returns the span of the first node deeper than
/// [`MAX_AST_DEPTH`], or `None` when the tree is within bounds.
/// Note: rejecting a tree does not make *dropping* it safe — a
/// sufficiently deep caller-built tree can still overflow on drop;
/// that residual is tracked with deep-value teardown.
pub fn depth_excess_span(program: &Program) -> Option<Span> {
    let mut stack: Vec<(DepthNode<'_>, usize)> = Vec::new();
    for item in &program.items {
        match item {
            Item::Fn(decl) => {
                for param in &decl.params {
                    stack.push((DepthNode::Type(&param.ty), 1));
                }
                if let Some(ret) = &decl.ret {
                    stack.push((DepthNode::Type(ret), 1));
                }
                for condition in decl.requires.iter().chain(decl.ensures.iter()) {
                    stack.push((DepthNode::Expr(condition), 1));
                }
                stack.push((DepthNode::Block(&decl.body), 1));
            }
            Item::Test(decl) => stack.push((DepthNode::Block(&decl.body), 1)),
            Item::Enum(decl) => {
                for variant in &decl.variants {
                    for payload in &variant.payload {
                        stack.push((DepthNode::Type(payload), 1));
                    }
                }
            }
            Item::Alias(decl) => stack.push((DepthNode::Type(&decl.ty), 1)),
            Item::Global(decl) => {
                if let Some(ty) = &decl.ty {
                    stack.push((DepthNode::Type(ty), 1));
                }
                stack.push((DepthNode::Expr(&decl.value), 1));
            }
            Item::Import { .. } => {}
        }
    }
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_AST_DEPTH {
            return Some(node.span());
        }
        let child = depth + 1;
        match node {
            DepthNode::Expr(expr) => match &expr.kind {
                ExprKind::Interp(parts) => {
                    for part in parts {
                        if let StrPart::Expr(inner) = part {
                            stack.push((DepthNode::Expr(inner), child));
                        }
                    }
                }
                ExprKind::List(items) => {
                    for item in items {
                        stack.push((DepthNode::Expr(item), child));
                    }
                }
                ExprKind::MapLit(entries) => {
                    for (key, value) in entries {
                        stack.push((DepthNode::Expr(key), child));
                        stack.push((DepthNode::Expr(value), child));
                    }
                }
                ExprKind::Field(base, ..) => stack.push((DepthNode::Expr(base), child)),
                ExprKind::Index(base, index) => {
                    stack.push((DepthNode::Expr(base), child));
                    stack.push((DepthNode::Expr(index), child));
                }
                ExprKind::Call(callee, args) => {
                    stack.push((DepthNode::Expr(callee), child));
                    for arg in args {
                        stack.push((DepthNode::Expr(&arg.value), child));
                    }
                }
                ExprKind::Unary(_, operand) => stack.push((DepthNode::Expr(operand), child)),
                ExprKind::Binary(_, lhs, rhs) => {
                    stack.push((DepthNode::Expr(lhs), child));
                    stack.push((DepthNode::Expr(rhs), child));
                }
                ExprKind::If(cond, then_block, else_block) => {
                    stack.push((DepthNode::Expr(cond), child));
                    stack.push((DepthNode::Block(then_block), child));
                    if let Some(block) = else_block {
                        stack.push((DepthNode::Block(block), child));
                    }
                }
                ExprKind::Match(scrutinee, arms) => {
                    stack.push((DepthNode::Expr(scrutinee), child));
                    for arm in arms {
                        stack.push((DepthNode::Pattern(&arm.pattern), child));
                        if let Some(guard) = &arm.guard {
                            stack.push((DepthNode::Expr(guard), child));
                        }
                        stack.push((DepthNode::Expr(&arm.body), child));
                    }
                }
                ExprKind::Block(block) => stack.push((DepthNode::Block(block), child)),
                ExprKind::Lambda(decl) => {
                    for param in &decl.params {
                        stack.push((DepthNode::Type(&param.ty), child));
                    }
                    if let Some(ret) = &decl.ret {
                        stack.push((DepthNode::Type(ret), child));
                    }
                    stack.push((DepthNode::Block(&decl.body), child));
                }
                ExprKind::Try(inner) => stack.push((DepthNode::Expr(inner), child)),
                _ => {}
            },
            DepthNode::Block(block) => {
                for stmt in &block.stmts {
                    stack.push((DepthNode::Stmt(stmt), child));
                }
                if let Some(tail) = &block.tail {
                    stack.push((DepthNode::Expr(tail), child));
                }
            }
            DepthNode::Stmt(stmt) => match stmt {
                Stmt::Let { ty, value, .. } => {
                    if let Some(ty) = ty {
                        stack.push((DepthNode::Type(ty), child));
                    }
                    stack.push((DepthNode::Expr(value), child));
                }
                Stmt::Assign { target, value, .. } => {
                    stack.push((DepthNode::Expr(target), child));
                    stack.push((DepthNode::Expr(value), child));
                }
                Stmt::Expr(expr) => stack.push((DepthNode::Expr(expr), child)),
                Stmt::Return { value, .. } => {
                    if let Some(value) = value {
                        stack.push((DepthNode::Expr(value), child));
                    }
                }
                Stmt::While { cond, body, .. } => {
                    stack.push((DepthNode::Expr(cond), child));
                    stack.push((DepthNode::Block(body), child));
                }
                Stmt::For { iter, body, .. } => {
                    stack.push((DepthNode::Expr(iter), child));
                    stack.push((DepthNode::Block(body), child));
                }
                Stmt::Break(_) | Stmt::Continue(_) => {}
            },
            DepthNode::Type(ty) => match ty {
                TypeExpr::Named { args, .. } => {
                    for arg in args {
                        stack.push((DepthNode::Type(arg), child));
                    }
                }
                TypeExpr::Fn { params, ret, .. } => {
                    for param in params {
                        stack.push((DepthNode::Type(param), child));
                    }
                    stack.push((DepthNode::Type(ret), child));
                }
                TypeExpr::Record { fields, .. } => {
                    for field in fields {
                        stack.push((DepthNode::Type(&field.ty), child));
                    }
                }
            },
            DepthNode::Pattern(pattern) => {
                if let Pattern::Variant { args, .. } = pattern {
                    for arg in args {
                        stack.push((DepthNode::Pattern(arg), child));
                    }
                }
            }
        }
    }
    None
}

/// Names a lambda body references but does not bind —
/// capture candidates (the caller filters to names visible
/// in the enclosing compiler scopes). Scope-aware like the
/// loader's namespace rewrite: params bind, `let` binds
/// after its initializer, `for` variables and match binders
/// bind in their bodies, nested lambdas contribute their
/// own free names.
pub(crate) fn lambda_free_vars(decl: &LambdaDecl) -> std::collections::BTreeSet<String> {
    use std::collections::BTreeSet;

    fn bound(scopes: &[BTreeSet<String>], name: &str) -> bool {
        scopes.iter().any(|frame| frame.contains(name))
    }

    fn walk_block(block: &Block, scopes: &mut Vec<BTreeSet<String>>, free: &mut BTreeSet<String>) {
        scopes.push(BTreeSet::new());
        for stmt in &block.stmts {
            walk_stmt(stmt, scopes, free);
        }
        if let Some(tail) = &block.tail {
            walk_expr(tail, scopes, free);
        }
        scopes.pop();
    }

    fn walk_stmt(stmt: &Stmt, scopes: &mut Vec<BTreeSet<String>>, free: &mut BTreeSet<String>) {
        match stmt {
            Stmt::Let {
                name, ty: _, value, ..
            } => {
                walk_expr(value, scopes, free);
                scopes.last_mut().expect("scope frame").insert(name.clone());
            }
            Stmt::Assign { target, value, .. } => {
                walk_expr(target, scopes, free);
                walk_expr(value, scopes, free);
            }
            Stmt::Expr(expr) => walk_expr(expr, scopes, free),
            Stmt::Return { value, .. } => {
                if let Some(value) = value {
                    walk_expr(value, scopes, free);
                }
            }
            Stmt::While { cond, body, .. } => {
                walk_expr(cond, scopes, free);
                walk_block(body, scopes, free);
            }
            Stmt::For {
                name, iter, body, ..
            } => {
                walk_expr(iter, scopes, free);
                scopes.push(BTreeSet::from([name.clone()]));
                for stmt in &body.stmts {
                    walk_stmt(stmt, scopes, free);
                }
                if let Some(tail) = &body.tail {
                    walk_expr(tail, scopes, free);
                }
                scopes.pop();
            }
            Stmt::Break(_) | Stmt::Continue(_) => {}
        }
    }

    fn pattern_binders(pattern: &Pattern, out: &mut BTreeSet<String>) {
        match pattern {
            Pattern::Bind(name, _) => {
                out.insert(name.clone());
            }
            Pattern::Variant { args, .. } => {
                for arg in args {
                    pattern_binders(arg, out);
                }
            }
            _ => {}
        }
    }

    fn walk_expr(expr: &Expr, scopes: &mut Vec<BTreeSet<String>>, free: &mut BTreeSet<String>) {
        match &expr.kind {
            ExprKind::Path(path) => {
                if let Some(head) = path.first()
                    && !bound(scopes, head)
                {
                    free.insert(head.clone());
                }
            }
            ExprKind::Lambda(inner) => {
                scopes.push(inner.params.iter().map(|p| p.name.clone()).collect());
                walk_block(&inner.body, scopes, free);
                scopes.pop();
            }
            ExprKind::Interp(parts) => {
                for part in parts {
                    if let StrPart::Expr(inner) = part {
                        walk_expr(inner, scopes, free);
                    }
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    walk_expr(item, scopes, free);
                }
            }
            ExprKind::MapLit(entries) => {
                for (key, value) in entries {
                    walk_expr(key, scopes, free);
                    walk_expr(value, scopes, free);
                }
            }
            ExprKind::Field(base, ..) => walk_expr(base, scopes, free),
            ExprKind::Index(base, index) => {
                walk_expr(base, scopes, free);
                walk_expr(index, scopes, free);
            }
            ExprKind::Call(callee, args) => {
                walk_expr(callee, scopes, free);
                for arg in args {
                    walk_expr(&arg.value, scopes, free);
                }
            }
            ExprKind::Unary(_, operand) => walk_expr(operand, scopes, free),
            ExprKind::Binary(_, lhs, rhs) => {
                walk_expr(lhs, scopes, free);
                walk_expr(rhs, scopes, free);
            }
            ExprKind::If(cond, then_block, else_block) => {
                walk_expr(cond, scopes, free);
                walk_block(then_block, scopes, free);
                if let Some(block) = else_block {
                    walk_block(block, scopes, free);
                }
            }
            ExprKind::Match(scrutinee, arms) => {
                walk_expr(scrutinee, scopes, free);
                for arm in arms {
                    let mut binders = BTreeSet::new();
                    pattern_binders(&arm.pattern, &mut binders);
                    scopes.push(binders);
                    if let Some(guard) = &arm.guard {
                        walk_expr(guard, scopes, free);
                    }
                    walk_expr(&arm.body, scopes, free);
                    scopes.pop();
                }
            }
            ExprKind::Block(block) => walk_block(block, scopes, free),
            ExprKind::Try(inner) => walk_expr(inner, scopes, free),
            _ => {}
        }
    }

    let mut scopes: Vec<BTreeSet<String>> =
        vec![decl.params.iter().map(|p| p.name.clone()).collect()];
    let mut free = BTreeSet::new();
    walk_block(&decl.body, &mut scopes, &mut free);
    free
}

/// Shift every span in `program` by `delta` (saturating).
///
/// The multi-file loader parses each file separately (file-local
/// spans) and merges the items into one program laid out in a
/// virtual concatenated source; this walk rebases one file's
/// spans onto its segment base. It must visit exactly the spans
/// `depth_excess_span` traverses plus the name/decl spans it
/// does not need — keep the two walks in sync when adding AST
/// nodes. Recursion depth mirrors the parser's own (parser-born
/// trees are depth-bounded well below stack risk).
pub fn shift_program_spans(program: &mut Program, delta: usize) {
    fn sh(span: &mut Span, delta: usize) {
        span.start = span.start.saturating_add(delta);
        span.end = span.end.saturating_add(delta);
    }
    fn sh_opt(span: &mut Option<Span>, delta: usize) {
        if let Some(s) = span {
            sh(s, delta);
        }
    }
    fn shift_ty(ty: &mut TypeExpr, delta: usize) {
        match ty {
            TypeExpr::Named { args, span, .. } => {
                sh(span, delta);
                for arg in args {
                    shift_ty(arg, delta);
                }
            }
            TypeExpr::Record { fields, span } => {
                sh(span, delta);
                for field in fields {
                    sh(&mut field.name_span, delta);
                    sh(&mut field.span, delta);
                    shift_ty(&mut field.ty, delta);
                }
            }
            TypeExpr::Fn {
                params,
                ret,
                effect_spans,
                span,
                ..
            } => {
                sh(span, delta);
                for span in effect_spans {
                    sh(span, delta);
                }
                for param in params {
                    shift_ty(param, delta);
                }
                shift_ty(ret, delta);
            }
        }
    }
    fn shift_pattern(pattern: &mut Pattern, delta: usize) {
        match pattern {
            Pattern::Wild(s)
            | Pattern::Bind(_, s)
            | Pattern::Int(_, s)
            | Pattern::Float(_, s)
            | Pattern::Str(_, s)
            | Pattern::Bool(_, s)
            | Pattern::Nil(s) => sh(s, delta),
            Pattern::Variant { args, span, .. } => {
                sh(span, delta);
                for arg in args {
                    shift_pattern(arg, delta);
                }
            }
        }
    }
    fn shift_expr(expr: &mut Expr, delta: usize) {
        sh(&mut expr.span, delta);
        match &mut expr.kind {
            ExprKind::Interp(parts) => {
                for part in parts {
                    if let StrPart::Expr(inner) = part {
                        shift_expr(inner, delta);
                    }
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    shift_expr(item, delta);
                }
            }
            ExprKind::MapLit(entries) => {
                for (key, value) in entries {
                    shift_expr(key, delta);
                    shift_expr(value, delta);
                }
            }
            ExprKind::Field(base, _, field_span) => {
                sh(field_span, delta);
                shift_expr(base, delta);
            }
            ExprKind::Index(base, index) => {
                shift_expr(base, delta);
                shift_expr(index, delta);
            }
            ExprKind::Call(callee, args) => {
                shift_expr(callee, delta);
                for arg in args {
                    sh_opt(&mut arg.name_span, delta);
                    shift_expr(&mut arg.value, delta);
                }
            }
            ExprKind::Unary(_, operand) => shift_expr(operand, delta),
            ExprKind::Binary(_, lhs, rhs) => {
                shift_expr(lhs, delta);
                shift_expr(rhs, delta);
            }
            ExprKind::If(cond, then_block, else_block) => {
                shift_expr(cond, delta);
                shift_block(then_block, delta);
                if let Some(b) = else_block {
                    shift_block(b, delta);
                }
            }
            ExprKind::Match(scrutinee, arms) => {
                shift_expr(scrutinee, delta);
                for arm in arms {
                    sh(&mut arm.span, delta);
                    shift_pattern(&mut arm.pattern, delta);
                    if let Some(guard) = &mut arm.guard {
                        shift_expr(guard, delta);
                    }
                    shift_expr(&mut arm.body, delta);
                }
            }
            ExprKind::Block(b) => shift_block(b, delta),
            ExprKind::Lambda(decl) => {
                sh(&mut decl.span, delta);
                for param in &mut decl.params {
                    sh(&mut param.name_span, delta);
                    sh(&mut param.span, delta);
                    shift_ty(&mut param.ty, delta);
                }
                if let Some(ret) = &mut decl.ret {
                    shift_ty(ret, delta);
                }
                for span in &mut decl.effect_spans {
                    sh(span, delta);
                }
                shift_block(&mut decl.body, delta);
            }
            ExprKind::Try(inner) => shift_expr(inner, delta),
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::Str(_)
            | ExprKind::Nil
            | ExprKind::Path(_) => {}
        }
    }
    fn shift_stmt(stmt: &mut Stmt, delta: usize) {
        match stmt {
            Stmt::Let {
                name_span,
                ty,
                value,
                span,
                ..
            } => {
                sh(name_span, delta);
                if let Some(ty) = ty {
                    shift_ty(ty, delta);
                }
                shift_expr(value, delta);
                sh(span, delta);
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                shift_expr(target, delta);
                shift_expr(value, delta);
                sh(span, delta);
            }
            Stmt::Expr(e) => shift_expr(e, delta),
            Stmt::Return { value, span } => {
                if let Some(v) = value {
                    shift_expr(v, delta);
                }
                sh(span, delta);
            }
            Stmt::While { cond, body, span } => {
                shift_expr(cond, delta);
                shift_block(body, delta);
                sh(span, delta);
            }
            Stmt::For {
                name_span,
                iter,
                body,
                span,
                ..
            } => {
                sh(name_span, delta);
                shift_expr(iter, delta);
                shift_block(body, delta);
                sh(span, delta);
            }
            Stmt::Break(s) | Stmt::Continue(s) => sh(s, delta),
        }
    }
    fn shift_block(block: &mut Block, delta: usize) {
        sh(&mut block.span, delta);
        for stmt in &mut block.stmts {
            shift_stmt(stmt, delta);
        }
        if let Some(tail) = &mut block.tail {
            shift_expr(tail, delta);
        }
    }
    if delta == 0 {
        return;
    }
    for comment in &mut program.comments {
        sh(&mut comment.span, delta);
    }
    for item in &mut program.items {
        match item {
            Item::Fn(decl) => {
                sh(&mut decl.span, delta);
                sh(&mut decl.name_span, delta);
                for span in &mut decl.effect_spans {
                    sh(span, delta);
                }
                for param in &mut decl.params {
                    sh(&mut param.name_span, delta);
                    sh(&mut param.span, delta);
                    shift_ty(&mut param.ty, delta);
                }
                if let Some(ret) = &mut decl.ret {
                    shift_ty(ret, delta);
                }
                for condition in decl.requires.iter_mut().chain(decl.ensures.iter_mut()) {
                    shift_expr(condition, delta);
                }
                shift_block(&mut decl.body, delta);
            }
            Item::Test(decl) => {
                sh(&mut decl.span, delta);
                sh(&mut decl.name_span, delta);
                shift_block(&mut decl.body, delta);
            }
            Item::Enum(decl) => {
                sh(&mut decl.span, delta);
                sh(&mut decl.name_span, delta);
                for variant in &mut decl.variants {
                    sh(&mut variant.span, delta);
                    sh(&mut variant.name_span, delta);
                    for payload in &mut variant.payload {
                        shift_ty(payload, delta);
                    }
                }
            }
            Item::Alias(decl) => {
                sh(&mut decl.span, delta);
                sh(&mut decl.name_span, delta);
                shift_ty(&mut decl.ty, delta);
            }
            Item::Global(decl) => {
                sh(&mut decl.span, delta);
                sh(&mut decl.name_span, delta);
                if let Some(ty) = &mut decl.ty {
                    shift_ty(ty, delta);
                }
                shift_expr(&mut decl.value, delta);
            }
            Item::Import { span, .. } => sh(span, delta),
        }
    }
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
