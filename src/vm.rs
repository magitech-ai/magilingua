//! Bytecode VM: a compiler from the checked AST to a flat
//! instruction stream, executed with explicit frames and a value
//! stack (no Rust recursion for Magilingua calls or loops).
//!
//! The VM runs behind exactly the same checker and [`Policy`] as
//! the tree-walking interpreter, which remains the differential
//! oracle: builtin execution is shared (`execute_builtin`),
//! allocation charges mirror the tree walker's sites, trap
//! codes/messages/spans are constructed identically, and the
//! depth validation entry gate is shared. The one documented
//! divergence classes are step-budget trap *points* (VM ticks
//! per instruction, tree walker per expression/statement
//! evaluation, so E0701 can fire at different but equivalent
//! program points under tight budgets) and very deep recursion
//! under a raised `--max-depth` (VM frames are heap-allocated
//! and complete where the tree walker's Rust recursion may
//! overflow the host stack).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use crate::ast::*;
use crate::builtins::Builtin;
use crate::diag::{E0208, E0308, E0501, E0502, E0603, E0604, E0606, E0609, E0702};
use crate::runtime::{
    BuiltinHost, Control, Policy, RunResult, Trap, Value, builtin_type_trap, charge_bytes,
    charged_size, check_effect, closure_charge, control_into_trap, execute_builtin,
    teardown_owned_values, tick_step, values_equal,
};
use crate::span::Span;
use crate::types::{Checked, Effect, Type};

// ------------------------------------------------------------------ bytecode

#[derive(Clone)]
enum InterpPart {
    Text(Rc<String>),
    Value,
}

#[derive(Clone)]
enum Op {
    ConstInt(i64),
    ConstFloat(f64),
    ConstBool(bool),
    ConstStr(Rc<String>),
    ConstNil,
    ConstNone,
    LoadLocal(usize),
    StoreLocal(usize),
    LoadGlobal(Rc<str>),
    StoreGlobal(Rc<str>),
    BuildList(usize),
    BuildMap(usize),
    Index {
        base: Span,
        index: Span,
    },
    Field(Rc<str>),
    StoreIndex {
        base: Span,
        index: Span,
    },
    /// Peek-charge + validate the stack-top map key (mirrors the
    /// tree walker's per-entry key charge before value eval).
    ChargeKeyTop,
    /// Peek-assert Int for lazy-range bounds (builtin trap shape).
    RequireInt,
    /// Pop the for-iterable, push a snapshot clone of its items
    /// (tree walker clones the list once per loop).
    SnapshotForIter,
    /// Pop a list, push its length (no charge; internal loop use).
    ListLen,
    /// Push a string literal without charging (pattern literals
    /// are not evaluated expressions in the tree walker).
    PushStrLit(Rc<String>),
    /// Record current stack height into a slot (match cleanup).
    MarkStack(usize),
    /// Truncate stack to the height recorded in a slot.
    TruncateToSlot(usize),
    /// Effect gate before builtin argument evaluation.
    GateEffect(Effect),
    Dup,
    Pop,
    Jump(usize),
    JumpIfFalse(usize),
    Binary(BinOp),
    Unary(UnOp),
    CallBuiltin(Builtin, Vec<Span>),
    CallFunction(usize, usize, usize),
    /// Build a closure value from the captured locals
    /// (slots in the current frame, parallel to the lambda's
    /// capture names).
    MakeClosure {
        lambda: usize,
        slots: Vec<usize>,
    },
    /// Call the closure value below `argc` arguments
    /// (escape target third, like `CallFunction`).
    CallClosure(usize, usize),
    BuildEnum {
        namespace: Rc<str>,
        variant: Rc<str>,
        argc: usize,
    },
    /// Unit-variant path value (`Shape.Dot`): tree eval_path
    /// constructs it uncharged (only the call form charges).
    BuildEnumUnit {
        namespace: Rc<str>,
        variant: Rc<str>,
    },
    BuildCtor(BuiltinCtor),
    BuildRecord(Vec<Rc<str>>),
    InterpBuild(Vec<InterpPart>),
    TryJump(usize),
    /// Tag test for builtin-ctor patterns: matches Option/Result
    /// tags AND enum variants with this name (tree matcher checks
    /// the value shape first, so `E.Some(x)` matches enums too).
    TagTestOrVariant {
        ctor: BuiltinCtor,
        variant: Rc<str>,
    },
    /// Variant-name test (any namespace), mirroring the tree
    /// walker's pattern matcher which compares variant only.
    VariantTag(Rc<str>),
    PayloadAt(usize),
    UnwrapEither,
    AssertTrue {
        code: &'static str,
        message: Rc<String>,
    },
    TrapNow {
        code: &'static str,
        message: Rc<String>,
    },
    /// Lazy-range loop head: if locals[cur] < locals[high], bind
    /// locals[var] = locals[cur] and fall through; else jump to
    /// target (exit). One dispatch per iteration.
    RangeNext {
        cur: usize,
        high: usize,
        var: usize,
        target: usize,
    },
    ReturnVal,
    /// Exit this frame with an escaped value (`?`/`return` from
    /// contracts): caller resumes at its ensures entry (the
    /// CallFunction escape target), mirroring Control::Return.
    ReturnEscape,
}

#[derive(Clone)]
struct Instr {
    op: Op,
    span: Span,
}

struct CompiledFn {
    instrs: Vec<Instr>,
    nslots: usize,
}

struct CompiledProgram {
    fns: Vec<CompiledFn>,
    fn_index: BTreeMap<String, usize>,
    boot: usize,
    tests: BTreeMap<String, usize>,
    lambdas: Vec<CompiledLambdaEntry>,
}

/// A compiled lambda before assembly (`fn_idx` assigned in
/// `compile_program` once all named/boot/test bodies exist).
struct CompiledLambda {
    decl: Rc<LambdaDecl>,
    captures: Vec<String>,
    compiled: CompiledFn,
}

/// A lambda in the assembled program: its declaration,
/// capture names in slot order, and body entry in `fns`.
struct CompiledLambdaEntry {
    decl: Rc<LambdaDecl>,
    captures: Vec<String>,
    fn_idx: usize,
}

// ------------------------------------------------------------------ compiler

struct LoopCtx {
    break_jumps: Vec<usize>,
    continue_jumps: Vec<usize>,
    continue_target: Option<usize>,
}

struct FnCompiler<'a> {
    checked: &'a Checked,
    fn_index: &'a BTreeMap<String, usize>,
    lambdas: &'a std::cell::RefCell<Vec<CompiledLambda>>,
    instrs: Vec<Instr>,
    scopes: Vec<BTreeMap<String, usize>>,
    next_slot: usize,
    result_slot: usize,
    loops: Vec<LoopCtx>,
    return_jumps: Vec<usize>,
    try_jumps: Vec<usize>,
    /// CallFunction instruction indices awaiting escape-target
    /// patching (to this function's ensures entry, or the boot
    /// per-global trap).
    call_sites: Vec<usize>,
}

type CompileResult<T> = Result<T, String>;

