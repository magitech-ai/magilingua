//! The canonical Magilingua formatter. Deterministic, total over the AST, and
//! idempotent by construction: `format(format(x)) == format(x)`.
//!
//! Comments are preserved. A comment on its own line stays on its own line
//! before the following item or statement-ish construct; a trailing comment
//! after code on the same line is moved to its own line above the next item
//! (documented v0.1 limitation — formatting never loses a comment).

use crate::ast::*;

pub fn format_program(program: &Program) -> String {
    // Host-built deep trees must not recurse here either; render a
    // comment-only marker (reparses to the empty program) instead.
    if depth_excess_span(program).is_some() {
        return "## nesting depth limit exceeded\n".to_string();
    }
    let mut out = String::new();
    let mut comment_index = 0;
    let comments = &program.comments;

    let emit_comments_until = |out: &mut String, limit: usize, idx: &mut usize| {
        while *idx < comments.len() && comments[*idx].span.end <= limit {
            out.push_str(&comments[*idx].render());
            out.push('\n');
            *idx += 1;
        }
    };

    for item in &program.items {
        emit_comments_until(&mut out, item.span().start, &mut comment_index);
        out.push_str(&format_item(item));
        out.push_str("\n\n");
    }
    while comment_index < comments.len() {
        out.push_str(&comments[comment_index].render());
        out.push('\n');
        comment_index += 1;
    }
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

fn format_item(item: &Item) -> String {
    match item {
        Item::Import { path, .. } => format!("import \"{}\"", escape_str(path)),
        Item::Fn(decl) => format_fn(decl),
        Item::Test(decl) => {
            let mut out = format!("test \"{}\"", escape_str(&decl.name));
            out.push(' ');
            out.push_str(&format_block(&decl.body, 0));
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
            out.push_str(&format_expr(&decl.value, 0));
            out
        }
    }
}

fn format_fn(decl: &FnDecl) -> String {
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
        out.push_str(&format!("\n    requires {}", format_expr(condition, 0)));
    }
    for condition in &decl.ensures {
        out.push_str(&format!("\n    ensures {}", format_expr(condition, 0)));
    }
    if decl.requires.is_empty() && decl.ensures.is_empty() {
        out.push(' ');
    } else {
        out.push('\n');
    }
    out.push_str(&format_block(&decl.body, 0));
    out
}

fn format_block(block: &Block, level: usize) -> String {
    if block.stmts.is_empty() && block.tail.is_none() {
        return "{}".to_string();
    }
    let mut out = String::from("{\n");
    for stmt in &block.stmts {
        out.push_str(&format_stmt(stmt, level + 1));
        out.push('\n');
    }
    if let Some(tail) = &block.tail {
        out.push_str(&indent(level + 1));
        out.push_str(&format_expr_l(tail, 0, level + 1));
        out.push('\n');
    }
    out.push_str(&indent(level));
    out.push('}');
    out
}

fn format_stmt(stmt: &Stmt, level: usize) -> String {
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
            out.push_str(&format_expr_l(value, 0, level));
            out
        }
        Stmt::Assign { target, value, .. } => {
            format!(
                "{pad}{} = {}",
                format_expr_l(target, 0, level),
                format_expr_l(value, 0, level)
            )
        }
        Stmt::Expr(expr) => format!("{pad}{}", format_expr_l(expr, 0, level)),
        Stmt::Return { value, .. } => match value {
            Some(expr) => format!("{pad}return {}", format_expr_l(expr, 0, level)),
            None => format!("{pad}return"),
        },
        Stmt::While { cond, body, .. } => {
            format!(
                "{pad}while {} {}",
                format_expr_l(cond, 0, level),
                format_block(body, level)
            )
        }
        Stmt::For {
            name, iter, body, ..
        } => format!(
            "{pad}for {name} in {} {}",
            format_expr_l(iter, 0, level),
            format_block(body, level)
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
    }
}

pub fn format_expr(expr: &Expr, parent_prec: u8) -> String {
    format_expr_l(expr, parent_prec, 0)
}

pub fn format_expr_l(expr: &Expr, parent_prec: u8, level: usize) -> String {
    let (rendered, prec) = format_expr_inner(expr, level);
    if prec < parent_prec {
        format!("({rendered})")
    } else {
        rendered
    }
}

fn format_expr_inner(expr: &Expr, level: usize) -> (String, u8) {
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
                        out.push_str(&format_expr_l(inner, 0, level));
                        out.push('}');
                    }
                }
            }
            out.push('"');
            (out, 7)
        }
        ExprKind::Path(path) => (path.join("."), 7),
        ExprKind::List(items) => {
            let rendered: Vec<String> = items.iter().map(|e| format_expr_l(e, 0, level)).collect();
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
                            format_expr_l(k, 0, level),
                            format_expr_l(v, 0, level)
                        )
                    })
                    .collect();
                (format!("[{}]", rendered.join(", ")), 7)
            }
        }
        ExprKind::Field(base, field, _) => {
            (format!("{}.{}", format_expr_l(base, 7, level), field), 7)
        }
        ExprKind::Index(base, index) => (
            format!(
                "{}[{}]",
                format_expr_l(base, 7, level),
                format_expr_l(index, 0, level)
            ),
            7,
        ),
        ExprKind::Call(callee, args) => {
            let rendered: Vec<String> = args
                .iter()
                .map(|arg| match &arg.name {
                    Some(name) => format!("{name}: {}", format_expr_l(&arg.value, 0, level)),
                    None => format_expr_l(&arg.value, 0, level),
                })
                .collect();
            (
                format!(
                    "{}({})",
                    format_expr_l(callee, 7, level),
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
            (format!("{}{}", symbol, format_expr_l(operand, 6, level)), 6)
        }
        ExprKind::Binary(op, lhs, rhs) => {
            let prec = op.precedence();
            let rendered = format!(
                "{} {} {}",
                format_expr_l(lhs, prec, level),
                op.symbol(),
                format_expr_l(rhs, prec + 1, level)
            );
            (rendered, prec)
        }
        ExprKind::If(cond, then_block, else_block) => {
            let mut out = format!(
                "if {} {}",
                format_expr_l(cond, 0, level),
                format_block(then_block, level)
            );
            if let Some(block) = else_block {
                // `else if` was desugared to a block whose tail is the nested
                // if; detect that shape to keep chains readable.
                if block.stmts.is_empty()
                    && let Some(tail) = &block.tail
                    && matches!(tail.kind, ExprKind::If(..))
                {
                    out.push_str(&format!(" else {}", format_expr_l(tail, 0, level)));
                    return (out, 0);
                }
                out.push_str(&format!(" else {}", format_block(block, level)));
            }
            (out, 0)
        }
        ExprKind::Match(scrutinee, arms) => {
            let mut out = format!("match {} {{\n", format_expr_l(scrutinee, 0, level));
            for arm in arms {
                out.push_str(&format!(
                    "{}    {}",
                    indent(level),
                    format_pattern(&arm.pattern)
                ));
                if let Some(guard) = &arm.guard {
                    out.push_str(&format!(" if {}", format_expr_l(guard, 0, level + 1)));
                }
                out.push_str(" => ");
                out.push_str(&format_arm_body_l(&arm.body, level + 1));
                out.push_str(",\n");
            }
            out.push_str(&indent(level));
            out.push('}');
            (out, 0)
        }
        ExprKind::Block(block) => (format_block(block, level), 0),
        ExprKind::Try(inner) => (format!("{}?", format_expr_l(inner, 7, level)), 7),
    }
}

fn format_arm_body_l(body: &Expr, level: usize) -> String {
    format_expr_l(body, 0, level)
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
