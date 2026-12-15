//! Hand-written, deterministic lexer. No regex, no backtracking.
//!
//! Newlines are tokens because Magilingua terminates statements with them. Comments
//! are collected out-of-band so the parser never has to think about them and
//! the formatter can preserve them.

use crate::diag::{Diagnostic, E0101, E0102, E0103, E0104, E0105};
use crate::span::Span;
use crate::token::{Comment, FPart, Token, TokenKind};

pub struct LexOutput {
    pub tokens: Vec<Token>,
    pub comments: Vec<Comment>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Maximum interpolated-string nesting (`f"{f"{...}"}"`). Each level
/// re-enters the lexer recursively, so depth is bounded here as well as
/// in the parser; beyond the limit the region is consumed but not lexed
/// recursively, and a normal diagnostic is produced instead of stack
/// growth.
const MAX_INTERP_DEPTH: usize = 64;

pub fn lex(src: &str) -> LexOutput {
    let mut lexer = Lexer::new(src, 0, src.len(), 0);
    lexer.run();
    LexOutput {
        tokens: lexer.tokens,
        comments: lexer.comments,
        diagnostics: lexer.diagnostics,
    }
}

fn lex_range(src: &str, start: usize, end: usize, depth: usize) -> LexOutput {
    let mut lexer = Lexer::new(src, start, end, depth);
    lexer.run();
    LexOutput {
        tokens: lexer.tokens,
        comments: lexer.comments,
        diagnostics: lexer.diagnostics,
    }
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    end: usize,
    tokens: Vec<Token>,
    comments: Vec<Comment>,
    diagnostics: Vec<Diagnostic>,
    depth: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str, start: usize, end: usize, depth: usize) -> Self {
        Lexer {
            src,
            pos: start,
            end,
            tokens: Vec::new(),
            comments: Vec::new(),
            diagnostics: Vec::new(),
            depth,
        }
    }

    fn run(&mut self) {
        while self.pos < self.end {
            self.scan_token();
        }
        self.tokens.push(Token {
            kind: TokenKind::Eof,
            span: Span::point(self.end),
        });
    }

    fn peek(&self) -> Option<char> {
        if self.pos >= self.end {
            return None;
        }
        self.src[self.pos..self.end].chars().next()
    }

