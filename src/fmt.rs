//! The canonical Magilingua formatter. Deterministic, total over the AST, and
//! idempotent by construction: `format(format(x)) == format(x)`.
//!
//! Comments are preserved. A comment on its own line is emitted on its
//! own line at the indentation of the following item or statement; a
//! trailing comment (code before it on the source line) stays trailing
//! its statement or item. Comments in positions the formatter does not
//! model — inside expressions, match arms, enum declarations, on a
//! function signature line — are relocated to the following statement,
//! block end, or item boundary; formatting never loses a comment and
//! stays idempotent.

use crate::ast::*;
use crate::token::Comment;

/// Comment cursor. The formatter walks items and statements in
/// source order, so pending comments are consumed in source order
/// at the first modeled boundary that reaches them.
struct Comments<'a> {
    list: &'a [Comment],
    idx: usize,
}

impl<'a> Comments<'a> {
    fn new(list: &'a [Comment]) -> Self {
        Comments { list, idx: 0 }
    }

    fn peek(&self) -> Option<&'a Comment> {
        self.list.get(self.idx)
    }

    /// Emit every pending comment whose span ends at or before
    /// `limit`, each on its own line at `pad`. Used before an
    /// item or statement and before a block's closing brace.
    fn emit_before(&mut self, out: &mut String, limit: usize, pad: &str) {
        while let Some(comment) = self.peek() {
            if comment.span.end > limit {
                break;
            }
            out.push_str(pad);
            out.push_str(&comment.render());
            out.push('\n');
            self.idx += 1;
        }
    }

    /// Attach the next comment to the construct ending at
    /// `construct_end` when it truly trails that construct: it is
    /// flagged trailing, follows the construct, starts on the
    /// construct's last line (at or after that line's start, which
    /// lies before the construct's end), and precedes the next
    /// construct at `next_start` — so a comment trailing the next
    /// same-line construct is never stolen.
    fn emit_trailing(&mut self, out: &mut String, construct_end: usize, next_start: usize) {
        let Some(comment) = self.peek() else {
            return;
        };
        if comment.trailing
            && comment.span.start >= construct_end
            && comment.span.start < next_start
            && comment.line_start < construct_end
        {
            out.push_str("  ");
            out.push_str(&comment.render());
            self.idx += 1;
        }
    }
}

