//! Recursive-descent parser. One token of lookahead, no backtracking, no
//! automatic semicolon insertion. Newlines terminate statements; inside
//! brackets and after an infix operator they are ignored.

use crate::ast::*;
use crate::diag::{Diagnostic, E0201, E0202, E0203, E0206, E0207, E0208};
use crate::span::Span;
use crate::token::{Comment, FPart, Token, TokenKind};

pub struct ParseOutput {
    pub program: Option<Program>,
    pub diagnostics: Vec<Diagnostic>,
}

pub fn parse(tokens: Vec<Token>, comments: Vec<Comment>) -> ParseOutput {
    let mut parser = Parser::new(tokens);
    let items = parser.parse_items();
    let mut diagnostics = parser.diagnostics;
    // Exact tree-depth gate: parser nesting is bounded incrementally
    // (including cumulatively across interpolation boundaries), but
    // flat operator/postfix chains build deep trees without deep
    // recursion, so the bound the later stages rely on is also
    // enforced here, once, on the finished tree with the same
    // iterative walker the entry points use. This makes
    // "parser-legal => within MAX_AST_DEPTH" true by construction
    // rather than by counter arithmetic.
    if diagnostics.iter().all(|d| !d.is_error()) {
        let program = Program { items, comments };
        return match depth_excess_span(&program) {
            Some(span) => {
                diagnostics.push(Diagnostic::error(
                    E0208,
                    format!("program nested too deeply (limit {MAX_AST_DEPTH})"),
                    span,
                ));
                ParseOutput {
                    program: None,
                    diagnostics,
                }
            }
            None => ParseOutput {
                program: Some(program),
                diagnostics,
            },
        };
    }
    ParseOutput {
        program: None,
        diagnostics,
    }
}

/// Maximum expression/type/pattern nesting. The AST is walked recursively
/// by the checker, the interpreter, the formatter, and Rust's own drop
/// glue; bounding depth at parse time keeps every later stage stack-safe
/// on adversarial input (see tests/fuzz_harness.rs).
const MAX_DEPTH: usize = 100;

/// Maximum operators in one flat binary chain (`a + b + c + ...`). Such a
/// chain builds a left-deep tree whose depth is its length, so it needs
/// its own bound independent of nesting depth.
const MAX_CHAIN: usize = 512;

