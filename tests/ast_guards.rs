//! Public-AST depth guards: caller-built program trees bypass the
//! parser's nesting bounds, so the checker, formatter, and runtime
//! validate depth iteratively at their entry points. A host-built
//! 5,000-deep tree must produce a named diagnostic (E0208) or the
//! formatter's marker — never a stack overflow.

use magilingua::ast::*;
use magilingua::check::check;
use magilingua::fmt::format_program;
use magilingua::runtime::{Policy, run_main};
use magilingua::span::Span;

fn span() -> Span {
    Span::point(0)
}

fn deep_expr(depth: usize) -> Expr {
    let mut expr = Expr::new(ExprKind::Int(1), span());
    for _ in 0..depth {
        expr = Expr::new(
            ExprKind::Binary(
                BinOp::Add,
                Box::new(expr),
                Box::new(Expr::new(ExprKind::Int(1), span())),
            ),
            span(),
        );
    }
    expr
}

fn deep_type(depth: usize) -> TypeExpr {
    let mut ty = TypeExpr::Named {
        name: "Int".to_string(),
        args: Vec::new(),
        span: span(),
    };
    for _ in 0..depth {
        ty = TypeExpr::Named {
            name: "List".to_string(),
            args: vec![ty],
            span: span(),
        };
    }
    ty
}

fn deep_pattern(depth: usize) -> Pattern {
    let mut pattern = Pattern::Wild(span());
    for _ in 0..depth {
        pattern = Pattern::Variant {
            path: vec!["T".to_string(), "V".to_string()],
            args: vec![pattern],
            span: span(),
        };
    }
    pattern
}

fn program_with_body(body_expr: Expr) -> Program {
    Program {
        items: vec![Item::Fn(FnDecl {
            name: "main".to_string(),
            name_span: span(),
            params: Vec::new(),
            ret: None,
            effects: None,
            effect_spans: Vec::new(),
            requires: Vec::new(),
            ensures: Vec::new(),
            body: Block {
                stmts: vec![Stmt::Expr(body_expr)],
                tail: None,
                span: span(),
            },
            span: span(),
        })],
        comments: Vec::new(),
    }
}

#[test]
fn checker_rejects_deep_expr_ast() {
    let program = program_with_body(deep_expr(5_000));
    let output = check(&program);
    assert!(
        output
            .diagnostics
            .iter()
            .any(|d| d.code == magilingua::diag::E0208),
        "expected E0208, got {:?}",
        output.diagnostics
    );
}

#[test]
fn checker_rejects_deep_type_ast() {
    let program = Program {
        items: vec![Item::Fn(FnDecl {
            name: "f".to_string(),
            name_span: span(),
            params: vec![Param {
                name: "x".to_string(),
                name_span: span(),
                ty: deep_type(5_000),
                span: span(),
            }],
            ret: None,
            effects: None,
            effect_spans: Vec::new(),
            requires: Vec::new(),
            ensures: Vec::new(),
            body: Block {
                stmts: Vec::new(),
                tail: None,
                span: span(),
            },
            span: span(),
        })],
        comments: Vec::new(),
    };
    let output = check(&program);
    assert!(
        output
            .diagnostics
            .iter()
            .any(|d| d.code == magilingua::diag::E0208),
        "expected E0208 for deep type, got {:?}",
        output.diagnostics
    );
}

#[test]
fn checker_rejects_deep_pattern_ast() {
    let arm = MatchArm {
        pattern: deep_pattern(5_000),
        guard: None,
        body: Box::new(Expr::new(ExprKind::Int(1), span())),
        span: span(),
    };
    let expr = Expr::new(
        ExprKind::Match(Box::new(Expr::new(ExprKind::Int(1), span())), vec![arm]),
        span(),
    );
    let program = program_with_body(expr);
    let output = check(&program);
    assert!(
        output
            .diagnostics
            .iter()
            .any(|d| d.code == magilingua::diag::E0208),
        "expected E0208 for deep pattern, got {:?}",
        output.diagnostics
    );
}

#[test]
fn formatter_marks_deep_ast_instead_of_recursing() {
    let program = program_with_body(deep_expr(5_000));
    assert_eq!(
        format_program(&program),
        "## nesting depth limit exceeded\n"
    );
}