/// Names a lambda body references but does not bind —
/// capture candidates (the caller filters to names visible
/// in the enclosing compiler scopes). Scope-aware like the
/// loader's namespace rewrite: params bind, `let` binds
/// after its initializer, `for` variables and match binders
/// bind in their bodies, nested lambdas contribute their
/// own free names.
fn lambda_free_vars(decl: &LambdaDecl) -> std::collections::BTreeSet<String> {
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

impl<'a> FnCompiler<'a> {
    fn new(
        checked: &'a Checked,
        fn_index: &'a BTreeMap<String, usize>,
        lambdas: &'a std::cell::RefCell<Vec<CompiledLambda>>,
    ) -> Self {
        FnCompiler {
            checked,
            fn_index,
            lambdas,
            instrs: Vec::new(),
            scopes: vec![BTreeMap::new()],
            next_slot: 0,
            result_slot: 0,
            loops: Vec::new(),
            return_jumps: Vec::new(),
            try_jumps: Vec::new(),
            call_sites: Vec::new(),
        }
    }

    fn emit(&mut self, op: Op, span: Span) -> usize {
        self.instrs.push(Instr { op, span });
        self.instrs.len() - 1
    }

    fn patch(&mut self, at: usize, target: usize) {
        match &mut self.instrs[at].op {
            Op::Jump(t) | Op::JumpIfFalse(t) | Op::TryJump(t) => *t = target,
            Op::RangeNext { target: t, .. } => *t = target,
            Op::CallFunction(_, _, t) | Op::CallClosure(_, t) => *t = target,
            _ => unreachable!("patch target is not a jump"),
        }
    }

    fn pc(&self) -> usize {
        self.instrs.len()
    }

    fn alloc_slot(&mut self) -> usize {
        let slot = self.next_slot;
        self.next_slot += 1;
        slot
    }

    fn bind(&mut self, name: &str) -> usize {
        let slot = self.alloc_slot();
        self.scopes
            .last_mut()
            .expect("scope stack non-empty")
            .insert(name.to_string(), slot);
        slot
    }

    fn lookup(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    fn push_scope(&mut self) {
        self.scopes.push(BTreeMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    // ------------------------------------------------------------ statements

    fn compile_block_value(&mut self, block: &Block) -> CompileResult<()> {
        self.push_scope();
        for stmt in &block.stmts {
            self.compile_stmt(stmt)?;
        }
        match &block.tail {
            Some(expr) => self.compile_expr(expr)?,
            None => {
                self.emit(Op::ConstNil, block.span);
            }
        }
        self.pop_scope();
        Ok(())
    }

    fn compile_block_discard(&mut self, block: &Block) -> CompileResult<()> {
        self.compile_block_value(block)?;
        self.emit(Op::Pop, block.span);
        Ok(())
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> CompileResult<()> {
        match stmt {
            Stmt::Let {
                name, value, span, ..
            } => {
                self.compile_expr(value)?;
                let slot = self.bind(name);
                self.emit(Op::StoreLocal(slot), *span);
                Ok(())
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                // Tree order: value first, then the place. A name
                // with no local slot traps E0612 at runtime (the
                // tree walker's assign() sees locals only), so
                // compile it as a trap op, not a compile error.
                self.compile_expr(value)?;
                match &target.kind {
                    ExprKind::Path(path) if matches!(classify_path(path), PathClass::Single(_)) => {
                        let slot_name = &path[0];
                        if let Some(slot) = self.lookup(slot_name) {
                            self.emit(Op::StoreLocal(slot), *span);
                        } else {
                            self.emit(
                                Op::TrapNow {
                                    code: crate::diag::E0612,
                                    message: Rc::from(format!(
                                        "cannot assign to unknown name `{slot_name}`"
                                    )),
                                },
                                target.span,
                            );
                        }
                        Ok(())
                    }
                    ExprKind::Index(base, index) => {
                        self.compile_expr(base)?;
                        self.compile_expr(index)?;
                        self.emit(
                            Op::StoreIndex {
                                base: base.span,
                                index: index.span,
                            },
                            target.span,
                        );
                        Ok(())
                    }
                    _ => {
                        self.emit(
                            Op::TrapNow {
                                code: crate::diag::E0606,
                                message: Rc::new(
                                    "invalid assignment target at runtime".to_string(),
                                ),
                            },
                            target.span,
                        );
                        Ok(())
                    }
                }
            }
            Stmt::Expr(expr) => {
                self.compile_expr(expr)?;
                self.emit(Op::Pop, expr.span);
                Ok(())
            }
            Stmt::Return { value, span } => {
                match value {
                    Some(expr) => self.compile_expr(expr)?,
                    None => {
                        self.emit(Op::ConstNil, *span);
                    }
                }
                let jump = self.emit(Op::Jump(usize::MAX), *span);
                self.return_jumps.push(jump);
                Ok(())
            }
            Stmt::While { cond, body, span } => {
                // Mark the entry stack height: break/continue from
                // nested expressions may leave pending operands;
                // loop exits truncate back to it (tree: operands
                // simply never existed).
                let mark_slot = self.alloc_slot();
                self.emit(Op::MarkStack(mark_slot), *span);
                let start = self.pc();
                self.compile_expr(cond)?;
                let exit_jump = self.emit(Op::JumpIfFalse(usize::MAX), *span);
                self.loops.push(LoopCtx {
                    break_jumps: Vec::new(),
                    continue_jumps: Vec::new(),
                    continue_target: None,
                });
                self.compile_block_discard(body)?;
                let ctx = self.loops.pop().expect("loop ctx");
                let continue_pc = self.pc();
                self.emit(Op::TruncateToSlot(mark_slot), *span);
                for jump in &ctx.continue_jumps {
                    self.patch(*jump, continue_pc);
                }
                self.emit(Op::Jump(start), *span);
                let end = self.pc();
                self.emit(Op::TruncateToSlot(mark_slot), *span);
                self.patch(exit_jump, end);
                for jump in ctx.break_jumps {
                    self.patch(jump, end);
                }
                Ok(())
            }
            Stmt::For {
                name,
                iter,
                body,
                span,
                ..
            } => {
                if let Some((low_slot, high_slot, cur_slot)) = self.try_lazy_range_slots(iter)? {
                    let _ = (low_slot, high_slot);
                    let var_slot = self.alloc_slot();
                    let mark_slot = self.alloc_slot();
                    self.emit(Op::MarkStack(mark_slot), iter.span);
                    let loop_start = self.pc();
                    let exit_jump = self.emit(
                        Op::RangeNext {
                            cur: cur_slot,
                            high: high_slot,
                            var: var_slot,
                            target: usize::MAX,
                        },
                        iter.span,
                    );
                    self.push_scope();
                    self.scopes
                        .last_mut()
                        .expect("scope")
                        .insert(name.clone(), var_slot);
                    self.loops.push(LoopCtx {
                        break_jumps: Vec::new(),
                        continue_jumps: Vec::new(),
                        continue_target: None,
                    });
                    self.compile_block_discard(body)?;
                    let ctx = self.loops.pop().expect("loop ctx");
                    self.pop_scope();
                    let increment_pc = self.pc();
                    self.emit(Op::TruncateToSlot(mark_slot), iter.span);
                    for jump in &ctx.continue_jumps {
                        self.patch(*jump, increment_pc);
                    }
                    self.emit(Op::LoadLocal(cur_slot), iter.span);
                    self.emit(Op::ConstInt(1), iter.span);
                    self.emit(Op::Binary(BinOp::Add), iter.span);
                    self.emit(Op::StoreLocal(cur_slot), iter.span);
                    self.emit(Op::Jump(loop_start), *span);
                    let end = self.pc();
                    self.emit(Op::TruncateToSlot(mark_slot), *span);
                    self.patch(exit_jump, end);
                    for jump in ctx.break_jumps {
                        self.patch(jump, end);
                    }
                    return Ok(());
                }
                // Materialized path (snapshot semantics mirror
                // the tree walker's one-time items clone).
                let iter_slot = self.alloc_slot();
                let len_slot = self.alloc_slot();
                let idx_slot = self.alloc_slot();
                let mark_slot = self.alloc_slot();
                self.emit(Op::MarkStack(mark_slot), iter.span);
                self.compile_expr(iter)?;
                self.emit(Op::SnapshotForIter, iter.span);
                self.emit(Op::StoreLocal(iter_slot), iter.span);
                self.emit(Op::LoadLocal(iter_slot), iter.span);
                self.emit(Op::ListLen, iter.span);
                self.emit(Op::StoreLocal(len_slot), iter.span);
                self.emit(Op::ConstInt(0), iter.span);
                self.emit(Op::StoreLocal(idx_slot), iter.span);
                let loop_start = self.pc();
                self.emit(Op::LoadLocal(idx_slot), iter.span);
                self.emit(Op::LoadLocal(len_slot), iter.span);
                self.emit(Op::Binary(BinOp::Lt), iter.span);
                let exit_jump = self.emit(Op::JumpIfFalse(usize::MAX), *span);
                self.push_scope();
                let var_slot = self.alloc_slot();
                self.scopes
                    .last_mut()
                    .expect("scope")
                    .insert(name.clone(), var_slot);
                self.emit(Op::LoadLocal(iter_slot), iter.span);
                self.emit(Op::LoadLocal(idx_slot), iter.span);
                self.emit(
                    Op::Index {
                        base: iter.span,
                        index: iter.span,
                    },
                    iter.span,
                );
                self.emit(Op::StoreLocal(var_slot), iter.span);
                self.loops.push(LoopCtx {
                    break_jumps: Vec::new(),
                    continue_jumps: Vec::new(),
                    continue_target: None,
                });
                self.compile_block_discard(body)?;
                let ctx = self.loops.pop().expect("loop ctx");
                self.pop_scope();
                let increment_pc = self.pc();
                self.emit(Op::TruncateToSlot(mark_slot), iter.span);
                for jump in &ctx.continue_jumps {
                    self.patch(*jump, increment_pc);
                }
                self.emit(Op::LoadLocal(idx_slot), iter.span);
                self.emit(Op::ConstInt(1), iter.span);
                self.emit(Op::Binary(BinOp::Add), iter.span);
                self.emit(Op::StoreLocal(idx_slot), iter.span);
                self.emit(Op::Jump(loop_start), *span);
                let end = self.pc();
                self.emit(Op::TruncateToSlot(mark_slot), *span);
                self.patch(exit_jump, end);
                for jump in ctx.break_jumps {
                    self.patch(jump, end);
                }
                Ok(())
            }
            Stmt::Break(span) => {
                if self.loops.is_empty() {
                    return Err("`break` outside a loop".to_string());
                }
                let jump = self.emit(Op::Jump(usize::MAX), *span);
                self.loops
                    .last_mut()
                    .expect("loop ctx checked above")
                    .break_jumps
                    .push(jump);
                Ok(())
            }
            Stmt::Continue(span) => {
                if self.loops.is_empty() {
                    return Err("`continue` outside a loop".to_string());
                }
                let target = self
                    .loops
                    .last()
                    .expect("loop ctx checked above")
                    .continue_target;
                match target {
                    Some(target) => {
                        self.emit(Op::Jump(target), *span);
                    }
                    None => {
                        let jump = self.emit(Op::Jump(usize::MAX), *span);
                        self.loops
                            .last_mut()
                            .expect("loop ctx checked above")
                            .continue_jumps
                            .push(jump);
                    }
                }
                Ok(())
            }
        }
    }

    /// If `iter` is a positional `range(low, high)` call, compile its
    /// bounds into temp slots and return (low, high, current) slots
    /// initialized for lazy iteration; otherwise None (materialized
    /// path). Bounds compile exactly once, mirroring the runtime's
    /// lazy recognition.
    fn try_lazy_range_slots(
        &mut self,
        iter: &Expr,
    ) -> CompileResult<Option<(usize, usize, usize)>> {
        let ExprKind::Call(callee, args) = &iter.kind else {
            return Ok(None);
        };
        let ExprKind::Path(path) = &callee.kind else {
            return Ok(None);
        };
        if path.len() != 1
            || Builtin::lookup(&path[0]) != Some(Builtin::Range)
            || args.len() != 2
            || args.iter().any(|arg| arg.name.is_some())
        {
            return Ok(None);
        }
        let low_slot = self.alloc_slot();
        let high_slot = self.alloc_slot();
        let cur_slot = self.alloc_slot();
        self.compile_expr(&args[0].value)?;
        self.emit(Op::RequireInt, iter.span);
        self.emit(Op::StoreLocal(low_slot), iter.span);
        self.compile_expr(&args[1].value)?;
        self.emit(Op::RequireInt, iter.span);
        self.emit(Op::StoreLocal(high_slot), iter.span);
        self.emit(Op::LoadLocal(low_slot), iter.span);
        self.emit(Op::StoreLocal(cur_slot), iter.span);
        Ok(Some((low_slot, high_slot, cur_slot)))
    }

    // ------------------------------------------------------------ expressions

    fn compile_expr(&mut self, expr: &Expr) -> CompileResult<()> {
        match &expr.kind {
            ExprKind::Int(v) => {
                self.emit(Op::ConstInt(*v), expr.span);
            }
            ExprKind::Float(v) => {
                self.emit(Op::ConstFloat(*v), expr.span);
            }
            ExprKind::Bool(v) => {
                self.emit(Op::ConstBool(*v), expr.span);
            }
            ExprKind::Str(v) => {
                self.emit(Op::ConstStr(Rc::new(v.clone())), expr.span);
            }
            ExprKind::Nil => {
                self.emit(Op::ConstNil, expr.span);
            }
            ExprKind::Interp(parts) => {
                let mut template = Vec::new();
                for part in parts {
                    match part {
                        StrPart::Text(text) => {
                            template.push(InterpPart::Text(Rc::new(text.clone())))
                        }
                        StrPart::Expr(inner) => {
                            self.compile_expr(inner)?;
                            template.push(InterpPart::Value);
                        }
                    }
                }
                self.emit(Op::InterpBuild(template), expr.span);
            }
            ExprKind::Path(path) => self.compile_path_value(path, expr.span)?,
            ExprKind::List(items) => {
                for item in items {
                    self.compile_expr(item)?;
                }
                self.emit(Op::BuildList(items.len()), expr.span);
            }
            ExprKind::MapLit(entries) => {
                for (key, value) in entries {
                    self.compile_expr(key)?;
                    self.emit(Op::ChargeKeyTop, key.span);
                    self.compile_expr(value)?;
                }
                self.emit(Op::BuildMap(entries.len()), expr.span);
            }
            ExprKind::Field(base, field, field_span) => {
                self.compile_expr(base)?;
                self.emit(Op::Field(Rc::from(field.as_str())), *field_span);
            }
            ExprKind::Index(base, index) => {
                self.compile_expr(base)?;
                self.compile_expr(index)?;
                self.emit(
                    Op::Index {
                        base: base.span,
                        index: index.span,
                    },
                    expr.span,
                );
            }
            ExprKind::Call(callee, args) => self.compile_call(callee, args, expr.span)?,
            ExprKind::Unary(op, operand) => {
                self.compile_expr(operand)?;
                self.emit(Op::Unary(*op), expr.span);
            }
            ExprKind::Binary(BinOp::And, lhs, rhs) => {
                self.compile_expr(lhs)?;
                self.emit(Op::Dup, expr.span);
                let false_jump = self.emit(Op::JumpIfFalse(usize::MAX), expr.span);
                self.emit(Op::Pop, expr.span);
                self.compile_expr(rhs)?;
                let end_jump = self.emit(Op::Jump(usize::MAX), expr.span);
                let false_start = self.pc();
                self.patch(false_jump, false_start);
                self.emit(Op::Pop, expr.span);
                self.emit(Op::ConstBool(false), expr.span);
                let end = self.pc();
                self.patch(end_jump, end);
            }
            ExprKind::Binary(BinOp::Or, lhs, rhs) => {
                self.compile_expr(lhs)?;
                self.emit(Op::Dup, expr.span);
                // JumpIfFalse jumps when false; for Or we need the
                // inverse: reuse JumpIfFalse to a rhs trampoline is
                // awkward, so compile as: Dup, JumpIfFalse(α), Jump(end),
                // α: Pop, rhs, end:.
                let rhs_jump = self.emit(Op::JumpIfFalse(usize::MAX), expr.span);
                let end_jump = self.emit(Op::Jump(usize::MAX), expr.span);
                let rhs_start = self.pc();
                self.patch(rhs_jump, rhs_start);
                self.emit(Op::Pop, expr.span);
                self.compile_expr(rhs)?;
                let end = self.pc();
                self.patch(end_jump, end);
            }
            ExprKind::Binary(op, lhs, rhs) => {
                self.compile_expr(lhs)?;
                self.compile_expr(rhs)?;
                self.emit(Op::Binary(*op), expr.span);
            }
            ExprKind::If(cond, then_block, else_block) => {
                self.compile_expr(cond)?;
                let else_jump = self.emit(Op::JumpIfFalse(usize::MAX), expr.span);
                self.compile_block_value(then_block)?;
                let end_jump = self.emit(Op::Jump(usize::MAX), expr.span);
                let else_start = self.pc();
                self.patch(else_jump, else_start);
                match else_block {
                    Some(block) => self.compile_block_value(block)?,
                    None => {
                        self.emit(Op::ConstNil, expr.span);
                    }
                }
                let end = self.pc();
                self.patch(end_jump, end);
            }
            ExprKind::Match(scrutinee, arms) => self.compile_match(scrutinee, arms, expr.span)?,
            ExprKind::Lambda(decl) => self.compile_lambda(decl)?,
            ExprKind::Block(block) => self.compile_block_value(block)?,
            ExprKind::Try(inner) => {
                self.compile_expr(inner)?;
                let jump = self.emit(Op::TryJump(usize::MAX), expr.span);
                self.try_jumps.push(jump);
            }
        }
        Ok(())
    }

    fn compile_path_value(&mut self, path: &[String], span: Span) -> CompileResult<()> {
        match classify_path(path) {
            PathClass::Single(name) => {
                if let Some(slot) = self.lookup(name) {
                    self.emit(Op::LoadLocal(slot), span);
                    return Ok(());
                }
                if self.checked.globals.contains_key(name) {
                    self.emit(Op::LoadGlobal(Rc::from(name)), span);
                    return Ok(());
                }
                if BuiltinCtor::from_single(name) == Some(BuiltinCtor::None) {
                    self.emit(Op::ConstNone, span);
                    return Ok(());
                }
                Err(format!("unknown name `{name}` at runtime"))
            }
            PathClass::Pair(namespace, member) => {
                if let Some(slot) = self.lookup(namespace) {
                    self.emit(Op::LoadLocal(slot), span);
                    self.emit(Op::Field(Rc::from(member)), span);
                    return Ok(());
                }
                if self.checked.globals.contains_key(namespace) {
                    self.emit(Op::LoadGlobal(Rc::from(namespace)), span);
                    self.emit(Op::Field(Rc::from(member)), span);
                    return Ok(());
                }
                if BuiltinCtor::from_qualified(namespace, member) == Some(BuiltinCtor::None) {
                    self.emit(Op::ConstNone, span);
                    return Ok(());
                }
                if self.checked.enums.contains_key(namespace) {
                    self.emit(
                        Op::BuildEnumUnit {
                            namespace: Rc::from(namespace),
                            variant: Rc::from(member),
                        },
                        span,
                    );
                    return Ok(());
                }
                Err(format!("unknown path `{}` at runtime", path.join(".")))
            }
            PathClass::Chain(segments) => {
                let root = &segments[0];
                if let Some(slot) = self.lookup(root) {
                    self.emit(Op::LoadLocal(slot), span);
                } else if self.checked.globals.contains_key(root) {
                    self.emit(Op::LoadGlobal(Rc::from(root.as_str())), span);
                } else {
                    return Err(format!("unknown path `{}` at runtime", path.join(".")));
                }
                for field in &segments[1..] {
                    self.emit(Op::Field(Rc::from(field.as_str())), span);
                }
                Ok(())
            }
        }
    }

    /// Compile a lambda literal: register its body as a new
    /// compiled function (capture slots first, then params,
    /// then the result slot — mirroring `compile_function`
    /// minus contracts, with `return`/`?` escapes landing on
    /// a `ReturnEscape` trampoline) and emit `MakeClosure`
    /// over the resolved enclosing slots.
    fn compile_lambda(&mut self, decl: &LambdaDecl) -> CompileResult<()> {
        let free = lambda_free_vars(decl);
        let mut captures: Vec<String> = Vec::new();
        let mut slots: Vec<usize> = Vec::new();
        for name in &free {
            if let Some(slot) = self.lookup(name) {
                captures.push(name.clone());
                slots.push(slot);
            }
        }
        let mut inner = FnCompiler::new(self.checked, self.fn_index, self.lambdas);
        for name in &captures {
            inner.bind(name);
        }
        for param in &decl.params {
            inner.bind(&param.name);
        }
        inner.result_slot = inner.next_slot;
        inner.next_slot += 1;
        inner.compile_block_value(&decl.body)?;
        // Body escapes (`return`, `?`, callee escapes) land
        // on this lambda's own result landing — the value
        // becomes the lambda's return value and the caller
        // continues, mirroring the tree walker's fn-boundary
        // consumption and named functions' ensure landing.
        // (Lambdas have no contracts, so no ReturnEscape
        // trampoline is reachable in a lambda frame.)
        let landing_pc = inner.pc();
        for jump in std::mem::take(&mut inner.return_jumps) {
            inner.patch(jump, landing_pc);
        }
        for jump in std::mem::take(&mut inner.try_jumps) {
            inner.patch(jump, landing_pc);
        }
        for site in std::mem::take(&mut inner.call_sites) {
            inner.patch(site, landing_pc);
        }
        inner.emit(Op::StoreLocal(inner.result_slot), decl.body.span);
        inner.emit(Op::LoadLocal(inner.result_slot), decl.body.span);
        inner.emit(Op::ReturnVal, decl.body.span);
        let idx = {
            let mut registry = self.lambdas.borrow_mut();
            let idx = registry.len();
            registry.push(CompiledLambda {
                decl: Rc::new(decl.clone()),
                captures,
                compiled: CompiledFn {
                    instrs: inner.instrs,
                    nslots: inner.next_slot,
                },
            });
            idx
        };
        self.emit(Op::MakeClosure { lambda: idx, slots }, decl.span);
        Ok(())
    }

    fn compile_call(&mut self, callee: &Expr, args: &[Arg], span: Span) -> CompileResult<()> {
        let ExprKind::Path(path) = &callee.kind else {
            // Closure call through a non-path callee (the
            // checker admits only `fn`-typed callees here).
            self.compile_expr(callee)?;
            for arg in args {
                self.compile_expr(&arg.value)?;
            }
            let site = self.emit(Op::CallClosure(args.len(), usize::MAX), span);
            self.call_sites.push(site);
            return Ok(());
        };
        match classify_path(path) {
            PathClass::Single(name) => {
                if let Some(builtin) = Builtin::lookup(name) {
                    // Effect gate before evaluating arguments (the
                    // tree wrapper gates first; execute_builtin
                    // re-checks through the host).
                    if let Some(effect) = builtin.effect() {
                        self.emit(Op::GateEffect(effect), span);
                    }
                    let mut arg_spans = Vec::with_capacity(args.len());
                    for arg in args {
                        self.compile_expr(&arg.value)?;
                        arg_spans.push(arg.value.span);
                    }
                    self.emit(Op::CallBuiltin(builtin, arg_spans), span);
                    return Ok(());
                }
                if let Some(idx) = self.fn_index.get(name).copied() {
                    for arg in args {
                        self.compile_expr(&arg.value)?;
                    }
                    let site = self.emit(Op::CallFunction(idx, args.len(), usize::MAX), span);
                    self.call_sites.push(site);
                    return Ok(());
                }
                if let Some(Type::Record(_)) = self.checked.aliases.get(name) {
                    let mut fields = Vec::with_capacity(args.len());
                    for arg in args {
                        let Some(field) = &arg.name else {
                            return Err("record constructor requires named arguments".to_string());
                        };
                        self.compile_expr(&arg.value)?;
                        fields.push(Rc::from(field.as_str()));
                    }
                    self.emit(Op::BuildRecord(fields), span);
                    return Ok(());
                }
                if let Some(ctor @ (BuiltinCtor::Some | BuiltinCtor::Ok | BuiltinCtor::Err)) =
                    BuiltinCtor::from_single(name)
                {
                    if args.len() != 1 {
                        return Err("constructor requires an argument".to_string());
                    }
                    self.compile_expr(&args[0].value)?;
                    self.emit(Op::BuildCtor(ctor), span);
                    return Ok(());
                }
                if self.lookup(name).is_some() || self.checked.globals.contains_key(name) {
                    // Closure variable call (checker admits
                    // only `fn`-typed callees here).
                    self.compile_expr(callee)?;
                    for arg in args {
                        self.compile_expr(&arg.value)?;
                    }
                    let site = self.emit(Op::CallClosure(args.len(), usize::MAX), span);
                    self.call_sites.push(site);
                    return Ok(());
                }
                Err(format!("unknown function `{name}` at runtime"))
            }
            PathClass::Pair(namespace, member) => {
                match BuiltinCtor::from_qualified(namespace, member) {
                    Some(BuiltinCtor::None) => {
                        self.emit(Op::ConstNone, span);
                        return Ok(());
                    }
                    Some(ctor) => {
                        if args.len() != 1 {
                            return Err("constructor requires an argument".to_string());
                        }
                        self.compile_expr(&args[0].value)?;
                        self.emit(Op::BuildCtor(ctor), span);
                        return Ok(());
                    }
                    None => {}
                }
                if self.checked.enums.contains_key(namespace) {
                    for arg in args {
                        self.compile_expr(&arg.value)?;
                    }
                    self.emit(
                        Op::BuildEnum {
                            namespace: Rc::from(namespace),
                            variant: Rc::from(member),
                            argc: args.len(),
                        },
                        span,
                    );
                    return Ok(());
                }
                Err(format!("unknown callable `{}` at runtime", path.join(".")))
            }
            PathClass::Chain(_) => Err(format!("unknown callable `{}` at runtime", path.join("."))),
        }
    }

    fn compile_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        span: Span,
    ) -> CompileResult<()> {
        self.compile_expr(scrutinee)?;
        let scrut_slot = self.alloc_slot();
        self.emit(Op::StoreLocal(scrut_slot), span);
        let mark_slot = self.alloc_slot();
        self.emit(Op::MarkStack(mark_slot), span);
        let mut end_jumps = Vec::new();
        for arm in arms {
            self.push_scope();
            let mut fail_jumps = Vec::new();
            self.emit(Op::LoadLocal(scrut_slot), arm.span);
            self.gen_pattern_test(&arm.pattern, &mut fail_jumps)?;
            if let Some(guard) = &arm.guard {
                self.compile_expr(guard)?;
                let jf = self.emit(Op::JumpIfFalse(usize::MAX), guard.span);
                fail_jumps.push(jf);
            }
            self.compile_expr(&arm.body)?;
            let end_jump = self.emit(Op::Jump(usize::MAX), arm.span);
            end_jumps.push(end_jump);
            // Failed tests may leave residue (the tested copy);
            // truncate back to the match-entry height first.
            let cleanup = self.pc();
            self.emit(Op::TruncateToSlot(mark_slot), arm.span);
            for jump in fail_jumps {
                self.patch(jump, cleanup);
            }
            self.pop_scope();
        }
        self.emit(
            Op::TrapNow {
                code: crate::diag::E0610,
                message: Rc::new(
                    "no match arm matched at runtime (checker should have caught this)".to_string(),
                ),
            },
            span,
        );
        let end = self.pc();
        for jump in end_jumps {
            self.patch(jump, end);
        }
        Ok(())
    }

    /// Emit tests for `pattern` against the value on stack top.
    /// Contract: on success fallthrough the tested value is consumed
    /// (binds store it, literals compare against their copy);
    /// failure jumps patch to the arm's next-arm target.
    fn gen_pattern_test(
        &mut self,
        pattern: &Pattern,
        fail_jumps: &mut Vec<usize>,
    ) -> CompileResult<()> {
        match pattern {
            Pattern::Wild(_) => {
                self.emit(Op::Pop, pattern.span());
            }
            Pattern::Bind(name, _) => {
                let slot = self.bind(name);
                self.emit(Op::StoreLocal(slot), pattern.span());
            }
            Pattern::Int(v, _) => {
                self.emit(Op::Dup, pattern.span());
                self.emit(Op::ConstInt(*v), pattern.span());
                self.emit(Op::Binary(BinOp::Eq), pattern.span());
                let jf = self.emit(Op::JumpIfFalse(usize::MAX), pattern.span());
                fail_jumps.push(jf);
                self.emit(Op::Pop, pattern.span());
            }
            Pattern::Float(v, _) => {
                self.emit(Op::Dup, pattern.span());
                self.emit(Op::ConstFloat(*v), pattern.span());
                self.emit(Op::Binary(BinOp::Eq), pattern.span());
                let jf = self.emit(Op::JumpIfFalse(usize::MAX), pattern.span());
                fail_jumps.push(jf);
                self.emit(Op::Pop, pattern.span());
            }
            Pattern::Str(v, _) => {
                self.emit(Op::Dup, pattern.span());
                self.emit(Op::PushStrLit(Rc::new(v.clone())), pattern.span());
                self.emit(Op::Binary(BinOp::Eq), pattern.span());
                let jf = self.emit(Op::JumpIfFalse(usize::MAX), pattern.span());
                fail_jumps.push(jf);
                self.emit(Op::Pop, pattern.span());
            }
            Pattern::Bool(v, _) => {
                self.emit(Op::Dup, pattern.span());
                self.emit(Op::ConstBool(*v), pattern.span());
                self.emit(Op::Binary(BinOp::Eq), pattern.span());
                let jf = self.emit(Op::JumpIfFalse(usize::MAX), pattern.span());
                fail_jumps.push(jf);
                self.emit(Op::Pop, pattern.span());
            }
            Pattern::Nil(_) => {
                self.emit(Op::Dup, pattern.span());
                self.emit(Op::ConstNil, pattern.span());
                self.emit(Op::Binary(BinOp::Eq), pattern.span());
                let jf = self.emit(Op::JumpIfFalse(usize::MAX), pattern.span());
                fail_jumps.push(jf);
                self.emit(Op::Pop, pattern.span());
            }
            Pattern::Variant { path, args, .. } => {
                self.gen_variant_pattern(path, args, pattern.span(), fail_jumps)?;
            }
        }
        Ok(())
    }

    fn gen_variant_pattern(
        &mut self,
        path: &[String],
        args: &[Pattern],
        span: Span,
        fail_jumps: &mut Vec<usize>,
    ) -> CompileResult<()> {
        let last = path.last().map(String::as_str).unwrap_or("");
        // Builtin-ctor dispatch only when the pattern arity is
        // the builtin's (Some/Ok/Err: 1, None: 0). A ctor-named
        // enum variant with different arity (e.g. `E.Some(a, b)`)
        // falls through to the enum path below, where
        // Option/Result values simply fail the variant tag —
        // mirroring the tree matcher, which dispatches on value
        // shape first.
        if let Some(ctor) = BuiltinCtor::from_single(last) {
            let builtin_arity = matches!(ctor, BuiltinCtor::None) == args.is_empty()
                && (matches!(ctor, BuiltinCtor::None) || args.len() == 1);
            if builtin_arity {
                match ctor {
                    BuiltinCtor::Some | BuiltinCtor::Ok | BuiltinCtor::Err => {
                        self.emit(Op::Dup, span);
                        self.emit(
                            Op::TagTestOrVariant {
                                ctor,
                                variant: Rc::from(last),
                            },
                            span,
                        );
                        let jf = self.emit(Op::JumpIfFalse(usize::MAX), span);
                        fail_jumps.push(jf);
                        self.emit(Op::Pop, span);
                        self.emit(Op::UnwrapEither, span);
                        return self.gen_pattern_test(&args[0], fail_jumps);
                    }
                    BuiltinCtor::None => {
                        self.emit(Op::Dup, span);
                        self.emit(
                            Op::TagTestOrVariant {
                                ctor: BuiltinCtor::None,
                                variant: Rc::from(last),
                            },
                            span,
                        );
                        let jf = self.emit(Op::JumpIfFalse(usize::MAX), span);
                        fail_jumps.push(jf);
                        self.emit(Op::Pop, span);
                        self.emit(Op::Pop, span);
                        return Ok(());
                    }
                }
            }
        }
        // Enum variant: the tree matcher compares the variant name
        // only (namespace-agnostic), so test on the last segment.
        {
            let tmp_slot = self.alloc_slot();
            self.emit(Op::Dup, span);
            self.emit(Op::VariantTag(Rc::from(last)), span);
            let jf = self.emit(Op::JumpIfFalse(usize::MAX), span);
            fail_jumps.push(jf);
            self.emit(Op::Pop, span);
            self.emit(Op::StoreLocal(tmp_slot), span);
            for (index, arg) in args.iter().enumerate() {
                self.emit(Op::LoadLocal(tmp_slot), span);
                self.emit(Op::PayloadAt(index), span);
                self.gen_pattern_test(arg, fail_jumps)?;
            }
        }
        Ok(())
    }
}

fn compile_function(
    decl: &FnDecl,
    checked: &Checked,
    fn_index: &BTreeMap<String, usize>,
    lambdas: &std::cell::RefCell<Vec<CompiledLambda>>,
) -> CompileResult<CompiledFn> {
    let mut compiler = FnCompiler::new(checked, fn_index, lambdas);
    // Params occupy the first slots; result slot follows.
    for param in &decl.params {
        compiler.bind(&param.name);
    }
    compiler.result_slot = compiler.next_slot;
    compiler.next_slot += 1;
    // Requires. A `?`/`return` escape here propagates straight
    // out of the callee (tree: Control::Return leaves
    // call_function_inner immediately; body and ensures do not
    // run), so those jumps land on a dedicated ReturnEscape
    // trampoline reached by jump only.
    for condition in &decl.requires {
        compiler.compile_expr(condition)?;
        compiler.emit(
            Op::AssertTrue {
                code: E0501,
                message: Rc::from(format!("`requires` of `{}` evaluated to false", decl.name)),
            },
            condition.span,
        );
    }
    let requires_return_jumps: Vec<usize> = std::mem::take(&mut compiler.return_jumps);
    let requires_try_jumps: Vec<usize> = std::mem::take(&mut compiler.try_jumps);
    let requires_skip_body = compiler.emit(Op::Jump(usize::MAX), decl.body.span);
    let requires_propagate_pc = compiler.pc();
    compiler.emit(Op::ReturnEscape, decl.body.span);
    let body_start = compiler.pc();
    compiler.patch(requires_skip_body, body_start);
    for jump in requires_return_jumps.into_iter().chain(requires_try_jumps) {
        compiler.patch(jump, requires_propagate_pc);
    }
    let requires_call_sites: Vec<usize> = std::mem::take(&mut compiler.call_sites);
    for site in requires_call_sites {
        compiler.patch(site, requires_propagate_pc);
    }
    // Body (value on stack), then ensures entry.
    compiler.compile_block_value(&decl.body)?;
    let ensure_start = compiler.pc();
    let return_jumps: Vec<usize> = std::mem::take(&mut compiler.return_jumps);
    for jump in return_jumps {
        compiler.patch(jump, ensure_start);
    }
    let try_jumps: Vec<usize> = std::mem::take(&mut compiler.try_jumps);
    for jump in try_jumps {
        compiler.patch(jump, ensure_start);
    }
    let body_call_sites: Vec<usize> = std::mem::take(&mut compiler.call_sites);
    for site in body_call_sites {
        compiler.patch(site, ensure_start);
    }
    compiler.emit(Op::StoreLocal(compiler.result_slot), decl.body.span);
    if !decl.ensures.is_empty() {
        compiler.push_scope();
        compiler
            .scopes
            .last_mut()
            .expect("scope")
            .insert("result".to_string(), compiler.result_slot);
        for condition in &decl.ensures {
            compiler.compile_expr(condition)?;
            compiler.emit(
                Op::AssertTrue {
                    code: E0502,
                    message: Rc::from(format!("`ensures` of `{}` evaluated to false", decl.name)),
                },
                condition.span,
            );
        }
        compiler.pop_scope();
    }
    // `?`/`return` escapes from ensures conditions themselves
    // propagate the escaped value out of the function (remaining
    // ensures skipped), landing on a ReturnEscape trampoline; the
    // fallthrough path jumps over it to the final load.
    let ensures_return_jumps: Vec<usize> = std::mem::take(&mut compiler.return_jumps);
    let ensures_try_jumps: Vec<usize> = std::mem::take(&mut compiler.try_jumps);
    let ensures_skip_propagate = compiler.emit(Op::Jump(usize::MAX), decl.body.span);
    let ensures_propagate_pc = compiler.pc();
    compiler.emit(Op::ReturnEscape, decl.body.span);
    let final_load_pc = compiler.pc();
    compiler.patch(ensures_skip_propagate, final_load_pc);
    for jump in ensures_return_jumps.into_iter().chain(ensures_try_jumps) {
        compiler.patch(jump, ensures_propagate_pc);
    }
    let ensures_call_sites: Vec<usize> = std::mem::take(&mut compiler.call_sites);
    for site in ensures_call_sites {
        compiler.patch(site, ensures_propagate_pc);
    }
    compiler.emit(Op::LoadLocal(compiler.result_slot), decl.body.span);
    compiler.emit(Op::ReturnVal, decl.body.span);
    Ok(CompiledFn {
        instrs: compiler.instrs,
        nslots: compiler.next_slot,
    })
}

fn compile_program(program: &Program, checked: &Checked) -> CompileResult<CompiledProgram> {
    let mut fn_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut fns: Vec<CompiledFn> = Vec::new();
    for item in &program.items {
        if let Item::Fn(decl) = item {
            fn_index.insert(decl.name.clone(), fns.len());
            fns.push(CompiledFn {
                instrs: Vec::new(),
                nslots: 0,
            });
        }
    }
    // Lambda registry shared by every compiler below;
    // bodies append here and are assembled into `fns` last.
    let lambdas: std::cell::RefCell<Vec<CompiledLambda>> = std::cell::RefCell::new(Vec::new());
    // Fill bodies now that every index exists (forward calls).
    let mut fn_iter = fns.iter_mut();
    for item in &program.items {
        if let Item::Fn(decl) = item {
            let slot = fn_iter.next().expect("fn placeholder");
            *slot = compile_function(decl, checked, &fn_index, &lambdas)?;
        }
    }
    // Boot chunk: global initializers in declaration order.
    let boot_idx = fns.len();
    {
        let mut compiler = FnCompiler::new(checked, &fn_index, &lambdas);
        for item in &program.items {
            if let Item::Global(decl) = item {
                let returns_before = compiler.return_jumps.len();
                let tries_before = compiler.try_jumps.len();
                let calls_before = compiler.call_sites.len();
                compiler.compile_expr(&decl.value)?;
                let mut escaped: Vec<usize> =
                    compiler.return_jumps.drain(returns_before..).collect();
                let try_escaped: Vec<usize> = compiler.try_jumps.drain(tries_before..).collect();
                escaped.extend(try_escaped);
                let global_call_sites: Vec<usize> =
                    compiler.call_sites.drain(calls_before..).collect();
                // Success falls through over the trap; `return` /
                // `?` escapes and callee escapes land on it (tree:
                // E0608 at the declaration span from boot's
                // control collapse).
                let ok_jump = compiler.emit(Op::Jump(usize::MAX), decl.span);
                let trap_pc = compiler.pc();
                compiler.emit(
                    Op::TrapNow {
                        code: crate::diag::E0608,
                        message: Rc::new("return escaped its function".to_string()),
                    },
                    decl.span,
                );
                let store_pc = compiler.pc();
                compiler.patch(ok_jump, store_pc);
                for jump in escaped {
                    compiler.patch(jump, trap_pc);
                }
                for site in global_call_sites {
                    compiler.patch(site, trap_pc);
                }
                compiler.emit(Op::StoreGlobal(Rc::from(decl.name.as_str())), decl.span);
            }
        }
        compiler.emit(Op::ConstNil, Span::point(0));
        compiler.emit(Op::ReturnVal, Span::point(0));
        fns.push(CompiledFn {
            instrs: compiler.instrs,
            nslots: compiler.next_slot.max(1),
        });
    }
    // Test bodies as parameterless functions.
    let mut tests: BTreeMap<String, usize> = BTreeMap::new();
    for item in &program.items {
        if let Item::Test(decl) = item {
            let idx = fns.len();
            tests.insert(decl.name.clone(), idx);
            let mut compiler = FnCompiler::new(checked, &fn_index, &lambdas);
            compiler.result_slot = compiler.alloc_slot();
            compiler.compile_block_value(&decl.body)?;
            let ensure_start = compiler.pc();
            let return_jumps: Vec<usize> = std::mem::take(&mut compiler.return_jumps);
            for jump in return_jumps {
                compiler.patch(jump, ensure_start);
            }
            let try_jumps: Vec<usize> = std::mem::take(&mut compiler.try_jumps);
            for jump in try_jumps {
                compiler.patch(jump, ensure_start);
            }
            let body_call_sites: Vec<usize> = std::mem::take(&mut compiler.call_sites);
            for site in body_call_sites {
                compiler.patch(site, ensure_start);
            }
            compiler.emit(Op::StoreLocal(compiler.result_slot), decl.body.span);
            compiler.emit(Op::LoadLocal(compiler.result_slot), decl.body.span);
            compiler.emit(Op::ReturnVal, decl.body.span);
            fns.push(CompiledFn {
                instrs: compiler.instrs,
                nslots: compiler.next_slot,
            });
        }
    }
    // Assemble lambda bodies after every named/boot/test
    // index is fixed; entries keep registry order.
    let mut lambda_entries: Vec<CompiledLambdaEntry> = Vec::new();
    for entry in lambdas.into_inner() {
        let fn_idx = fns.len();
        fns.push(entry.compiled);
        lambda_entries.push(CompiledLambdaEntry {
            decl: entry.decl,
            captures: entry.captures,
            fn_idx,
        });
    }
    Ok(CompiledProgram {
        fns,
        fn_index,
        boot: boot_idx,
        tests,
        lambdas: lambda_entries,
    })
}

// ------------------------------------------------------------------ executor

struct Frame {
    fn_idx: usize,
    pc: usize,
    locals: Vec<Value>,
    stack: Vec<Value>,
    /// Whether this frame counts against the call-depth budget
    /// (entry frames — boot chunk, test bodies — do not, mirroring
    /// the tree walker's depth counter).
    counted: bool,
}

struct Vm<'a> {
    compiled: Rc<CompiledProgram>,
    policy: &'a Policy,
    globals: BTreeMap<String, Value>,
    frames: Vec<Frame>,
    depth_count: usize,
    output: String,
    alloc_bytes: u64,
    steps: u64,
    rng_state: u64,
}

impl BuiltinHost for Vm<'_> {
    fn require_effect(&mut self, effect: crate::types::Effect, span: Span) -> Result<(), Control> {
        check_effect(&self.policy.allowed_effects, effect, span).map_err(Control::Trap)
    }

    fn charge(&mut self, bytes: u64, span: Span) -> Result<(), Control> {
        charge_bytes(
            &mut self.alloc_bytes,
            self.policy.max_alloc_bytes,
            bytes,
            span,
        )
    }

    fn charge_key(&mut self, key: &Value, span: Span) -> Result<(), Control> {
        let bytes = match key {
            Value::Str(s) => 16 + s.len() as u64,
            _ => 16,
        };
        self.charge(bytes, span)
    }

    fn tick(&mut self, span: Span) -> Result<(), Control> {
        tick_step(&mut self.steps, self.policy.max_steps, span).map_err(Control::Trap)
    }

    fn output(&mut self) -> &mut String {
        &mut self.output
    }

    fn fs_root(&self) -> &Path {
        &self.policy.fs_root
    }

    fn host_effects(&self) -> Option<&dyn crate::runtime::HostEffects> {
        self.policy.host_effects.as_deref()
    }

    fn rng_state(&mut self) -> &mut u64 {
        &mut self.rng_state
    }
}

impl<'a> Vm<'a> {
    fn new(compiled: Rc<CompiledProgram>, policy: &'a Policy) -> Self {
        Vm {
            compiled,
            policy,
            globals: BTreeMap::new(),
            frames: Vec::new(),
            depth_count: 0,
            output: String::new(),
            alloc_bytes: 0,
            steps: 0,
            rng_state: if policy.seed == 0 { 1 } else { policy.seed },
        }
    }

    fn frame_mut(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("frame exists")
    }

    fn push(&mut self, value: Value) {
        self.frame_mut().stack.push(value);
    }

    fn pop(&mut self, span: Span) -> Result<Value, Control> {
        self.frame_mut().stack.pop().ok_or_else(|| {
            Control::Trap(Trap::new(
                crate::diag::E0606,
                "value stack underflow (compiler bug)",
                span,
            ))
        })
    }

    fn charge_for(&mut self, value: &Value, span: Span) -> Result<(), Control> {
        let bytes = charged_size(value, &mut HashSet::new());
        charge_bytes(
            &mut self.alloc_bytes,
            self.policy.max_alloc_bytes,
            bytes,
            span,
        )
    }

    /// Push a frame with the depth check (nested calls).
    fn call_function(
        &mut self,
        fn_idx: usize,
        args: Vec<Value>,
        span: Span,
    ) -> Result<(), Control> {
        if self.depth_count >= self.policy.max_depth {
            return Err(Control::Trap(Trap::new(
                E0702,
                format!("maximum call depth ({}) exceeded", self.policy.max_depth),
                span,
            )));
        }
        self.depth_count += 1;
        self.push_frame(fn_idx, args, true)
    }

    /// Push a frame without the depth check (entry points: boot
    /// chunk and test bodies mirror the tree walker's unchecked
    /// entry paths; `main` entry keeps its check via call_function).
    fn push_frame(
        &mut self,
        fn_idx: usize,
        args: Vec<Value>,
        counted: bool,
    ) -> Result<(), Control> {
        let nslots = self.compiled.fns[fn_idx].nslots;
        let mut locals = vec![Value::Nil; nslots];
        for (index, value) in args.into_iter().enumerate() {
            if index < locals.len() {
                locals[index] = value;
            }
        }
        self.frames.push(Frame {
            fn_idx,
            pc: 0,
            locals,
            stack: Vec::new(),
            counted,
        });
        Ok(())
    }

    /// Call a closure value: depth accounting mirrors named
    /// calls; the frame is seeded with captures (slot order
    /// from the compiled lambda) followed by parameters.
    fn call_closure(
        &mut self,
        closure: Value,
        args: Vec<Value>,
        span: Span,
    ) -> Result<(), Control> {
        let (captures, vm_index) = match &closure {
            Value::Fn {
                captures, vm_index, ..
            } => (Rc::clone(captures), *vm_index),
            _ => {
                return Err(Control::Trap(Trap::new(
                    E0606,
                    "expression is not callable at runtime",
                    span,
                )));
            }
        };
        if self.depth_count >= self.policy.max_depth {
            return Err(Control::Trap(Trap::new(
                E0702,
                format!("maximum call depth ({}) exceeded", self.policy.max_depth),
                span,
            )));
        }
        let entry = &self.compiled.lambdas[vm_index];
        let fn_idx = entry.fn_idx;
        let capture_names = entry.captures.clone();
        let nslots = self.compiled.fns[fn_idx].nslots;
        let mut locals = vec![Value::Nil; nslots];
        for (slot, name) in capture_names.iter().enumerate() {
            if let Some(value) = captures.get(name) {
                locals[slot] = value.clone();
            }
        }
        let param_base = capture_names.len();
        for (index, value) in args.into_iter().enumerate() {
            locals[param_base + index] = value;
        }
        self.depth_count += 1;
        self.frames.push(Frame {
            fn_idx,
            pc: 0,
            locals,
            stack: Vec::new(),
            counted: true,
        });
        Ok(())
    }

    /// Run until the initial frame returns; returns its value.
    fn execute(&mut self) -> Result<Value, Control> {
        // Local Rc handle: instructions borrow from it while arms
        // mutate self freely (no per-dispatch Instr clone).
        let compiled = Rc::clone(&self.compiled);
        loop {
            let (fn_idx, pc) = {
                let frame = self.frames.last().expect("frame exists");
                (frame.fn_idx, frame.pc)
            };
            let instr = compiled.fns[fn_idx].instrs.get(pc).ok_or_else(|| {
                Control::Trap(Trap::new(
                    crate::diag::E0606,
                    "instruction stream ran off the end (compiler bug)",
                    Span::point(0),
                ))
            })?;
            self.frame_mut().pc += 1;
            tick_step(&mut self.steps, self.policy.max_steps, instr.span).map_err(Control::Trap)?;
            match &instr.op {
                Op::ConstInt(v) => self.push(Value::Int(*v)),
                Op::ConstFloat(v) => self.push(Value::Float(*v)),
                Op::ConstBool(v) => self.push(Value::Bool(*v)),
                Op::ConstStr(s) => {
                    self.charge(16 + s.len() as u64, instr.span)?;
                    self.push(Value::Str(s.clone()));
                }
                Op::ConstNil => self.push(Value::Nil),
                Op::ConstNone => self.push(Value::Option(None)),
                Op::PushStrLit(s) => self.push(Value::Str(s.clone())),
                Op::ChargeKeyTop => {
                    let top = self.frame_mut().stack.last().cloned().ok_or_else(|| {
                        Control::Trap(Trap::new(
                            crate::diag::E0606,
                            "value stack underflow (compiler bug)",
                            instr.span,
                        ))
                    })?;
                    self.charge_key(&top, instr.span)?;
                    crate::runtime::map_key(&top, instr.span).map_err(Control::Trap)?;
                }
                Op::RequireInt => {
                    let top = self.frame_mut().stack.last().cloned().ok_or_else(|| {
                        Control::Trap(Trap::new(
                            crate::diag::E0606,
                            "value stack underflow (compiler bug)",
                            instr.span,
                        ))
                    })?;
                    if !matches!(top, Value::Int(_)) {
                        return Err(Control::Trap(builtin_type_trap("range", &top, instr.span)));
                    }
                }
                Op::SnapshotForIter => {
                    let value = self.pop(instr.span)?;
                    let snapshot = match &value {
                        Value::List(items) => Value::list(items.borrow().clone()),
                        other => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0611,
                                format!("`for` cannot iterate over {}", other.type_name()),
                                instr.span,
                            )));
                        }
                    };
                    self.push(snapshot);
                }
                Op::ListLen => {
                    let value = self.pop(instr.span)?;
                    let len = match &value {
                        Value::List(items) => items.borrow().len() as i64,
                        _ => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0606,
                                "length of non-list (compiler bug)",
                                instr.span,
                            )));
                        }
                    };
                    self.push(Value::Int(len));
                }
                Op::MarkStack(slot) => {
                    let height = self.frame_mut().stack.len() as i64;
                    self.frame_mut().locals[*slot] = Value::Int(height);
                }
                Op::TruncateToSlot(slot) => {
                    let target = match self.frame_mut().locals[*slot] {
                        Value::Int(h) if h >= 0 => h as usize,
                        _ => 0,
                    };
                    let residue: Vec<Value> = {
                        let stack = &mut self.frame_mut().stack;
                        if stack.len() > target {
                            stack.split_off(target)
                        } else {
                            Vec::new()
                        }
                    };
                    if !residue.is_empty() {
                        teardown_owned_values(residue);
                    }
                }
                Op::GateEffect(effect) => {
                    check_effect(&self.policy.allowed_effects, *effect, instr.span)
                        .map_err(Control::Trap)?;
                }
                Op::LoadLocal(slot) => {
                    let value = self.frame_mut().locals[*slot].clone();
                    self.push(value);
                }
                Op::StoreLocal(slot) => {
                    let value = self.pop(instr.span)?;
                    self.frame_mut().locals[*slot] = value;
                }
                Op::LoadGlobal(name) => {
                    let value = self
                        .globals
                        .get(name.as_ref())
                        .cloned()
                        .ok_or_else(|| unknown_name_trap(name, instr.span))?;
                    self.push(value);
                }
                Op::StoreGlobal(name) => {
                    let value = self.pop(instr.span)?;
                    self.globals.insert(name.to_string(), value);
                }
                Op::BuildList(n) => {
                    self.charge(16 + 8 * *n as u64, instr.span)?;
                    let stack = &mut self.frame_mut().stack;
                    let items = stack.split_off(stack.len() - n);
                    self.push(Value::list(items));
                }
                Op::BuildMap(n) => {
                    self.charge(16 + 32 * *n as u64, instr.span)?;
                    let mut pairs: Vec<(Value, Value)> = Vec::with_capacity(*n);
                    let stack = &mut self.frame_mut().stack;
                    let drained = stack.split_off(stack.len() - 2 * n);
                    for chunk in drained.chunks(2) {
                        pairs.push((chunk[0].clone(), chunk[1].clone()));
                    }
                    let mut map = BTreeMap::new();
                    for (key_value, value) in pairs {
                        // Charge/validation already happened at
                        // ChargeKeyTop (interleaved like the tree).
                        let key = crate::runtime::map_key(&key_value, instr.span)
                            .map_err(Control::Trap)?;
                        map.insert(key, value);
                    }
                    self.push(Value::Map(Rc::new(RefCell::new(map))));
                }
                Op::Index { base, index } => self.op_index(instr.span, *base, *index)?,
                Op::Field(name) => {
                    let base = self.pop(instr.span)?;
                    let value = match &base {
                        Value::Record(fields) => {
                            fields.borrow().get(name.as_ref()).cloned().ok_or_else(|| {
                                Control::Trap(Trap::new(
                                    crate::diag::E0612,
                                    format!("record has no field `{name}`"),
                                    instr.span,
                                ))
                            })?
                        }
                        other => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0611,
                                format!("type `{}` has no field `{name}`", other.type_name()),
                                instr.span,
                            )));
                        }
                    };
                    self.push(value);
                }
                Op::StoreIndex { base, index } => {
                    // Stack order mirrors tree evaluation: value,
                    // base, index (value compiled first).
                    let index_value = self.pop(instr.span)?;
                    let base_value = self.pop(instr.span)?;
                    let value = self.pop(instr.span)?;
                    self.store_index(base_value, index_value, value, instr.span, *base, *index)?;
                }
                Op::Dup => {
                    let value = self.frame_mut().stack.last().cloned().ok_or_else(|| {
                        Control::Trap(Trap::new(
                            crate::diag::E0606,
                            "value stack underflow (compiler bug)",
                            instr.span,
                        ))
                    })?;
                    self.push(value);
                }
                Op::Pop => {
                    self.pop(instr.span)?;
                }
                Op::Jump(target) => {
                    self.frame_mut().pc = *target;
                }
                Op::JumpIfFalse(target) => {
                    let condition = self.pop(instr.span)?;
                    if !matches!(condition, Value::Bool(true)) {
                        self.frame_mut().pc = *target;
                    }
                }
                Op::Binary(op) => {
                    let rhs = self.pop(instr.span)?;
                    let lhs = self.pop(instr.span)?;
                    let value = self.eval_binary(*op, lhs, rhs, instr.span)?;
                    self.push(value);
                }
                Op::Unary(op) => {
                    let value = self.pop(instr.span)?;
                    let result = match (op, &value) {
                        (UnOp::Not, Value::Bool(b)) => Value::Bool(!b),
                        (UnOp::Neg, Value::Int(v)) => {
                            v.checked_neg().map(Value::Int).ok_or_else(|| {
                                Control::Trap(crate::runtime::overflow_trap(instr.span))
                            })?
                        }
                        (UnOp::Neg, Value::Float(v)) => Value::Float(-v),
                        (_, other) => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0611,
                                format!("operator cannot be applied to {}", other.type_name()),
                                instr.span,
                            )));
                        }
                    };
                    self.push(result);
                }
                Op::CallBuiltin(builtin, arg_spans) => {
                    let argc = arg_spans.len();
                    let stack = &mut self.frame_mut().stack;
                    let mut values = stack.split_off(stack.len() - argc);
                    values.push(Value::Nil);
                    let mut spans = arg_spans.clone();
                    spans.push(instr.span);
                    let result = execute_builtin(self, *builtin, &values, &spans, instr.span)?;
                    self.charge_for(&result, instr.span)?;
                    if *builtin == Builtin::Push {
                        self.charge(8, instr.span)?;
                    }
                    self.push(result);
                }
                Op::CallFunction(fn_idx, argc, _) => {
                    let stack = &mut self.frame_mut().stack;
                    let args = stack.split_off(stack.len() - argc);
                    self.call_function(*fn_idx, args, instr.span)?;
                }
                Op::MakeClosure { lambda, slots } => {
                    let entry = &compiled.lambdas[*lambda];
                    let mut captures: BTreeMap<String, Value> = BTreeMap::new();
                    for (name, slot) in entry.captures.iter().zip(slots) {
                        let value = self.frame_mut().locals[*slot].clone();
                        captures.insert(name.clone(), value);
                    }
                    self.charge(closure_charge(&captures), instr.span)?;
                    self.push(Value::Fn {
                        decl: Rc::clone(&entry.decl),
                        captures: Rc::new(captures),
                        vm_index: *lambda,
                    });
                }
                Op::CallClosure(argc, _) => {
                    let stack = &mut self.frame_mut().stack;
                    let args = stack.split_off(stack.len() - argc);
                    let closure = self.pop(instr.span)?;
                    self.call_closure(closure, args, instr.span)?;
                }
                Op::BuildEnumUnit { namespace, variant } => {
                    self.push(Value::Enum {
                        enum_name: namespace.clone(),
                        variant: variant.clone(),
                        payload: Rc::new(Vec::new()),
                    });
                }
                Op::BuildEnum {
                    namespace,
                    variant,
                    argc,
                } => {
                    let stack = &mut self.frame_mut().stack;
                    let payload = stack.split_off(stack.len() - argc);
                    self.charge(
                        16 + namespace.len() as u64
                            + variant.len() as u64
                            + 8 * payload.len() as u64,
                        instr.span,
                    )?;
                    self.push(Value::Enum {
                        enum_name: namespace.clone(),
                        variant: variant.clone(),
                        payload: Rc::new(payload),
                    });
                }
                Op::BuildCtor(ctor) => {
                    self.charge(16, instr.span)?;
                    let payload = self.pop(instr.span)?;
                    let value = match ctor {
                        BuiltinCtor::Some => Value::Option(Some(Box::new(payload))),
                        BuiltinCtor::Ok => Value::Result(true, Box::new(payload)),
                        BuiltinCtor::Err => Value::Result(false, Box::new(payload)),
                        BuiltinCtor::None => unreachable!("ConstNone handles None"),
                    };
                    self.push(value);
                }
                Op::BuildRecord(fields) => {
                    let stack = &mut self.frame_mut().stack;
                    let values = stack.split_off(stack.len() - fields.len());
                    self.charge(16 + 32 * fields.len() as u64, instr.span)?;
                    let mut map = BTreeMap::new();
                    for (name, value) in fields.iter().zip(values) {
                        map.insert(name.to_string(), value);
                    }
                    self.push(Value::Record(Rc::new(RefCell::new(map))));
                }
                Op::InterpBuild(parts) => {
                    let n_values = parts
                        .iter()
                        .filter(|part| matches!(part, InterpPart::Value))
                        .count();
                    let stack = &mut self.frame_mut().stack;
                    let values = stack.split_off(stack.len() - n_values);
                    let mut out = String::new();
                    let mut iter = values.iter();
                    for part in parts {
                        match part {
                            InterpPart::Text(text) => out.push_str(text),
                            InterpPart::Value => {
                                out.push_str(&iter.next().expect("interp value").display());
                            }
                        }
                    }
                    let value = Value::str(out);
                    self.charge_for(&value, instr.span)?;
                    self.push(value);
                }
                Op::TryJump(target) => {
                    let value = self.frame_mut().stack.last().cloned().ok_or_else(|| {
                        Control::Trap(Trap::new(
                            crate::diag::E0606,
                            "value stack underflow (compiler bug)",
                            instr.span,
                        ))
                    })?;
                    match &value {
                        Value::Result(true, payload) => {
                            let frame = self.frame_mut();
                            *frame.stack.last_mut().expect("checked above") = (**payload).clone();
                        }
                        Value::Option(Some(payload)) => {
                            let frame = self.frame_mut();
                            *frame.stack.last_mut().expect("checked above") = (**payload).clone();
                        }
                        Value::Result(false, _) | Value::Option(None) => {
                            self.frame_mut().pc = *target;
                        }
                        _ => {
                            return Err(Control::Trap(Trap::new(
                                E0609,
                                "`?` applied to a non-Result/Option value",
                                instr.span,
                            )));
                        }
                    }
                }
                Op::TagTestOrVariant { ctor, variant } => {
                    let value = self.frame_mut().stack.last().cloned().ok_or_else(|| {
                        Control::Trap(Trap::new(
                            crate::diag::E0606,
                            "value stack underflow (compiler bug)",
                            instr.span,
                        ))
                    })?;
                    // Value shape decides (tree matcher order):
                    // Option/Result tags first, then enum variants
                    // by name with matching payload arity.
                    let matched = matches!(
                        (&value, ctor),
                        (Value::Option(Some(_)), BuiltinCtor::Some)
                            | (Value::Option(None), BuiltinCtor::None)
                            | (Value::Result(true, _), BuiltinCtor::Ok)
                            | (Value::Result(false, _), BuiltinCtor::Err)
                    ) || match &value {
                        Value::Enum {
                            variant: v,
                            payload,
                            ..
                        } if v == variant => match ctor {
                            BuiltinCtor::None => payload.is_empty(),
                            _ => payload.len() == 1,
                        },
                        _ => false,
                    };
                    self.push(Value::Bool(matched));
                }
                Op::VariantTag(variant) => {
                    let value = self.frame_mut().stack.last().cloned().ok_or_else(|| {
                        Control::Trap(Trap::new(
                            crate::diag::E0606,
                            "value stack underflow (compiler bug)",
                            instr.span,
                        ))
                    })?;
                    let matched = matches!(&value, Value::Enum { variant: v, .. } if v == variant);
                    self.push(Value::Bool(matched));
                }
                Op::PayloadAt(index) => {
                    let value = self.pop(instr.span)?;
                    let payload_value = match &value {
                        Value::Enum { payload, .. } => {
                            payload.get(*index).cloned().ok_or_else(|| {
                                Control::Trap(Trap::new(
                                    crate::diag::E0606,
                                    "enum payload index out of range (compiler bug)",
                                    instr.span,
                                ))
                            })?
                        }
                        _ => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0606,
                                "payload access on non-enum (compiler bug)",
                                instr.span,
                            )));
                        }
                    };
                    self.push(payload_value);
                }
                Op::UnwrapEither => {
                    let value = self.pop(instr.span)?;
                    let payload = match &value {
                        Value::Option(Some(inner)) => (**inner).clone(),
                        Value::Result(_, inner) => (**inner).clone(),
                        Value::Enum { payload, .. } => {
                            payload.first().cloned().ok_or_else(|| {
                                Control::Trap(Trap::new(
                                    crate::diag::E0606,
                                    "unwrap of enum without payload (compiler bug)",
                                    instr.span,
                                ))
                            })?
                        }
                        _ => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0606,
                                "unwrap of non-payload value (compiler bug)",
                                instr.span,
                            )));
                        }
                    };
                    self.push(payload);
                }
                Op::AssertTrue { code, message } => {
                    let value = self.pop(instr.span)?;
                    if !matches!(value, Value::Bool(true)) {
                        return Err(Control::Trap(Trap::new(
                            code,
                            (**message).clone(),
                            instr.span,
                        )));
                    }
                }
                Op::TrapNow { code, message } => {
                    return Err(Control::Trap(Trap::new(
                        code,
                        (**message).clone(),
                        instr.span,
                    )));
                }
                Op::RangeNext {
                    cur,
                    high,
                    var,
                    target,
                } => {
                    let frame = self.frame_mut();
                    let (current, bound) = match (&frame.locals[*cur], &frame.locals[*high]) {
                        (Value::Int(c), Value::Int(h)) => (*c, *h),
                        _ => {
                            return Err(Control::Trap(Trap::new(
                                crate::diag::E0606,
                                "range bound is not an Int (compiler bug)",
                                instr.span,
                            )));
                        }
                    };
                    if current < bound {
                        frame.locals[*var] = Value::Int(current);
                    } else {
                        frame.pc = *target;
                    }
                }
                Op::ReturnVal => {
                    let value = self.pop(instr.span)?;
                    let frame = self.frames.pop().expect("frame exists");
                    if frame.counted {
                        self.depth_count -= 1;
                    }
                    match self.frames.last_mut() {
                        None => return Ok(value),
                        Some(caller) => caller.stack.push(value),
                    }
                }
                Op::ReturnEscape => {
                    let value = self.pop(instr.span)?;
                    let frame = self.frames.pop().expect("frame exists");
                    if frame.counted {
                        self.depth_count -= 1;
                    }
                    match self.frames.last_mut() {
                        // Escaped past the entry frame: the tree
                        // walker surfaces Control::Return at the
                        // host boundary (E0608 via control_into_trap).
                        None => return Err(Control::Return(value)),
                        Some(caller) => {
                            caller.stack.push(value);
                            // Resume at the escape target recorded
                            // in the CallFunction that invoked us
                            // (caller.pc points just past it).
                            let caller_fn = caller.fn_idx;
                            let call_pc = caller.pc - 1;
                            caller.pc = match &compiled.fns[caller_fn].instrs[call_pc].op {
                                Op::CallFunction(_, _, target) | Op::CallClosure(_, target) => {
                                    *target
                                }
                                _ => usize::MAX,
                            };
                        }
                    }
                }
            }
        }
    }

    fn op_index(&mut self, span: Span, base_span: Span, index_span: Span) -> Result<(), Control> {
        let index = self.pop(span)?;
        let base = self.pop(span)?;
        let value = match &base {
            Value::List(items) => {
                let position = match &index {
                    Value::Int(v) => *v,
                    _ => {
                        return Err(Control::Trap(Trap::new(
                            crate::diag::E0611,
                            "list index must be Int",
                            index_span,
                        )));
                    }
                };
                let borrowed = items.borrow();
                if position < 0 || position as usize >= borrowed.len() {
                    return Err(Control::Trap(Trap::new(
                        E0603,
                        format!(
                            "list index {position} out of bounds (length {})",
                            borrowed.len()
                        ),
                        span,
                    )));
                }
                borrowed[position as usize].clone()
            }
            Value::Map(map) => {
                self.charge_key(&index, index_span)?;
                let key = crate::runtime::map_key(&index, index_span).map_err(Control::Trap)?;
                let borrowed = map.borrow();
                borrowed.get(&key).cloned().ok_or_else(|| {
                    Control::Trap(
                        Trap::new(E0604, format!("map has no key {}", key.render()), span)
                            .help("Use `get(map, key)` when a missing key is expected."),
                    )
                })?
            }
            other => {
                return Err(Control::Trap(Trap::new(
                    crate::diag::E0611,
                    format!("cannot index a {}", other.type_name()),
                    base_span,
                )));
            }
        };
        self.push(value);
        Ok(())
    }

    fn store_index(
        &mut self,
        base: Value,
        index: Value,
        value: Value,
        span: Span,
        base_span: Span,
        index_span: Span,
    ) -> Result<(), Control> {
        match &base {
            Value::List(items) => {
                let position = match &index {
                    Value::Int(v) => *v,
                    _ => {
                        return Err(Control::Trap(Trap::new(
                            crate::diag::E0611,
                            "list index must be Int",
                            index_span,
                        )));
                    }
                };
                let mut borrowed = items.borrow_mut();
                if position < 0 || position as usize >= borrowed.len() {
                    return Err(Control::Trap(Trap::new(
                        E0603,
                        format!(
                            "list index {position} out of bounds (length {})",
                            borrowed.len()
                        ),
                        span,
                    )));
                }
                borrowed[position as usize] = value;
                Ok(())
            }
            Value::Map(map) => {
                self.charge_key(&index, index_span)?;
                let key = crate::runtime::map_key(&index, index_span).map_err(Control::Trap)?;
                map.borrow_mut().insert(key, value);
                Ok(())
            }
            other => Err(Control::Trap(Trap::new(
                crate::diag::E0611,
                format!("cannot index a {}", other.type_name()),
                base_span,
            ))),
        }
    }

    fn eval_binary(
        &mut self,
        op: BinOp,
        left: Value,
        right: Value,
        span: Span,
    ) -> Result<Value, Control> {
        use std::cmp::Ordering;
        match op {
            BinOp::Eq => Ok(Value::Bool(values_equal(&left, &right, span)?)),
            BinOp::Ne => Ok(Value::Bool(!values_equal(&left, &right, span)?)),
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let ordering = crate::runtime::compare_values(&left, &right).ok_or_else(|| {
                    Control::Trap(Trap::new(
                        crate::diag::E0611,
                        format!(
                            "cannot order `{}` and `{}`",
                            left.type_name(),
                            right.type_name()
                        ),
                        span,
                    ))
                })?;
                let result = match op {
                    BinOp::Lt => ordering == Ordering::Less,
                    BinOp::Le => ordering != Ordering::Greater,
                    BinOp::Gt => ordering == Ordering::Greater,
                    _ => ordering != Ordering::Less,
                };
                Ok(Value::Bool(result))
            }
            BinOp::Add => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_add(*b)
                    .map(Value::Int)
                    .ok_or_else(|| Control::Trap(crate::runtime::overflow_trap(span))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a + b)),
                (Value::Str(a), Value::Str(b)) => {
                    let mut combined = (**a).clone();
                    combined.push_str(b);
                    let value = Value::str(combined);
                    self.charge_for(&value, span)?;
                    Ok(value)
                }
                (Value::List(a), Value::List(b)) => {
                    let mut combined = a.borrow().clone();
                    combined.extend(b.borrow().iter().cloned());
                    let value = Value::list(combined);
                    self.charge_for(&value, span)?;
                    Ok(value)
                }
                _ => Err(Control::Trap(crate::runtime::binop_type_trap(
                    op, &left, &right, span,
                ))),
            },
            BinOp::Sub => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_sub(*b)
                    .map(Value::Int)
                    .ok_or_else(|| Control::Trap(crate::runtime::overflow_trap(span))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a - b)),
                _ => Err(Control::Trap(crate::runtime::binop_type_trap(
                    op, &left, &right, span,
                ))),
            },
            BinOp::Mul => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_mul(*b)
                    .map(Value::Int)
                    .ok_or_else(|| Control::Trap(crate::runtime::overflow_trap(span))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a * b)),
                _ => Err(Control::Trap(crate::runtime::binop_type_trap(
                    op, &left, &right, span,
                ))),
            },
            BinOp::Div => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => {
                    if *b == 0 {
                        return Err(Control::Trap(crate::runtime::div_zero_trap(span)));
                    }
                    a.checked_div(*b)
                        .map(Value::Int)
                        .ok_or_else(|| Control::Trap(crate::runtime::overflow_trap(span)))
                }
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a / b)),
                _ => Err(Control::Trap(crate::runtime::binop_type_trap(
                    op, &left, &right, span,
                ))),
            },
            BinOp::Rem => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => {
                    if *b == 0 {
                        return Err(Control::Trap(crate::runtime::div_zero_trap(span)));
                    }
                    a.checked_rem(*b)
                        .map(Value::Int)
                        .ok_or_else(|| Control::Trap(crate::runtime::overflow_trap(span)))
                }
                _ => Err(Control::Trap(crate::runtime::binop_type_trap(
                    op, &left, &right, span,
                ))),
            },
            BinOp::And | BinOp::Or => unreachable!("short-circuit compiled as jumps"),
        }
    }

    fn teardown(&mut self) {
        let mut roots: Vec<Value> = Vec::new();
        for frame in self.frames.drain(..) {
            roots.extend(frame.locals);
            roots.extend(frame.stack);
        }
        roots.extend(std::mem::take(&mut self.globals).into_values());
        teardown_owned_values(roots);
    }
}