    fn peek2(&self) -> Option<char> {
        if self.pos >= self.end {
            return None;
        }
        let mut chars = self.src[self.pos..self.end].chars();
        chars.next();
        chars.next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn at(&self, ch: char) -> bool {
        self.peek() == Some(ch)
    }

    fn token(&mut self, kind: TokenKind, start: usize) {
        self.tokens.push(Token {
            kind,
            span: Span::new(start, self.pos),
        });
    }

    fn error(&mut self, code: &str, message: impl Into<String>, span: Span) {
        self.diagnostics
            .push(Diagnostic::error(code, message, span));
    }

    fn scan_token(&mut self) {
        let start = self.pos;
        let Some(ch) = self.peek() else {
            return;
        };

        match ch {
            ' ' | '\t' | '\r' => {
                self.bump();
            }
            '\u{feff}' => {
                self.bump();
            }
            '\n' => {
                self.bump();
                self.token(TokenKind::Newline, start);
            }
            '#' => {
                self.scan_comment(start);
            }
            '"' => {
                let kind = self.scan_string(false, start);
                self.token(kind, start);
            }
            'f' if self.peek2() == Some('"') => {
                self.bump();
                let kind = self.scan_string(true, start);
                self.token(kind, start);
            }
            '0'..='9' => {
                let kind = self.scan_number(start);
                self.token(kind, start);
            }
            c if is_ident_start(c) => {
                self.bump();
                while let Some(c) = self.peek() {
                    if is_ident_continue(c) {
                        self.bump();
                    } else {
                        break;
                    }
                }
                let text = &self.src[start..self.pos];
                match keyword(text) {
                    Some(kind) => self.token(kind, start),
                    None => self.token(TokenKind::Ident(text.to_string()), start),
                }
            }
            ';' => {
                self.bump();
                self.error(
                    E0105,
                    "semicolons are not part of Magilingua syntax",
                    Span::new(start, self.pos),
                );
            }
            '&' => {
                self.bump();
                if self.at('&') {
                    self.bump();
                }
                self.error(
                    E0101,
                    "`&&` is not Magilingua syntax; use `and`",
                    Span::new(start, self.pos),
                );
            }
            '|' => {
                self.bump();
                if self.at('|') {
                    self.bump();
                }
                self.error(
                    E0101,
                    "`||` is not Magilingua syntax; use `or`",
                    Span::new(start, self.pos),
                );
            }
            '!' => {
                self.bump();
                if self.at('=') {
                    self.bump();
                    self.token(TokenKind::NotEq, start);
                } else {
                    self.error(
                        E0101,
                        "`!` is not Magilingua syntax; use `not`",
                        Span::new(start, self.pos),
                    );
                }
            }
            '=' => {
                self.bump();
                if self.at('=') {
                    self.bump();
                    self.token(TokenKind::EqEq, start);
                } else if self.at('>') {
                    self.bump();
                    self.token(TokenKind::FatArrow, start);
                } else {
                    self.token(TokenKind::Eq, start);
                }
            }
            '-' => {
                self.bump();
                if self.at('>') {
                    self.bump();
                    self.token(TokenKind::Arrow, start);
                } else {
                    self.token(TokenKind::Minus, start);
                }
            }
            '<' => {
                self.bump();
                if self.at('=') {
                    self.bump();
                    self.token(TokenKind::Le, start);
                } else {
                    self.token(TokenKind::Lt, start);
                }
            }
            '>' => {
                self.bump();
                if self.at('=') {
                    self.bump();
                    self.token(TokenKind::Ge, start);
                } else {
                    self.token(TokenKind::Gt, start);
                }
            }
            '+' => {
                self.bump();
                self.token(TokenKind::Plus, start);
            }
            '*' => {
                self.bump();
                self.token(TokenKind::Star, start);
            }
            '/' => {
                self.bump();
                self.token(TokenKind::Slash, start);
            }
            '%' => {
                self.bump();
                self.token(TokenKind::Percent, start);
            }
            '.' => {
                self.bump();
                self.token(TokenKind::Dot, start);
            }
            ',' => {
                self.bump();
                self.token(TokenKind::Comma, start);
            }
            ':' => {
                self.bump();
                self.token(TokenKind::Colon, start);
            }
            '?' => {
                self.bump();
                self.token(TokenKind::Question, start);
            }
            '(' => {
                self.bump();
                self.token(TokenKind::LParen, start);
            }
            ')' => {
                self.bump();
                self.token(TokenKind::RParen, start);
            }
            '{' => {
                self.bump();
                self.token(TokenKind::LBrace, start);
            }
            '}' => {
                self.bump();
                self.token(TokenKind::RBrace, start);
            }
            '[' => {
                self.bump();
                self.token(TokenKind::LBracket, start);
            }
            ']' => {
                self.bump();
                self.token(TokenKind::RBracket, start);
            }
            other => {
                self.bump();
                self.error(
                    E0101,
                    format!("unexpected character `{other}`"),
                    Span::new(start, self.pos),
                );
                self.diagnostics.last_mut().unwrap().help = Some(
                    "Magilingua source is ASCII punctuation plus UTF-8 text inside strings and comments."
                        .to_string(),
                );
            }
        }
    }

    fn scan_comment(&mut self, start: usize) {
        self.bump(); // '#'
        let doc = self.at('#');
        if doc {
            self.bump();
        }
        let content_start = self.pos;
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            self.bump();
        }
        // Strip at most one separating space so aligned comment text
        // round-trips through the formatter unchanged.
        let raw = &self.src[content_start..self.pos];
        let text = raw.strip_prefix(' ').unwrap_or(raw).to_string();
        // Line position for the formatter: trailing when code
        // (anything non-whitespace) precedes the comment on its
        // line.
        let line_start = self.src[..start]
            .rfind('\n')
            .map(|newline| newline + 1)
            .unwrap_or(0);
        let trailing = self.src[line_start..start]
            .chars()
            .any(|c| !c.is_whitespace());
        self.comments.push(Comment {
            text,
            doc,
            span: Span::new(start, self.pos),
            line_start,
            trailing,
        });
    }