pub fn format_program(program: &Program) -> String {
    // Host-built deep trees must not recurse here either; render a
    // comment-only marker (reparses to the empty program) instead.
    if depth_excess_span(program).is_some() {
        return "## nesting depth limit exceeded\n".to_string();
    }
    let mut out = String::new();
    let mut comments = Comments::new(&program.comments);

    for (index, item) in program.items.iter().enumerate() {
        comments.emit_before(&mut out, item.span().start, "");
        out.push_str(&format_item(&mut comments, item));
        let next_start = program
            .items
            .get(index + 1)
            .map(|next| next.span().start)
            .unwrap_or(usize::MAX);
        comments.emit_trailing(&mut out, item.span().end, next_start);
        out.push_str("\n\n");
    }
    comments.emit_before(&mut out, usize::MAX, "");
    // Collapse trailing blank lines to exactly one final newline.
    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn indent(level: usize) -> String {
    "    ".repeat(level)
}

fn format_item(comments: &mut Comments, item: &Item) -> String {
    match item {
        Item::Import { path, alias, .. } => {
            let mut out = format!("import \"{}\"", escape_str(path));
            if let Some(alias) = alias {
                out.push_str(&format!(" as {alias}"));
            }
            out
        }
        Item::Fn(decl) => format_fn(comments, decl),
        Item::Test(decl) => {
            let mut out = format!("test \"{}\"", escape_str(&decl.name));
            out.push(' ');
            out.push_str(&format_block(comments, &decl.body, 0));
            out
        }
        Item::Enum(decl) => {
            let mut out = format!("enum {} {{\n", decl.name);
            for variant in &decl.variants {
                out.push_str(&format!("    {}", variant.name));
                if !variant.payload.is_empty() {
                    let payload: Vec<String> = variant.payload.iter().map(format_type).collect();
                    out.push_str(&format!("({})", payload.join(", ")));
                }
                out.push_str(",\n");
            }
            out.push('}');
            out
        }
        Item::Alias(decl) => {
            format!("type {} = {}", decl.name, format_type(&decl.ty))
        }
        Item::Global(decl) => {
            let mut out = format!("let {}", decl.name);
            if let Some(ty) = &decl.ty {
                out.push_str(&format!(": {}", format_type(ty)));
            }
            out.push_str(" = ");
            out.push_str(&format_expr_l(comments, &decl.value, 0, 0));
            out
        }
    }
}

fn format_fn(comments: &mut Comments, decl: &FnDecl) -> String {
    let mut out = format!("fn {}(", decl.name);
    let params: Vec<String> = decl
        .params
        .iter()
        .map(|p| format!("{}: {}", p.name, format_type(&p.ty)))
        .collect();
    out.push_str(&params.join(", "));
    out.push(')');
    if let Some(ret) = &decl.ret {
        out.push_str(&format!(" -> {}", format_type(ret)));
    }
    if let Some(effects) = &decl.effects {
        out.push_str(&format!(" effects({})", effects.join(", ")));
    }
    for condition in &decl.requires {
        out.push_str(&format!(
            "\n    requires {}",
            format_expr_l(comments, condition, 0, 0)
        ));
    }
    for condition in &decl.ensures {
        out.push_str(&format!(
            "\n    ensures {}",
            format_expr_l(comments, condition, 0, 0)
        ));
    }
    if decl.requires.is_empty() && decl.ensures.is_empty() {
        out.push(' ');
    } else {
        out.push('\n');
    }
    out.push_str(&format_block(comments, &decl.body, 0));
    out
}

fn format_block(comments: &mut Comments, block: &Block, level: usize) -> String {
    // An otherwise-empty block still expands when a comment lives
    // inside it, so the comment keeps a line of its own.
    let has_comment = comments
        .peek()
        .is_some_and(|comment| comment.span.start < block.span.end);
    if block.stmts.is_empty() && block.tail.is_none() && !has_comment {
        return "{}".to_string();
    }
    let mut out = String::from("{\n");
    let pad = indent(level + 1);
    for (index, stmt) in block.stmts.iter().enumerate() {
        comments.emit_before(&mut out, stmt.span().start, &pad);
        out.push_str(&format_stmt(comments, stmt, level + 1));
        let next_start = block
            .stmts
            .get(index + 1)
            .map(|next| next.span().start)
            .or_else(|| block.tail.as_ref().map(|tail| tail.span.start))
            .unwrap_or(block.span.end);
        comments.emit_trailing(&mut out, stmt.span().end, next_start);
        out.push('\n');
    }
    if let Some(tail) = &block.tail {
        comments.emit_before(&mut out, tail.span.start, &pad);
        out.push_str(&pad);
        out.push_str(&format_expr_l(comments, tail, 0, level + 1));
        comments.emit_trailing(&mut out, tail.span.end, block.span.end);
        out.push('\n');
    }
    comments.emit_before(&mut out, block.span.end, &pad);
    out.push_str(&indent(level));
    out.push('}');
    out
}

fn format_stmt(comments: &mut Comments, stmt: &Stmt, level: usize) -> String {
    let pad = indent(level);
    match stmt {
        Stmt::Let {
            name,
            mutable,
            ty,
            value,
            ..
        } => {
            let mut out = format!("{pad}let ");
            if *mutable {
                out.push_str("mut ");
            }
            out.push_str(name);
            if let Some(ty) = ty {
                out.push_str(&format!(": {}", format_type(ty)));
            }
            out.push_str(" = ");
            out.push_str(&format_expr_l(comments, value, 0, level));
            out
        }
        Stmt::Assign { target, value, .. } => {
            format!(
                "{pad}{} = {}",
                format_expr_l(comments, target, 0, level),
                format_expr_l(comments, value, 0, level)
            )
        }
        Stmt::Expr(expr) => format!("{pad}{}", format_expr_l(comments, expr, 0, level)),
        Stmt::Return { value, .. } => match value {
            Some(expr) => {
                format!("{pad}return {}", format_expr_l(comments, expr, 0, level))
            }
            None => format!("{pad}return"),
        },
        Stmt::While { cond, body, .. } => {
            format!(
                "{pad}while {} {}",
                format_expr_l(comments, cond, 0, level),
                format_block(comments, body, level)
            )
        }
        Stmt::For {
            name, iter, body, ..
        } => format!(
            "{pad}for {name} in {} {}",
            format_expr_l(comments, iter, 0, level),
            format_block(comments, body, level)
        ),
        Stmt::Break(_) => format!("{pad}break"),
        Stmt::Continue(_) => format!("{pad}continue"),
    }
}

fn format_type(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::Named { name, args, .. } => {
            if args.is_empty() {
                name.clone()
            } else {
                let rendered: Vec<String> = args.iter().map(format_type).collect();
                format!("{name}<{}>", rendered.join(", "))
            }
        }
        TypeExpr::Record { fields, .. } => {
            if fields.is_empty() {
                "{}".to_string()
            } else {
                let rendered: Vec<String> = fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, format_type(&f.ty)))
                    .collect();
                format!("{{ {} }}", rendered.join(", "))
            }
        }
        TypeExpr::Fn {
            params,
            ret,
            effects,
            ..
        } => {
            let params: Vec<String> = params.iter().map(format_type).collect();
            let mut out = format!("fn({}) -> {}", params.join(", "), format_type(ret));
            if !effects.is_empty() {
                out.push_str(&format!(" effects({})", effects.join(", ")));
            }
            out
        }
    }
}