/// Postfix operations build a nested AST directly, so use the same limit as
/// recursive syntax nesting rather than the wider flat-operator allowance.
const MAX_POSTFIX_CHAIN: usize = 100;

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    diagnostics: Vec<Diagnostic>,
    depth: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self::with_depth(tokens, 0)
    }

    /// Create a sub-parser inheriting the parent's active nesting depth.
    /// Interpolation expressions are parsed by a fresh `Parser` over the
    /// lexer's nested FStr token stream, so resetting depth to 0 lets
    /// nested interpolations multiply recursive stack frames (e.g. 36
    /// interpolations × 90 parenthesised expressions ≈ 3,200 frames)
    /// and abort the process with a stack overflow before the exact
    /// post-parse `depth_excess_span` gate can reject the program.
    /// Carrying depth across the boundary makes the `guarded` cap
    /// cumulative and keeps parsing stack-safe by construction.
    fn with_depth(tokens: Vec<Token>, depth: usize) -> Self {
        Parser {
            tokens,
            pos: 0,
            diagnostics: Vec::new(),
            depth,
        }
    }

    fn peek(&self) -> &TokenKind {
        &self.tokens[self.pos.min(self.tokens.len() - 1)].kind
    }

    fn peek_at(&self, n: usize) -> &TokenKind {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)].kind
    }

    fn peek_span(&self) -> Span {
        self.tokens[self.pos.min(self.tokens.len() - 1)].span
    }

    fn advance(&mut self) -> Token {
        let token = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        token
    }

    fn at(&self, kind: &TokenKind) -> bool {
        self.peek() == kind
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), TokenKind::Eof)
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn last_end(&self) -> usize {
        self.tokens[self.pos.saturating_sub(1)].span.end
    }

    /// Run `f` under the nesting-depth bound. The increment and
    /// decrement live here and only here, so leaving cannot be
    /// forgotten at a recursive entry site — the pairing is
    /// structural, not a per-caller obligation.
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, ()>) -> Result<T, ()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            self.error(
                E0208,
                "expression nested too deeply (limit 100)",
                self.peek_span(),
            );
            return Err(());
        }
        let result = f(self);
        self.depth -= 1;
        result
    }

    fn error(&mut self, code: &str, message: impl Into<String>, span: Span) -> Diagnostic {
        let diag = Diagnostic::error(code, message, span);
        self.diagnostics.push(diag.clone());
        diag
    }

    fn expect(&mut self, kind: &TokenKind, context: &str) -> Result<Token, ()> {
        if self.at(kind) {
            Ok(self.advance())
        } else {
            let found = self.peek().describe();
            self.error(
                E0202,
                format!("expected {context}, found {found}"),
                self.peek_span(),
            );
            Err(())
        }
    }

    fn expect_ident(&mut self, context: &str) -> Result<(String, Span), ()> {
        if let TokenKind::Ident(name) = self.peek().clone() {
            let span = self.peek_span();
            self.advance();
            Ok((name, span))
        } else {
            let found = self.peek().describe();
            self.error(
                E0202,
                format!("expected {context}, found {found}"),
                self.peek_span(),
            );
            Err(())
        }
    }

    fn skip_newlines(&mut self) {
        while self.at(&TokenKind::Newline) {
            self.advance();
        }
    }

    fn parse_items(&mut self) -> Vec<Item> {
        let mut items = Vec::new();
        self.skip_newlines();
        while !self.at_eof() {
            match self.parse_item() {
                Ok(item) => items.push(item),
                Err(()) => self.sync_item(),
            }
            self.skip_newlines();
        }
        items
    }

    fn sync_item(&mut self) {
        // Guarantee progress, then skip to something that can start a top-level
        // item. This keeps one malformed function from hiding the rest of a file.
        self.advance();
        while !self.at_eof() {
            if matches!(
                self.peek(),
                TokenKind::Fn
                    | TokenKind::Test
                    | TokenKind::Enum
                    | TokenKind::Type
                    | TokenKind::Let
            ) {
                return;
            }
            self.advance();
        }
    }

    fn parse_item(&mut self) -> Result<Item, ()> {
        // `import "path"` — the word is only special in item
        // position followed by a plain string literal; the
        // loader expands it before checking.
        if matches!(self.peek(), TokenKind::Ident(name) if name == "import") && {
            // plain string after optional newlines
            let mut lookahead = 1;
            while matches!(self.peek_at(lookahead), TokenKind::Newline) {
                lookahead += 1;
            }
            matches!(self.peek_at(lookahead), TokenKind::Str(_))
        } {
            return self.parse_import().map(|(path, alias, span)| Item::Import {
                path,
                alias,
                span,
            });
        }
        match self.peek().clone() {
            TokenKind::Fn => self.parse_fn().map(Item::Fn),
            TokenKind::Test => self.parse_test().map(Item::Test),
            TokenKind::Enum => self.parse_enum().map(Item::Enum),
            TokenKind::Type => self.parse_alias().map(Item::Alias),
            TokenKind::Let => self.parse_global().map(Item::Global),
            other => {
                self.error(
                    E0201,
                    format!(
                        "expected a top-level item (`fn`, `test`, `enum`, `type`, or `let`), found {}",
                        other.describe()
                    ),
                    self.peek_span(),
                );
                Err(())
            }
        }
    }

    fn parse_fn(&mut self) -> Result<FnDecl, ()> {
        let start = self.expect(&TokenKind::Fn, "`fn`")?.span.start;
        let (name, name_span) = self.expect_ident("a function name")?;
        self.expect(&TokenKind::LParen, "`(` after the function name")?;
        let params = self.parse_params()?;
        let ret = if self.eat(&TokenKind::Arrow) {
            self.skip_newlines();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.skip_newlines();
        let (effects, effect_spans) = self.parse_effects_clause()?;
        self.skip_newlines();
        let mut requires = Vec::new();
        let mut ensures = Vec::new();
        while self.at(&TokenKind::Requires) || self.at(&TokenKind::Ensures) {
            let is_requires = self.at(&TokenKind::Requires);
            self.advance();
            self.skip_newlines();
            let expr = self.parse_expr()?;
            if is_requires {
                requires.push(expr);
            } else {
                ensures.push(expr);
            }
            self.skip_newlines();
        }
        let body = self.parse_block()?;
        let span = Span::new(start, body.span.end);
        Ok(FnDecl {
            name,
            name_span,
            params,
            ret,
            effects,
            effect_spans,
            requires,
            ensures,
            body,
            span,
        })
    }

    /// Optional `effects(a, b)` clause shared by function
    /// declarations, lambda literals, and `fn` types.
    fn parse_effects_clause(&mut self) -> Result<(Option<Vec<String>>, Vec<Span>), ()> {
        let mut effects = None;
        let mut effect_spans = Vec::new();
        if self.eat(&TokenKind::Effects) {
            self.expect(&TokenKind::LParen, "`(` after `effects`")?;
            let mut names = Vec::new();
            self.skip_newlines();
            while !self.at(&TokenKind::RParen) {
                let (effect, span) = self.expect_ident("an effect name")?;
                names.push(effect);
                effect_spans.push(span);
                self.skip_newlines();
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
                self.skip_newlines();
            }
            self.expect(&TokenKind::RParen, "`)` after effect names")?;
            effects = Some(names);
        }
        Ok((effects, effect_spans))
    }

    /// Lambda literal in expression position:
    /// `fn(x: Int) -> Int effects(io) { ... }` (no name, no
    /// contracts — those stay named-function-only).
    fn parse_lambda(&mut self) -> Result<Expr, ()> {
        let start = self.expect(&TokenKind::Fn, "`fn`")?.span.start;
        self.expect(&TokenKind::LParen, "`(` after `fn`")?;
        let params = self.parse_params()?;
        let ret = if self.eat(&TokenKind::Arrow) {
            self.skip_newlines();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.skip_newlines();
        let (effects, effect_spans) = self.parse_effects_clause()?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = Span::new(start, body.span.end);
        Ok(Expr::new(
            ExprKind::Lambda(Box::new(LambdaDecl {
                params,
                ret,
                effects,
                effect_spans,
                body,
                span,
            })),
            span,
        ))
    }

    fn parse_params(&mut self) -> Result<Vec<Param>, ()> {
        let mut params = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RParen) {
            let start = self.peek_span().start;
            let (name, name_span) = self.expect_ident("a parameter name")?;
            self.expect(&TokenKind::Colon, "`:` after the parameter name")?;
            self.skip_newlines();
            let ty = self.parse_type()?;
            let span = Span::new(start, ty_span(&ty).end);
            params.push(Param {
                name,
                name_span,
                ty,
                span,
            });
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
        }
        self.expect(&TokenKind::RParen, "`)` after parameters")?;
        Ok(params)
    }

    fn parse_test(&mut self) -> Result<TestDecl, ()> {
        let start = self.expect(&TokenKind::Test, "`test`")?.span.start;
        let (name, name_span) = match self.peek().clone() {
            TokenKind::Str(s) => {
                let span = self.peek_span();
                self.advance();
                (s, span)
            }
            _ => {
                self.error(
                    E0202,
                    "expected a string literal test name",
                    self.peek_span(),
                );
                return Err(());
            }
        };
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = Span::new(start, body.span.end);
        Ok(TestDecl {
            name,
            name_span,
            body,
            span,
        })
    }

    fn parse_enum(&mut self) -> Result<EnumDecl, ()> {
        let start = self.expect(&TokenKind::Enum, "`enum`")?.span.start;
        let (name, name_span) = self.expect_ident("an enum name")?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "`{` after the enum name")?;
        let mut variants = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) {
            let vstart = self.peek_span().start;
            let (vname, vname_span) = self.expect_ident("a variant name")?;
            let mut payload = Vec::new();
            if self.eat(&TokenKind::LParen) {
                self.skip_newlines();
                while !self.at(&TokenKind::RParen) {
                    payload.push(self.parse_type()?);
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                }
                self.expect(&TokenKind::RParen, "`)` after variant payload")?;
            }
            let vend = self.last_end();
            variants.push(Variant {
                name: vname,
                name_span: vname_span,
                payload,
                span: Span::new(vstart, vend),
            });
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
        }
        self.expect(&TokenKind::RBrace, "`}` after enum variants")?;
        let span = Span::new(start, self.last_end());
        Ok(EnumDecl {
            name,
            name_span,
            variants,
            span,
        })
    }

    fn parse_alias(&mut self) -> Result<AliasDecl, ()> {
        let start = self.expect(&TokenKind::Type, "`type`")?.span.start;
        let (name, name_span) = self.expect_ident("a type name")?;
        self.expect(&TokenKind::Eq, "`=` after the type name")?;
        self.skip_newlines();
        let ty = self.parse_type()?;
        let span = Span::new(start, ty_span(&ty).end);
        Ok(AliasDecl {
            name,
            name_span,
            ty,
            span,
        })
    }

    fn parse_import(&mut self) -> Result<(String, Option<String>, Span), ()> {
        let keyword = self.advance(); // `import` identifier
        self.skip_newlines();
        match self.peek().clone() {
            TokenKind::Str(path) => {
                let token = self.advance();
                let mut span = keyword.span.merge(token.span);
                // Optional namespace alias: `import "x" as lib`
                // (`as` is a contextual identifier here).
                let alias = if matches!(self.peek(), TokenKind::Ident(name) if name == "as") {
                    self.advance();
                    let (alias, alias_span) = self.expect_ident("a namespace alias after `as`")?;
                    span = span.merge(alias_span);
                    Some(alias)
                } else {
                    None
                };
                Ok((path, alias, span))
            }
            other => {
                self.error(
                    E0202,
                    format!(
                        "expected a plain string path after `import`, found {}",
                        other.describe()
                    ),
                    self.peek_span(),
                );
                Err(())
            }
        }
    }

    fn parse_global(&mut self) -> Result<GlobalDecl, ()> {
        let start = self.expect(&TokenKind::Let, "`let`")?.span.start;
        let mut_token = if self.at(&TokenKind::Mut) {
            let span = self.peek_span();
            self.advance();
            Some(span)
        } else {
            None
        };
        let (name, name_span) = self.expect_ident("a constant name")?;
        let ty = if self.eat(&TokenKind::Colon) {
            self.skip_newlines();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&TokenKind::Eq, "`=` in a constant declaration")?;
        self.skip_newlines();
        let value = self.parse_expr()?;
        if let Some(span) = mut_token {
            self.error(
                E0206,
                "top-level `let` bindings are constants and cannot be `mut`",
                span,
            )
            .help("Use a `let mut` inside a function for mutable state.");
        }
        let span = Span::new(start, value.span.end);
        Ok(GlobalDecl {
            name,
            name_span,
            ty,
            value,
            span,
        })
    }

    fn parse_block(&mut self) -> Result<Block, ()> {
        self.guarded(|this| this.parse_block_inner())
    }

    fn parse_block_inner(&mut self) -> Result<Block, ()> {
        let open = self.expect(&TokenKind::LBrace, "`{` to start a block")?;
        let mut stmts = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let stmt = self.parse_stmt()?;
            stmts.push(stmt);
            if self.at(&TokenKind::Newline) {
                self.skip_newlines();
            } else if !self.at(&TokenKind::RBrace) {
                self.error(
                    E0207,
                    format!(
                        "expected a newline or `}}` after this statement, found {}",
                        self.peek().describe()
                    ),
                    self.peek_span(),
                );
                return Err(());
            }
        }
        let close = self.expect(&TokenKind::RBrace, "`}` to close the block")?;
        let mut tail = None;
        if matches!(stmts.last(), Some(Stmt::Expr(_)))
            && let Some(Stmt::Expr(expr)) = stmts.pop()
        {
            tail = Some(Box::new(expr));
        }
        Ok(Block {
            stmts,
            tail,
            span: Span::new(open.span.start, close.span.end),
        })
    }

    fn parse_stmt(&mut self) -> Result<Stmt, ()> {
        match self.peek().clone() {
            TokenKind::Let => {
                let start = self.advance().span.start;
                let mutable = self.eat(&TokenKind::Mut);
                let (name, name_span) = self.expect_ident("a binding name")?;
                let ty = if self.eat(&TokenKind::Colon) {
                    self.skip_newlines();
                    Some(self.parse_type()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Eq, "`=` in a `let` binding")?;
                self.skip_newlines();
                let value = self.parse_expr()?;
                let span = Span::new(start, value.span.end);
                Ok(Stmt::Let {
                    name,
                    name_span,
                    mutable,
                    ty,
                    value,
                    span,
                })
            }
            TokenKind::While => {
                let start = self.advance().span.start;
                let cond = self.parse_expr()?;
                self.skip_newlines();
                let body = self.parse_block()?;
                let span = Span::new(start, body.span.end);
                Ok(Stmt::While { cond, body, span })
            }
            TokenKind::For => {
                let start = self.advance().span.start;
                let (name, name_span) = self.expect_ident("a loop variable")?;
                self.expect(&TokenKind::In, "`in` after the loop variable")?;
                let iter = self.parse_expr()?;
                self.skip_newlines();
                let body = self.parse_block()?;
                let span = Span::new(start, body.span.end);
                Ok(Stmt::For {
                    name,
                    name_span,
                    iter,
                    body,
                    span,
                })
            }
            TokenKind::Return => {
                let token = self.advance();
                let value =
                    if self.at(&TokenKind::Newline) || self.at(&TokenKind::RBrace) || self.at_eof()
                    {
                        None
                    } else {
                        Some(self.parse_expr()?)
                    };
                let end = value
                    .as_ref()
                    .map(|v| v.span.end)
                    .unwrap_or(self.last_end());
                Ok(Stmt::Return {
                    value,
                    span: Span::new(token.span.start, end),
                })
            }
            TokenKind::Break => {
                let span = self.advance().span;
                Ok(Stmt::Break(span))
            }
            TokenKind::Continue => {
                let span = self.advance().span;
                Ok(Stmt::Continue(span))
            }
            _ => {
                let target = self.parse_expr()?;
                if self.eat(&TokenKind::Eq) {
                    self.skip_newlines();
                    let value = self.parse_expr()?;
                    let span = Span::new(target.span.start, value.span.end);
                    Ok(Stmt::Assign {
                        target,
                        value,
                        span,
                    })
                } else {
                    Ok(Stmt::Expr(target))
                }
            }
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, ()> {
        self.guarded(|this| this.parse_binary(0))
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, ()> {
        let mut lhs = self.parse_unary()?;
        let mut chain = 0usize;
        loop {
            let op = match self.peek() {
                TokenKind::Or => BinOp::Or,
                TokenKind::And => BinOp::And,
                TokenKind::EqEq => BinOp::Eq,
                TokenKind::NotEq => BinOp::Ne,
                TokenKind::Lt => BinOp::Lt,
                TokenKind::Le => BinOp::Le,
                TokenKind::Gt => BinOp::Gt,
                TokenKind::Ge => BinOp::Ge,
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Rem,
                _ => break,
            };
            let prec = op.precedence();
            if prec < min_prec {
                break;
            }
            self.advance();
            chain += 1;
            if chain > MAX_CHAIN {
                self.error(
                    E0208,
                    "expression chain too long (limit 512 operators); split it into steps",
                    self.peek_span(),
                );
                return Err(());
            }
            self.skip_newlines();
            let rhs = self.parse_binary(prec + 1)?;
            let span = lhs.span.merge(rhs.span);
            lhs = Expr::new(ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span);
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, ()> {
        let start = self.peek_span().start;
        match self.peek() {
            TokenKind::Minus => {
                self.advance();
                let operand = self.guarded(|this| this.parse_unary())?;
                let span = Span::new(start, operand.span.end);
                Ok(Expr::new(
                    ExprKind::Unary(UnOp::Neg, Box::new(operand)),
                    span,
                ))
            }
            TokenKind::Not => {
                self.advance();
                let operand = self.guarded(|this| this.parse_unary())?;
                let span = Span::new(start, operand.span.end);
                Ok(Expr::new(
                    ExprKind::Unary(UnOp::Not, Box::new(operand)),
                    span,
                ))
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, ()> {
        let mut expr = self.parse_primary()?;
        let mut chain = 0usize;
        loop {
            if !matches!(
                self.peek(),
                TokenKind::LParen | TokenKind::LBracket | TokenKind::Dot | TokenKind::Question
            ) {
                break;
            }
            chain += 1;
            if chain > MAX_POSTFIX_CHAIN {
                self.error(
                    E0208,
                    "postfix chain too long (limit 100 operations); split it into steps",
                    self.peek_span(),
                );
                return Err(());
            }
            match self.peek().clone() {
                TokenKind::LParen => {
                    let open = self.advance();
                    let mut args = Vec::new();
                    self.skip_newlines();
                    while !self.at(&TokenKind::RParen) {
                        let named = matches!(self.peek(), TokenKind::Ident(_))
                            && matches!(self.peek_at(1), TokenKind::Colon);
                        if named {
                            let (name, name_span) = self.expect_ident("a field name")?;
                            self.expect(&TokenKind::Colon, "`:` after the field name")?;
                            self.skip_newlines();
                            let value = self.parse_expr()?;
                            args.push(Arg {
                                name: Some(name),
                                name_span: Some(name_span),
                                value,
                            });
                        } else {
                            let value = self.parse_expr()?;
                            args.push(Arg {
                                name: None,
                                name_span: None,
                                value,
                            });
                        }
                        self.skip_newlines();
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        self.skip_newlines();
                    }
                    let close = self.expect(&TokenKind::RParen, "`)` after arguments")?;
                    let span = Span::new(expr.span.start, close.span.end);
                    let _ = open;
                    expr = Expr::new(ExprKind::Call(Box::new(expr), args), span);
                }
                TokenKind::LBracket => {
                    self.advance();
                    self.skip_newlines();
                    let index = self.parse_expr()?;
                    self.skip_newlines();
                    let close = self.expect(&TokenKind::RBracket, "`]` after the index")?;
                    let span = Span::new(expr.span.start, close.span.end);
                    expr = Expr::new(ExprKind::Index(Box::new(expr), Box::new(index)), span);
                }
                TokenKind::Dot => {
                    self.advance();
                    let (field, field_span) = self.expect_ident("a field or variant name")?;
                    let span = Span::new(expr.span.start, field_span.end);
                    expr = match expr.kind {
                        ExprKind::Path(mut path) => {
                            path.push(field);
                            Expr::new(ExprKind::Path(path), span)
                        }
                        kind => Expr::new(
                            ExprKind::Field(
                                Box::new(Expr::new(kind, expr.span)),
                                field,
                                field_span,
                            ),
                            span,
                        ),
                    };
                }
                TokenKind::Question => {
                    let q = self.advance();
                    let span = Span::new(expr.span.start, q.span.end);
                    expr = Expr::new(ExprKind::Try(Box::new(expr)), span);
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, ()> {
        let token = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        match token.kind {
            TokenKind::Int(v) => {
                self.advance();
                Ok(Expr::new(ExprKind::Int(v), token.span))
            }
            TokenKind::Float(v) => {
                self.advance();
                Ok(Expr::new(ExprKind::Float(v), token.span))
            }
            TokenKind::Str(v) => {
                self.advance();
                Ok(Expr::new(ExprKind::Str(v), token.span))
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr::new(ExprKind::Bool(true), token.span))
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr::new(ExprKind::Bool(false), token.span))
            }
            TokenKind::Nil => {
                self.advance();
                Ok(Expr::new(ExprKind::Nil, token.span))
            }
            TokenKind::Ident(name) => {
                self.advance();
                Ok(Expr::new(ExprKind::Path(vec![name]), token.span))
            }
            TokenKind::FStr(parts) => {
                self.advance();
                let mut out = Vec::new();
                for part in parts {
                    match part {
                        FPart::Text(text) => out.push(StrPart::Text(text)),
                        FPart::Expr(tokens) => {
                            let mut sub = Parser::with_depth(tokens, self.depth);
                            let expr = match sub.parse_expr() {
                                Ok(expr) => expr,
                                Err(()) => {
                                    // Sub-parser errors must reach the
                                    // caller: swallowing them here once
                                    // silently truncated programs
                                    // (item dropped, no diagnostics).
                                    self.diagnostics.extend(sub.diagnostics);
                                    return Err(());
                                }
                            };
                            sub.skip_newlines();
                            if !sub.at_eof() {
                                let found = sub.peek().describe();
                                sub.error(
                                    E0201,
                                    format!("unexpected {found} after interpolation expression"),
                                    sub.peek_span(),
                                );
                                self.diagnostics.extend(sub.diagnostics);
                                return Err(());
                            }
                            self.diagnostics.extend(sub.diagnostics);
                            out.push(StrPart::Expr(expr));
                        }
                    }
                }
                Ok(Expr::new(ExprKind::Interp(out), token.span))
            }
            TokenKind::LParen => {
                self.advance();
                self.skip_newlines();
                let mut expr = self.parse_expr()?;
                self.skip_newlines();
                let close = self.expect(&TokenKind::RParen, "`)` after the expression")?;
                expr.span = Span::new(token.span.start, close.span.end);
                Ok(expr)
            }
            TokenKind::LBracket => {
                self.advance();
                let mut items = Vec::new();
                let mut entries: Vec<(Expr, Expr)> = Vec::new();
                let mut is_map = false;
                self.skip_newlines();
                if self.eat(&TokenKind::Colon) {
                    is_map = true;
                    self.skip_newlines();
                }
                while !self.at(&TokenKind::RBracket) {
                    let first = self.parse_expr()?;
                    self.skip_newlines();
                    if self.eat(&TokenKind::Colon) {
                        is_map = true;
                        self.skip_newlines();
                        let value = self.parse_expr()?;
                        entries.push((first, value));
                    } else {
                        if is_map {
                            self.error(
                                E0201,
                                "map literal entries must be `key: value` pairs",
                                first.span,
                            );
                            return Err(());
                        }
                        items.push(first);
                    }
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                }
                let close = self.expect(&TokenKind::RBracket, "`]` after the literal")?;
                if is_map {
                    Ok(Expr::new(
                        ExprKind::MapLit(entries),
                        Span::new(token.span.start, close.span.end),
                    ))
                } else {
                    Ok(Expr::new(
                        ExprKind::List(items),
                        Span::new(token.span.start, close.span.end),
                    ))
                }
            }
            TokenKind::If => self.parse_if(),
            TokenKind::Match => self.parse_match(),
            TokenKind::LBrace => {
                let block = self.parse_block()?;
                let span = block.span;
                Ok(Expr::new(ExprKind::Block(block), span))
            }
            TokenKind::Fn => self.parse_lambda(),
            other => {
                self.error(
                    E0203,
                    format!("expected an expression, found {}", other.describe()),
                    token.span,
                );
                Err(())
            }
        }
    }

    fn parse_if(&mut self) -> Result<Expr, ()> {
        // `else if` chains recurse through here directly, bypassing the
        // parse_expr guard, so count them too.
        self.guarded(|this| this.parse_if_inner())
    }

    fn parse_if_inner(&mut self) -> Result<Expr, ()> {
        let start = self.expect(&TokenKind::If, "`if`")?.span.start;
        let cond = self.parse_expr()?;
        self.skip_newlines();
        let then_block = self.parse_block()?;
        let mut end = then_block.span.end;
        let else_block = if self.eat(&TokenKind::Else) {
            self.skip_newlines();
            if self.at(&TokenKind::If) {
                let nested = self.parse_if()?;
                end = nested.span.end;
                Some(Block {
                    stmts: Vec::new(),
                    span: nested.span,
                    tail: Some(Box::new(nested)),
                })
            } else {
                let block = self.parse_block()?;
                end = block.span.end;
                Some(block)
            }
        } else {
            None
        };
        Ok(Expr::new(
            ExprKind::If(Box::new(cond), then_block, else_block),
            Span::new(start, end),
        ))
    }

    fn parse_match(&mut self) -> Result<Expr, ()> {
        let start = self.expect(&TokenKind::Match, "`match`")?.span.start;
        let scrutinee = self.parse_expr()?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "`{` after the match value")?;
        let mut arms = Vec::new();
        self.skip_newlines();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let arm_start = self.peek_span().start;
            let pattern = self.parse_pattern()?;
            let guard = if self.eat(&TokenKind::If) {
                self.skip_newlines();
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&TokenKind::FatArrow, "`=>` after the pattern")?;
            self.skip_newlines();
            let body = if self.at(&TokenKind::LBrace) {
                let block = self.parse_block()?;
                let span = block.span;
                Expr::new(ExprKind::Block(block), span)
            } else {
                self.parse_expr()?
            };
            let span = Span::new(arm_start, body.span.end);
            arms.push(MatchArm {
                pattern,
                guard,
                body: Box::new(body),
                span,
            });
            self.skip_newlines();
            if self.eat(&TokenKind::Comma) {
                self.skip_newlines();
            }
        }
        let close = self.expect(&TokenKind::RBrace, "`}` after match arms")?;
        Ok(Expr::new(
            ExprKind::Match(Box::new(scrutinee), arms),
            Span::new(start, close.span.end),
        ))
    }

    fn parse_pattern(&mut self) -> Result<Pattern, ()> {
        self.guarded(|this| this.parse_pattern_inner())
    }

    fn parse_pattern_inner(&mut self) -> Result<Pattern, ()> {
        let token = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        match token.kind {
            TokenKind::Ident(name) => {
                self.advance();
                if name == "_" {
                    return Ok(Pattern::Wild(token.span));
                }
                let mut path = vec![name];
                while self.eat(&TokenKind::Dot) {
                    let (segment, _) = self.expect_ident("a variant name")?;
                    path.push(segment);
                }
                if self.eat(&TokenKind::LParen) {
                    let mut args = Vec::new();
                    self.skip_newlines();
                    while !self.at(&TokenKind::RParen) {
                        args.push(self.parse_pattern()?);
                        self.skip_newlines();
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        self.skip_newlines();
                    }
                    let close = self.expect(&TokenKind::RParen, "`)` after variant patterns")?;
                    return Ok(Pattern::Variant {
                        span: Span::new(token.span.start, close.span.end),
                        path,
                        args,
                    });
                }
                let first = path.first().cloned().unwrap_or_default();
                let looks_variant =
                    path.len() > 1 || first.chars().next().is_some_and(|c| c.is_ascii_uppercase());
                if looks_variant {
                    Ok(Pattern::Variant {
                        path,
                        args: Vec::new(),
                        span: token.span,
                    })
                } else {
                    Ok(Pattern::Bind(first, token.span))
                }
            }
            TokenKind::Int(v) => {
                self.advance();
                Ok(Pattern::Int(v, token.span))
            }
            TokenKind::Float(v) => {
                self.advance();
                Ok(Pattern::Float(v, token.span))
            }
            TokenKind::Str(v) => {
                self.advance();
                Ok(Pattern::Str(v, token.span))
            }
            TokenKind::True => {
                self.advance();
                Ok(Pattern::Bool(true, token.span))
            }
            TokenKind::False => {
                self.advance();
                Ok(Pattern::Bool(false, token.span))
            }
            TokenKind::Nil => {
                self.advance();
                Ok(Pattern::Nil(token.span))
            }
            TokenKind::Minus => {
                self.advance();
                let next = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
                match next.kind {
                    TokenKind::Int(v) => {
                        self.advance();
                        Ok(Pattern::Int(-v, Span::new(token.span.start, next.span.end)))
                    }
                    TokenKind::Float(v) => {
                        self.advance();
                        Ok(Pattern::Float(
                            -v,
                            Span::new(token.span.start, next.span.end),
                        ))
                    }
                    other => {
                        self.error(
                            E0203,
                            format!(
                                "expected a number after `-` in a pattern, found {}",
                                other.describe()
                            ),
                            next.span,
                        );
                        Err(())
                    }
                }
            }
            other => {
                self.error(
                    E0203,
                    format!("expected a pattern, found {}", other.describe()),
                    token.span,
                );
                Err(())
            }
        }
    }

    fn parse_type(&mut self) -> Result<TypeExpr, ()> {
        self.guarded(|this| this.parse_type_inner())
    }

    fn parse_type_inner(&mut self) -> Result<TypeExpr, ()> {
        let token = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        match token.kind {
            TokenKind::Fn => {
                // `fn(T1, T2) -> R effects(a, b)` function type.
                let start = token.span.start;
                self.advance();
                self.expect(&TokenKind::LParen, "`(` after `fn` in a function type")?;
                let mut params = Vec::new();
                self.skip_newlines();
                while !self.at(&TokenKind::RParen) {
                    params.push(self.parse_type()?);
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                }
                self.expect(&TokenKind::RParen, "`)` after function type parameters")?;
                self.expect(&TokenKind::Arrow, "`->` before the function type result")?;
                self.skip_newlines();
                let ret = self.parse_type()?;
                self.skip_newlines();
                let (effects, effect_spans) = self.parse_effects_clause()?;
                let end = if let Some(spans) = effect_spans.last() {
                    spans.end
                } else {
                    ty_span(&ret).end
                };
                Ok(TypeExpr::Fn {
                    params,
                    ret: Box::new(ret),
                    effects: effects.unwrap_or_default(),
                    effect_spans,
                    span: Span::new(start, end),
                })
            }
            TokenKind::Ident(name) => {
                self.advance();
                // Dotted type names (`lib.Point`) parse as one
                // Named type; the loader's namespace rewrite
                // resolves the head segment against the file's
                // import aliases.
                let mut name = name;
                let mut end = token.span.end;
                while self.at(&TokenKind::Dot) {
                    self.advance();
                    let (segment, segment_span) =
                        self.expect_ident("a type name segment after `.`")?;
                    name = format!("{name}.{segment}");
                    end = segment_span.end;
                }
                let mut args = Vec::new();
                if self.eat(&TokenKind::Lt) {
                    self.skip_newlines();
                    while !self.at(&TokenKind::Gt) {
                        args.push(self.parse_type()?);
                        self.skip_newlines();
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        self.skip_newlines();
                    }
                    let close = self.expect(&TokenKind::Gt, "`>` after type arguments")?;
                    end = close.span.end;
                }
                Ok(TypeExpr::Named {
                    name,
                    args,
                    span: Span::new(token.span.start, end),
                })
            }
            TokenKind::LBrace => {
                self.advance();
                let mut fields = Vec::new();
                self.skip_newlines();
                while !self.at(&TokenKind::RBrace) {
                    let fstart = self.peek_span().start;
                    let (name, name_span) = self.expect_ident("a field name")?;
                    self.expect(&TokenKind::Colon, "`:` after the field name")?;
                    self.skip_newlines();
                    let ty = self.parse_type()?;
                    let span = Span::new(fstart, ty_span(&ty).end);
                    fields.push(FieldType {
                        name,
                        name_span,
                        ty,
                        span,
                    });
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                }
                let close = self.expect(&TokenKind::RBrace, "`}` after record fields")?;
                Ok(TypeExpr::Record {
                    fields,
                    span: Span::new(token.span.start, close.span.end),
                })
            }
            other => {
                self.error(
                    E0202,
                    format!("expected a type, found {}", other.describe()),
                    token.span,
                );
                Err(())
            }
        }
    }
}

fn ty_span(ty: &TypeExpr) -> Span {
    match ty {
        TypeExpr::Named { span, .. }
        | TypeExpr::Record { span, .. }
        | TypeExpr::Fn { span, .. } => *span,
    }
}