fn unknown_name_trap(name: &str, span: Span) -> Control {
    Control::Trap(Trap::new(
        crate::diag::E0612,
        format!("unknown name `{name}` at runtime"),
        span,
    ))
}

fn depth_gate_trap(span: Span) -> RunResult {
    RunResult {
        output: String::new(),
        value: None,
        trap: Some(Trap::new(
            E0208,
            format!("program nested too deeply (limit {MAX_AST_DEPTH})"),
            span,
        )),
    }
}

fn compile_or_trap(
    program: &Program,
    checked: &Checked,
) -> Result<CompiledProgram, Box<RunResult>> {
    compile_program(program, checked).map_err(|message| {
        Box::new(RunResult {
            output: String::new(),
            value: None,
            trap: Some(Trap::new(crate::diag::E0606, message, Span::point(0))),
        })
    })
}

pub fn run_main_vm(program: &Program, checked: &Checked, policy: Policy) -> RunResult {
    if let Some(span) = depth_excess_span(program) {
        return depth_gate_trap(span);
    }
    let compiled = match compile_or_trap(program, checked) {
        Ok(compiled) => compiled,
        Err(result) => return *result,
    };
    let compiled = Rc::new(compiled);
    let mut vm = Vm::new(Rc::clone(&compiled), &policy);
    // Boot first (mirroring run_main): global initializers run
    // before the `main` existence check, output preserved.
    let boot_result = (|| -> Result<Value, Control> {
        vm.push_frame(compiled.boot, Vec::new(), false)?;
        vm.execute()
    })();
    if let Err(control) = boot_result {
        let output = std::mem::take(&mut vm.output);
        vm.teardown();
        return RunResult {
            output,
            value: None,
            trap: Some(control_into_trap(control, Span::point(0))),
        };
    }
    let Some(&main_idx) = compiled.fn_index.get("main") else {
        let output = std::mem::take(&mut vm.output);
        vm.teardown();
        return RunResult {
            output,
            value: None,
            trap: Some(Trap {
                code: E0308.to_string(),
                message: "`main` is not defined".to_string(),
                span: None,
                help: Some("Add `fn main() { ... }` or use `magilingua test`.".to_string()),
            }),
        };
    };
    let main_result = (|| -> Result<Value, Control> {
        vm.call_function(main_idx, Vec::new(), Span::point(0))?;
        vm.execute()
    })();
    let output = std::mem::take(&mut vm.output);
    vm.teardown();
    match main_result {
        Ok(value) => RunResult {
            output,
            value: Some(value),
            trap: None,
        },
        Err(control) => RunResult {
            output,
            value: None,
            trap: Some(control_into_trap(control, Span::point(0))),
        },
    }
}