    fn scan_number(&mut self, start: usize) -> TokenKind {
        let mut is_float = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || c == '_' {
                self.bump();
            } else {
                break;
            }
        }
        if self.at('.') && self.peek2().is_some_and(|c| c.is_ascii_digit()) {
            is_float = true;
            self.bump();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() || c == '_' {
                    self.bump();
                } else {
                    break;
                }
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            let exp_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '_') {
                self.bump();
            }
            if self.pos == exp_start {
                self.error(
                    E0104,
                    "float exponent has no digits",
                    Span::new(start, self.pos),
                );
            }
        }
        let raw = &self.src[start..self.pos];
        let clean: String = raw.chars().filter(|c| *c != '_').collect();
        if is_float {
            match clean.parse::<f64>() {
                Ok(v) if v.is_finite() => TokenKind::Float(v),
                _ => {
                    self.error(
                        E0104,
                        format!("invalid float literal `{raw}`"),
                        Span::new(start, self.pos),
                    );
                    TokenKind::Float(0.0)
                }
            }
        } else {
            match clean.parse::<i64>() {
                Ok(v) => TokenKind::Int(v),
                Err(_) => {
                    self.error(
                        E0104,
                        format!("integer literal `{raw}` is outside the 64-bit signed range"),
                        Span::new(start, self.pos),
                    );
                    TokenKind::Int(0)
                }
            }
        }
    }

    fn scan_string(&mut self, interpolated: bool, start: usize) -> TokenKind {
        // Opening quote.
        self.bump();
        let mut text = String::new();
        let mut parts: Vec<FPart> = Vec::new();

        loop {
            let Some(c) = self.peek() else {
                self.error(
                    E0102,
                    "unterminated string literal",
                    Span::new(start, self.pos),
                );
                break;
            };
            match c {
                '"' => {
                    self.bump();
                    break;
                }
                '\n' => {
                    self.error(
                        E0102,
                        "unterminated string literal (newline before closing quote)",
                        Span::new(start, self.pos),
                    );
                    break;
                }
                '\\' => {
                    let esc_start = self.pos;
                    self.bump();
                    if let Some(ch) = self.scan_escape(esc_start) {
                        text.push(ch);
                    }
                }
                '{' if interpolated => {
                    if self.peek2() == Some('{') {
                        self.bump();
                        self.bump();
                        text.push('{');
                    } else {
                        self.bump();
                        if !text.is_empty() {
                            parts.push(FPart::Text(std::mem::take(&mut text)));
                        }
                        match self.scan_interp_region() {
                            Some((expr_start, expr_end)) => {
                                if self.depth >= MAX_INTERP_DEPTH {
                                    self.error(
                                        E0102,
                                        "interpolated strings nested too deeply (limit 64)",
                                        Span::new(expr_start, expr_end),
                                    );
                                    parts.push(FPart::Expr(vec![Token {
                                        kind: TokenKind::Eof,
                                        span: Span::point(expr_start),
                                    }]));
                                } else {
                                    let sub =
                                        lex_range(self.src, expr_start, expr_end, self.depth + 1);
                                    self.diagnostics.extend(sub.diagnostics);
                                    self.comments.extend(sub.comments);
                                    parts.push(FPart::Expr(sub.tokens));
                                }
                            }
                            None => {
                                self.error(
                                    E0102,
                                    "unterminated interpolation expression in string",
                                    Span::new(start, self.pos),
                                );
                                break;
                            }
                        }
                    }
                }
                '}' if interpolated => {
                    if self.peek2() == Some('}') {
                        self.bump();
                        self.bump();
                        text.push('}');
                    } else {
                        self.bump();
                        self.error(
                            E0103,
                            "single `}` in an interpolated string; write `}}` for a literal brace",
                            Span::new(self.pos - 1, self.pos),
                        );
                    }
                }
                other => {
                    self.bump();
                    text.push(other);
                }
            }
        }

        if interpolated {
            if !text.is_empty() {
                parts.push(FPart::Text(text));
            }
            TokenKind::FStr(parts)
        } else {
            TokenKind::Str(text)
        }
    }

    fn scan_escape(&mut self, esc_start: usize) -> Option<char> {
        let Some(c) = self.peek() else {
            self.error(
                E0103,
                "escape sequence at end of string",
                Span::new(esc_start, self.pos),
            );
            return None;
        };
        self.bump();
        let out = match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            '0' => '\0',
            '\\' => '\\',
            '"' => '"',
            '{' => '{',
            '}' => '}',
            'u' => {
                if !self.at('{') {
                    self.error(
                        E0103,
                        "unicode escape must be `\\u{HEX}`",
                        Span::new(esc_start, self.pos),
                    );
                    return None;
                }
                self.bump();
                let hex_start = self.pos;
                while self.peek().is_some_and(|h| h.is_ascii_hexdigit()) {
                    self.bump();
                }
                let hex = &self.src[hex_start..self.pos];
                if !self.at('}') || hex.is_empty() {
                    self.error(
                        E0103,
                        "unicode escape must be `\\u{HEX}` with 1-6 hex digits",
                        Span::new(esc_start, self.pos),
                    );
                    return None;
                }
                self.bump();
                match u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
                    Some(ch) => ch,
                    None => {
                        self.error(
                            E0103,
                            format!("invalid unicode scalar `{hex}`"),
                            Span::new(esc_start, self.pos),
                        );
                        return None;
                    }
                }
            }
            other => {
                self.error(
                    E0103,
                    format!("unknown escape `\\{other}`"),
                    Span::new(esc_start, self.pos),
                );
                other
            }
        };
        Some(out)
    }

    /// Scan `{ expr }` inside an interpolated string. Returns the byte range of
    /// the expression (without braces).
    fn scan_interp_region(&mut self) -> Option<(usize, usize)> {
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(c) = self.peek() {
            match c {
                '{' => {
                    depth += 1;
                    self.bump();
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let end = self.pos;
                        self.bump();
                        return Some((start, end));
                    }
                    self.bump();
                }
                '"' => {
                    self.skip_quoted();
                }
                _ => {
                    self.bump();
                }
            }
        }
        None
    }

    fn skip_quoted(&mut self) {
        self.bump(); // opening quote
        while let Some(c) = self.peek() {
            match c {
                '"' => {
                    self.bump();
                    return;
                }
                '\\' => {
                    self.bump();
                    self.bump();
                }
                '\n' => return,
                _ => {
                    self.bump();
                }
            }
        }
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn keyword(text: &str) -> Option<TokenKind> {
    Some(match text {
        "fn" => TokenKind::Fn,
        "let" => TokenKind::Let,
        "mut" => TokenKind::Mut,
        "if" => TokenKind::If,
        "else" => TokenKind::Else,
        "while" => TokenKind::While,
        "for" => TokenKind::For,
        "in" => TokenKind::In,
        "match" => TokenKind::Match,
        "return" => TokenKind::Return,
        "break" => TokenKind::Break,
        "continue" => TokenKind::Continue,
        "enum" => TokenKind::Enum,
        "type" => TokenKind::Type,
        "test" => TokenKind::Test,
        "requires" => TokenKind::Requires,
        "ensures" => TokenKind::Ensures,
        "effects" => TokenKind::Effects,
        "true" => TokenKind::True,
        "false" => TokenKind::False,
        "nil" => TokenKind::Nil,
        "and" => TokenKind::And,
        "or" => TokenKind::Or,
        "not" => TokenKind::Not,
        _ => return None,
    })
}
