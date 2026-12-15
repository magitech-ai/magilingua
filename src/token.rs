//! Tokens shared by the lexer and parser.

use crate::span::Span;

#[derive(Clone, Debug, PartialEq)]
pub enum TokenKind {
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),
    FStr(Vec<FPart>),

    Fn,
    Let,
    Mut,
    If,
    Else,
    While,
    For,
    In,
    Match,
    Return,
    Break,
    Continue,
    Enum,
    Type,
    Test,
    Requires,
    Ensures,
    Effects,

    True,
    False,
    Nil,
    And,
    Or,
    Not,

    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    EqEq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,

    Dot,
    Comma,
    Colon,
    Arrow,
    FatArrow,
    Question,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,

    Newline,
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FPart {
    Text(String),
    Expr(Vec<Token>),
}

impl TokenKind {
    pub fn describe(&self) -> String {
        match self {
            TokenKind::Ident(s) => format!("identifier `{s}`"),
            TokenKind::Int(v) => format!("integer `{v}`"),
            TokenKind::Float(v) => format!("float `{v}`"),
            TokenKind::Str(_) => "string".to_string(),
            TokenKind::FStr(_) => "interpolated string".to_string(),
            TokenKind::Fn => "`fn`".to_string(),
            TokenKind::Let => "`let`".to_string(),
            TokenKind::Mut => "`mut`".to_string(),
            TokenKind::If => "`if`".to_string(),
            TokenKind::Else => "`else`".to_string(),
            TokenKind::While => "`while`".to_string(),
            TokenKind::For => "`for`".to_string(),
            TokenKind::In => "`in`".to_string(),
            TokenKind::Match => "`match`".to_string(),
            TokenKind::Return => "`return`".to_string(),
            TokenKind::Break => "`break`".to_string(),
            TokenKind::Continue => "`continue`".to_string(),
            TokenKind::Enum => "`enum`".to_string(),
            TokenKind::Type => "`type`".to_string(),
            TokenKind::Test => "`test`".to_string(),
            TokenKind::Requires => "`requires`".to_string(),
            TokenKind::Ensures => "`ensures`".to_string(),
            TokenKind::Effects => "`effects`".to_string(),
            TokenKind::True => "`true`".to_string(),
            TokenKind::False => "`false`".to_string(),
            TokenKind::Nil => "`nil`".to_string(),
            TokenKind::And => "`and`".to_string(),
            TokenKind::Or => "`or`".to_string(),
            TokenKind::Not => "`not`".to_string(),
            TokenKind::Plus => "`+`".to_string(),
            TokenKind::Minus => "`-`".to_string(),
            TokenKind::Star => "`*`".to_string(),
            TokenKind::Slash => "`/`".to_string(),
            TokenKind::Percent => "`%`".to_string(),
            TokenKind::Eq => "`=`".to_string(),
            TokenKind::EqEq => "`==`".to_string(),
            TokenKind::NotEq => "`!=`".to_string(),
            TokenKind::Lt => "`<`".to_string(),
            TokenKind::Le => "`<=`".to_string(),
            TokenKind::Gt => "`>`".to_string(),
            TokenKind::Ge => "`>=`".to_string(),
            TokenKind::Dot => "`.`".to_string(),
            TokenKind::Comma => "`,`".to_string(),
            TokenKind::Colon => "`:`".to_string(),
            TokenKind::Arrow => "`->`".to_string(),
            TokenKind::FatArrow => "`=>`".to_string(),
            TokenKind::Question => "`?`".to_string(),
            TokenKind::LParen => "`(`".to_string(),
            TokenKind::RParen => "`)`".to_string(),
            TokenKind::LBrace => "`{`".to_string(),
            TokenKind::RBrace => "`}`".to_string(),
            TokenKind::LBracket => "`[`".to_string(),
            TokenKind::RBracket => "`]`".to_string(),
            TokenKind::Newline => "end of line".to_string(),
            TokenKind::Eof => "end of file".to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Comment {
    pub text: String,
    pub doc: bool,
    pub span: Span,
    /// Byte offset of the first character of this comment's
    /// source line. The formatter compares it against construct
    /// spans to tell trailing comments (code before them on the
    /// line) from own-line comments without re-reading the source.
    pub line_start: usize,
    /// True when non-whitespace code precedes this comment on
    /// its source line (a trailing comment), false for own-line
    /// comments. Computed by the lexer, which sees the source.
    pub trailing: bool,
}

impl Comment {
    pub fn render(&self) -> String {
        let body = self.text.trim_end();
        if self.doc {
            if body.is_empty() {
                "##".to_string()
            } else {
                format!("## {body}")
            }
        } else if body.is_empty() {
            "#".to_string()
        } else {
            format!("# {body}")
        }
    }
}