pub fn format_expr(expr: &Expr, parent_prec: u8) -> String {
    // Standalone expression formatting carries no comment cursor:
    // comments only exist in program context (`format_program`).
    let mut comments = Comments::new(&[]);
    format_expr_l(&mut comments, expr, parent_prec, 0)
}

fn format_expr_l(comments: &mut Comments, expr: &Expr, parent_prec: u8, level: usize) -> String {
    let (rendered, prec) = format_expr_inner(comments, expr, level);
    if prec < parent_prec {
        format!("({rendered})")
    } else {
        rendered
    }
}

fn format_expr_inner(comments: &mut Comments, expr: &Expr, level: usize) -> (String, u8) {
    match &expr.kind {
        ExprKind::Int(v) => (v.to_string(), 7),
        ExprKind::Float(v) => (format_float_literal(*v), 7),
        ExprKind::Bool(v) => (v.to_string(), 7),
        ExprKind::Str(v) => (format!("\"{}\"", escape_str(v)), 7),
        ExprKind::Nil => ("nil".to_string(), 7),
        ExprKind::Interp(parts) => {
            let mut out = String::from("f\"");
            for part in parts {
                match part {
                    StrPart::Text(text) => out.push_str(&escape_interp_text(text)),
                    StrPart::Expr(inner) => {
                        out.push('{');
                        out.push_str(&format_expr_l(comments, inner, 0, level));
                        out.push('}');
                    }
                }
            }
            out.push('"');
            (out, 7)
        }
        ExprKind::Path(path) => (path.join("."), 7),
        ExprKind::List(items) => {
            let rendered: Vec<String> = items
                .iter()
                .map(|e| format_expr_l(comments, e, 0, level))
                .collect();
            (format!("[{}]", rendered.join(", ")), 7)
        }
        ExprKind::MapLit(entries) => {
            if entries.is_empty() {
                ("[:]".to_string(), 7)
            } else {
                let rendered: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            format_expr_l(comments, k, 0, level),
                            format_expr_l(comments, v, 0, level)
                        )
                    })
                    .collect();
                (format!("[{}]", rendered.join(", ")), 7)
            }
        }
        ExprKind::Field(base, field, _) => (
            format!("{}.{}", format_expr_l(comments, base, 7, level), field),
            7,
        ),
        ExprKind::Index(base, index) => (
            format!(
                "{}[{}]",
                format_expr_l(comments, base, 7, level),
                format_expr_l(comments, index, 0, level)
            ),
            7,
        ),
        ExprKind::Call(callee, args) => {
            let rendered: Vec<String> = args
                .iter()
                .map(|arg| match &arg.name {
                    Some(name) => {
                        format!("{name}: {}", format_expr_l(comments, &arg.value, 0, level))
                    }
                    None => format_expr_l(comments, &arg.value, 0, level),
                })
                .collect();
            (
                format!(
                    "{}({})",
                    format_expr_l(comments, callee, 7, level),
                    rendered.join(", ")
                ),
                7,
            )
        }
        ExprKind::Unary(op, operand) => {
            let symbol = match op {
                UnOp::Neg => "-",
                UnOp::Not => "not ",
            };
            (
                format!("{}{}", symbol, format_expr_l(comments, operand, 6, level)),
                6,
            )
        }
        ExprKind::Binary(op, lhs, rhs) => {
            let prec = op.precedence();
            let rendered = format!(
                "{} {} {}",
                format_expr_l(comments, lhs, prec, level),
                op.symbol(),
                format_expr_l(comments, rhs, prec + 1, level)
            );
            (rendered, prec)
        }
        ExprKind::Lambda(decl) => {
            let params: Vec<String> = decl
                .params
                .iter()
                .map(|p| format!("{}: {}", p.name, format_type(&p.ty)))
                .collect();
            let mut out = format!("fn({})", params.join(", "));
            if let Some(ret) = &decl.ret {
                out.push_str(&format!(" -> {}", format_type(ret)));
            }
            if let Some(effects) = &decl.effects {
                out.push_str(&format!(" effects({})", effects.join(", ")));
            }
            out.push(' ');
            out.push_str(&format_block(comments, &decl.body, level));
            (out, 0)
        }
        ExprKind::If(cond, then_block, else_block) => {
            let mut out = format!(
                "if {} {}",
                format_expr_l(comments, cond, 0, level),
                format_block(comments, then_block, level)
            );
            if let Some(block) = else_block {
                // `else if` was desugared to a block whose tail is the nested
                // if; detect that shape to keep chains readable.
                if block.stmts.is_empty()
                    && let Some(tail) = &block.tail
                    && matches!(tail.kind, ExprKind::If(..))
                {
                    out.push_str(&format!(
                        " else {}",
                        format_expr_l(comments, tail, 0, level)
                    ));
                    return (out, 0);
                }
                out.push_str(&format!(" else {}", format_block(comments, block, level)));
            }
            (out, 0)
        }
        ExprKind::Match(scrutinee, arms) => {
            let mut out = format!(
                "match {} {{\n",
                format_expr_l(comments, scrutinee, 0, level)
            );
            for arm in arms {
                out.push_str(&format!(
                    "{}    {}",
                    indent(level),
                    format_pattern(&arm.pattern)
                ));
                if let Some(guard) = &arm.guard {
                    out.push_str(&format!(
                        " if {}",
                        format_expr_l(comments, guard, 0, level + 1)
                    ));
                }
                out.push_str(" => ");
                out.push_str(&format_arm_body_l(comments, &arm.body, level + 1));
                out.push_str(",\n");
            }
            out.push_str(&indent(level));
            out.push('}');
            (out, 0)
        }
        ExprKind::Block(block) => (format_block(comments, block, level), 0),
        ExprKind::Try(inner) => (format!("{}?", format_expr_l(comments, inner, 7, level)), 7),
    }
}

fn format_arm_body_l(comments: &mut Comments, body: &Expr, level: usize) -> String {
    format_expr_l(comments, body, 0, level)
}

fn format_pattern(pattern: &Pattern) -> String {
    match pattern {
        Pattern::Wild(_) => "_".to_string(),
        Pattern::Bind(name, _) => name.clone(),
        Pattern::Int(v, _) => v.to_string(),
        Pattern::Float(v, _) => format_float_literal(*v),
        Pattern::Str(v, _) => format!("\"{}\"", escape_str(v)),
        Pattern::Bool(v, _) => v.to_string(),
        Pattern::Nil(_) => "nil".to_string(),
        Pattern::Variant { path, args, .. } => {
            if args.is_empty() {
                path.join(".")
            } else {
                let rendered: Vec<String> = args.iter().map(format_pattern).collect();
                format!("{}({})", path.join("."), rendered.join(", "))
            }
        }
    }
}

pub fn format_float_literal(v: f64) -> String {
    crate::runtime::format_float(v)
}

pub fn escape_str(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn escape_interp_text(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '{' => out.push_str("{{"),
            '}' => out.push_str("}}"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}