#[test]
fn runtime_traps_deep_ast_with_e0208() {
    let program = program_with_body(deep_expr(5_000));
    let checked = check(&program).checked;
    let result = run_main(&program, &checked, Policy::default());
    let trap = result.trap.expect("deep AST must trap at runtime entry");
    assert_eq!(trap.code, magilingua::diag::E0208);
}

#[test]
fn interp_composition_trips_parse_depth_gate() {
    // Regression: interpolation sub-parsers reset the parser's own
    // depth/chain counters, so compositions (outer 512-op Str chain
    // whose leftmost operand interpolates an inner 512-op Int chain
    // over a 99-deep postfix) were parser-legal at tree depth ~1127.
    // The exact post-parse depth gate now rejects them in parse()
    // itself — before checking — with the shared E0208 bound.
    let deep_ty = format!("{}Int{}", "List<".repeat(99), ">".repeat(99));
    let postfix = format!("x{}", "[0]".repeat(99));
    let inner = format!("{}{}", postfix, " + 1".repeat(512));
    let outer = format!("f\"{{{inner}}}\"{}", " + \"a\"".repeat(512));
    let source = format!("fn f(x: {deep_ty}) -> Str {{ {outer} }}\nfn main() {{}}\n");
    let lexed = magilingua::lexer::lex(&source);
    let output = magilingua::parser::parse(lexed.tokens, lexed.comments);
    assert!(
        output.program.is_none(),
        "over-deep composition must be rejected at parse gate"
    );
    assert!(
        output
            .diagnostics
            .iter()
            .any(|d| d.code == magilingua::diag::E0208
                && d.message.contains("program nested too deeply")),
        "expected parse-gate E0208, got {:?}",
        output.diagnostics
    );
}

#[test]
fn sibling_interpolations_do_not_accumulate() {
    // Two moderate interpolations as siblings are legal and must
    // load cleanly: per-sub-parser counters are not tree depth, and
    // sibling consumption must not leak into each other.
    let inner = format!("1{}", " + 1".repeat(300));
    let source = format!("fn main() {{ print(f\"{{{inner}}}\" + f\"{{{inner}}}\") }}\n");
    let loaded = magilingua::load("sibling-interp", &source);
    assert!(
        loaded.ready().is_some(),
        "sibling interpolations must load, got diagnostics: {:?}",
        loaded.diagnostics()
    );
}

#[test]
fn interp_subparser_errors_reach_the_caller() {
    // Regression: errors inside an interpolation sub-parse were
    // swallowed (program silently truncated, no diagnostics) when
    // the sub-parse failed. An over-long inner chain must surface
    // its chain-limit diagnostic through load().
    let inner = format!("1{}", " + 1".repeat(513));
    let source = format!("fn main() {{ print(f\"{{{inner}}}\") }}\n");
    let loaded = magilingua::load("interp-err", &source);
    assert!(
        loaded
            .diagnostics()
            .iter()
            .any(|d| d.code == magilingua::diag::E0208 && d.message.contains("chain too long")),
        "inner chain error must surface, got: {:?}",
        loaded.diagnostics()
    );
    assert!(
        loaded.ready().is_none(),
        "failed parse must not yield a truncated ready program"
    );
}

#[test]
fn parser_legal_deep_program_passes_validation() {
    // Worst-case parser-legal shape: deeply nested ifs (each level
    // costs parser guards) with a long operator chain at the bottom.
    // The AST guard must not reject what the parser accepted.
    let chain = vec!["1"; 300].join(" + ");
    let mut source = String::from("fn main() {\n");
    for _ in 0..25 {
        source.push_str(" if true {\n");
    }
    source.push_str(&format!("  print(str({chain}))\n"));
    for _ in 0..25 {
        source.push_str(" }\n");
    }
    source.push('}');
    let loaded = magilingua::load("deep-legal", &source);
    assert!(
        !loaded
            .diagnostics()
            .iter()
            .any(|d| d.code == magilingua::diag::E0208),
        "parser-legal program must not trip the AST guard: {:?}",
        loaded.diagnostics()
    );
    assert!(loaded.ready().is_some(), "program should load cleanly");
}