pub fn run_test_vm(
    program: &Program,
    checked: &Checked,
    policy: Policy,
    test_name: &str,
) -> RunResult {
    if let Some(span) = depth_excess_span(program) {
        return depth_gate_trap(span);
    }
    let compiled = match compile_or_trap(program, checked) {
        Ok(compiled) => compiled,
        Err(result) => return *result,
    };
    let compiled = Rc::new(compiled);
    let mut vm = Vm::new(Rc::clone(&compiled), &policy);
    // Boot first, then the test-existence check (mirrors run_test).
    let boot_result = (|| -> Result<Value, Control> {
        vm.push_frame(compiled.boot, Vec::new(), false)?;
        vm.execute()
    })();
    if let Err(control) = boot_result {
        let output = std::mem::take(&mut vm.output);
        vm.teardown();
        return RunResult {
            output,
            value: None,
            trap: Some(control_into_trap(control, Span::point(0))),
        };
    }
    let Some(&test_idx) = compiled.tests.get(test_name) else {
        let output = std::mem::take(&mut vm.output);
        vm.teardown();
        return RunResult {
            output,
            value: None,
            trap: Some(Trap {
                code: crate::diag::E0301.to_string(),
                message: format!("test `{test_name}` does not exist"),
                span: None,
                help: None,
            }),
        };
    };
    let test_result = (|| -> Result<Value, Control> {
        // Test bodies have no entry depth check in the tree walker.
        vm.push_frame(test_idx, Vec::new(), false)?;
        vm.execute()
    })();
    let output = std::mem::take(&mut vm.output);
    vm.teardown();
    match test_result {
        Ok(_) => RunResult {
            output,
            value: Some(Value::Nil),
            trap: None,
        },
        Err(control) => RunResult {
            output,
            value: None,
            trap: Some(control_into_trap(control, Span::point(0))),
        },
    }
}
