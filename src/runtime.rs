//! The Magilingua tree-walking interpreter: deterministic, budgeted, and sandboxed.
//!
//! Safety properties enforced here, not merely checked statically:
//! - checked i64 arithmetic (traps E0601/E0602, never wraps),
//! - a step budget (E0701) and call-depth cap (E0702),
//! - capability policy: effects are denied at runtime (E0401) even if a
//!   caller bypasses the checker,
//! - filesystem access is confined to a root directory (E0703),
//! - contracts (`requires`/`ensures`) run on every user-function call
//!   (E0501/E0502).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ast::*;
use crate::diag::{
    Diagnostic, E0301, E0308, E0312, E0401, E0501, E0502, E0503, E0601, E0602, E0603, E0604, E0605,
    E0606, E0607, E0701, E0702, E0703,
};
use crate::span::Span;
use crate::types::Checked;

#[derive(Clone, Debug)]
pub struct Policy {
    pub allowed_effects: BTreeSet<String>,
    pub fs_root: PathBuf,
    pub max_steps: u64,
    pub max_depth: usize,
    pub seed: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            allowed_effects: ["io".to_string()].into_iter().collect(),
            fs_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            max_steps: 5_000_000,
            max_depth: 256,
            seed: 0x5eed_1234_5678_9abc,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Flow {
    Return(Value),
    Break,
    Continue,
}

#[derive(Clone, Debug)]
pub struct Trap {
    pub code: String,
    pub message: String,
    pub span: Option<Span>,
    pub help: Option<String>,
    pub flow: Option<Box<Flow>>,
}

impl Trap {
    fn new(code: &str, message: impl Into<String>, span: Span) -> Trap {
        Trap {
            code: code.to_string(),
            message: message.into(),
            span: Some(span),
            help: None,
            flow: None,
        }
    }

    fn help(mut self, help: impl Into<String>) -> Trap {
        self.help = Some(help.into());
        self
    }

    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diag = match self.span {
            Some(span) => Diagnostic::error(self.code.clone(), self.message.clone(), span),
            None => Diagnostic::no_span_error(self.code.clone(), self.message.clone()),
        };
        if let Some(help) = &self.help {
            diag = diag.help(help.clone());
        }
        diag
    }
}

pub struct RunResult {
    pub output: String,
    pub value: Option<Value>,
    pub trap: Option<Trap>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MapKey {
    Bool(bool),
    Int(i64),
    Str(String),
}

impl MapKey {
    fn render(&self) -> String {
        match self {
            MapKey::Bool(b) => b.to_string(),
            MapKey::Int(v) => v.to_string(),
            MapKey::Str(s) => format!("\"{s}\""),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<String>),
    List(Rc<RefCell<Vec<Value>>>),
    Map(Rc<RefCell<BTreeMap<MapKey, Value>>>),
    Record(Rc<RefCell<BTreeMap<String, Value>>>),
    Option(Option<Box<Value>>),
    Result(bool, Box<Value>), // true = Ok
    Enum {
        enum_name: String,
        variant: String,
        payload: Vec<Value>,
    },
}

impl Value {
    pub fn str(s: impl Into<String>) -> Value {
        Value::Str(Rc::new(s.into()))
    }

    pub fn list(items: Vec<Value>) -> Value {
        Value::List(Rc::new(RefCell::new(items)))
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "Nil",
            Value::Bool(_) => "Bool",
            Value::Int(_) => "Int",
            Value::Float(_) => "Float",
            Value::Str(_) => "Str",
            Value::List(_) => "List",
            Value::Map(_) => "Map",
            Value::Record(_) => "Record",
            Value::Option(_) => "Option",
            Value::Result(_, _) => "Result",
            Value::Enum { .. } => "Enum",
        }
    }

    pub fn display(&self) -> String {
        match self {
            Value::Nil => "nil".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Int(v) => v.to_string(),
            Value::Float(v) => format_float(*v),
            Value::Str(s) => (**s).clone(),
            Value::List(items) => {
                let rendered: Vec<String> = items.borrow().iter().map(|v| v.debug()).collect();
                format!("[{}]", rendered.join(", "))
            }
            Value::Map(map) => {
                let rendered: Vec<String> = map
                    .borrow()
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k.render(), v.debug()))
                    .collect();
                format!("[{}]", rendered.join(", "))
            }
            Value::Record(fields) => {
                let rendered: Vec<String> = fields
                    .borrow()
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v.debug()))
                    .collect();
                format!("{{ {} }}", rendered.join(", "))
            }
            Value::Option(None) => "Option.None".to_string(),
            Value::Option(Some(inner)) => format!("Option.Some({})", inner.debug()),
            Value::Result(true, inner) => format!("Result.Ok({})", inner.debug()),
            Value::Result(false, inner) => format!("Result.Err({})", inner.debug()),
            Value::Enum {
                enum_name,
                variant,
                payload,
            } => {
                if payload.is_empty() {
                    format!("{enum_name}.{variant}")
                } else {
                    let rendered: Vec<String> = payload.iter().map(|v| v.debug()).collect();
                    format!("{enum_name}.{variant}({})", rendered.join(", "))
                }
            }
        }
    }

    /// Like `display`, but strings are quoted (used inside containers and in
    /// assertion messages so `["a"]` is distinguishable from `[a]`).
    pub fn debug(&self) -> String {
        match self {
            Value::Str(s) => format!("\"{s}\""),
            Value::List(items) => {
                let rendered: Vec<String> = items.borrow().iter().map(|v| v.debug()).collect();
                format!("[{}]", rendered.join(", "))
            }
            Value::Map(map) => {
                let rendered: Vec<String> = map
                    .borrow()
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k.render(), v.debug()))
                    .collect();
                format!("[{}]", rendered.join(", "))
            }
            Value::Record(fields) => {
                let rendered: Vec<String> = fields
                    .borrow()
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v.debug()))
                    .collect();
                format!("{{ {} }}", rendered.join(", "))
            }
            Value::Option(Some(inner)) => format!("Option.Some({})", inner.debug()),
            Value::Result(ok, inner) => {
                format!(
                    "Result.{}({})",
                    if *ok { "Ok" } else { "Err" },
                    inner.debug()
                )
            }
            Value::Enum {
                enum_name,
                variant,
                payload,
            } => {
                if payload.is_empty() {
                    format!("{enum_name}.{variant}")
                } else {
                    let rendered: Vec<String> = payload.iter().map(|v| v.debug()).collect();
                    format!("{enum_name}.{variant}({})", rendered.join(", "))
                }
            }
            other => other.display(),
        }
    }
}

fn values_equal_at(a: &Value, b: &Value, depth: usize, span: Span) -> Result<bool, Trap> {
    if depth > 512 {
        return Err(Trap::new(
            E0607,
            "values are nested too deeply to compare for equality",
            span,
        ));
    }
    match (a, b) {
        (Value::Nil, Value::Nil) => Ok(true),
        (Value::Bool(x), Value::Bool(y)) => Ok(x == y),
        (Value::Int(x), Value::Int(y)) => Ok(x == y),
        (Value::Float(x), Value::Float(y)) => Ok(x == y),
        (Value::Str(x), Value::Str(y)) => Ok(**x == **y),
        (Value::List(x), Value::List(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            let x = x.borrow();
            let y = y.borrow();
            if x.len() != y.len() {
                return Ok(false);
            }
            for (p, q) in x.iter().zip(y.iter()) {
                if !values_equal_at(p, q, depth + 1, span)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Map(x), Value::Map(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            let x = x.borrow();
            let y = y.borrow();
            if x.len() != y.len() {
                return Ok(false);
            }
            for (k, v) in x.iter() {
                match y.get(k) {
                    Some(other) if values_equal_at(v, other, depth + 1, span)? => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
        (Value::Record(x), Value::Record(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            let x = x.borrow();
            let y = y.borrow();
            if x.len() != y.len() {
                return Ok(false);
            }
            for (k, v) in x.iter() {
                match y.get(k) {
                    Some(other) if values_equal_at(v, other, depth + 1, span)? => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
        (Value::Option(x), Value::Option(y)) => match (x, y) {
            (None, None) => Ok(true),
            (Some(p), Some(q)) => values_equal_at(p, q, depth + 1, span),
            _ => Ok(false),
        },
        (Value::Result(ok_a, inner_a), Value::Result(ok_b, inner_b)) => {
            if ok_a != ok_b {
                Ok(false)
            } else {
                values_equal_at(inner_a, inner_b, depth + 1, span)
            }
        }
        (
            Value::Enum {
                enum_name: ea,
                variant: va,
                payload: pa,
            },
            Value::Enum {
                enum_name: eb,
                variant: vb,
                payload: pb,
            },
        ) => {
            if ea != eb || va != vb || pa.len() != pb.len() {
                return Ok(false);
            }
            for (p, q) in pa.iter().zip(pb.iter()) {
                if !values_equal_at(p, q, depth + 1, span)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn values_equal(a: &Value, b: &Value, span: Span) -> Result<bool, Trap> {
    values_equal_at(a, b, 0, span)
}

pub fn format_float(v: f64) -> String {
    if !v.is_finite() {
        return "0.0".to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// Failure channel for `open_under_root`: policy escapes trap (E0703);
/// ordinary I/O failures map to the `Err` variant of the program-level
/// `Result`, preserving the historical `read_file`/`write_file` contract.
enum FsOpenError {
    Escape(Trap),
    Io(std::io::Error),
}

#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0o0400000;

/// Collapse `.`/`..` lexically (no disk access). Relative inputs are
/// anchored at the current directory so prefix checks against an
/// absolute root stay meaningful.
fn lexical_normalize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(target_os = "linux")]
fn is_loop_error(error: &std::io::Error) -> bool {
    // ELOOP (40 on Linux): a path component was a symlink and
    // O_NOFOLLOW refused to follow it.
    error.raw_os_error() == Some(40)
}

enum Signal {
    Normal,
    Return(Value),
    Break,
    Continue,
}

type EvalResult = Result<Value, Trap>;
type StmtResult = Result<Signal, Trap>;

pub struct Interpreter<'a> {
    program: &'a Program,
    checked: &'a Checked,
    policy: Policy,
    functions: BTreeMap<String, &'a FnDecl>,
    globals: BTreeMap<String, Value>,
    env: Vec<BTreeMap<String, Value>>,
    steps: u64,
    depth: usize,
    rng_state: u64,
    pub output: String,
}

pub fn run_main(program: &Program, checked: &Checked, policy: Policy) -> RunResult {
    let mut interp = Interpreter::new(program, checked, policy);
    match interp.boot() {
        Ok(()) => {}
        Err(trap) => {
            return RunResult {
                output: interp.output,
                value: None,
                trap: Some(trap),
            };
        }
    }
    if !interp.functions.contains_key("main") {
        return RunResult {
            output: interp.output,
            value: None,
            trap: Some(Trap {
                code: E0308.to_string(),
                message: "`main` is not defined".to_string(),
                span: None,
                help: Some("Add `fn main() { ... }` or use `magilingua test`.".to_string()),
                flow: None,
            }),
        };
    }
    match interp.call_function("main", Vec::new(), Span::point(0)) {
        Ok(value) => RunResult {
            output: interp.output,
            value: Some(value),
            trap: None,
        },
        Err(trap) => RunResult {
            output: interp.output,
            value: None,
            trap: Some(trap),
        },
    }
}

pub fn run_test(
    program: &Program,
    checked: &Checked,
    policy: Policy,
    test_name: &str,
) -> RunResult {
    let mut interp = Interpreter::new(program, checked, policy);
    if let Err(trap) = interp.boot() {
        return RunResult {
            output: interp.output,
            value: None,
            trap: Some(trap),
        };
    }
    let decl = program.items.iter().find_map(|item| match item {
        Item::Test(t) if t.name == test_name => Some(t),
        _ => None,
    });
    let Some(decl) = decl else {
        return RunResult {
            output: interp.output,
            value: None,
            trap: Some(Trap {
                code: E0301.to_string(),
                message: format!("test `{test_name}` does not exist"),
                span: None,
                help: None,
                flow: None,
            }),
        };
    };
    interp.env = vec![BTreeMap::new()];
    match interp.exec_block(&decl.body) {
        Ok(_) => RunResult {
            output: interp.output,
            value: Some(Value::Nil),
            trap: None,
        },
        Err(trap) => RunResult {
            output: interp.output,
            value: None,
            trap: Some(trap),
        },
    }
}

impl<'a> Interpreter<'a> {
    pub fn new(program: &'a Program, checked: &'a Checked, policy: Policy) -> Self {
        let mut functions = BTreeMap::new();
        for item in &program.items {
            if let Item::Fn(decl) = item {
                functions.insert(decl.name.clone(), decl);
            }
        }
        let rng_state = if policy.seed == 0 { 1 } else { policy.seed };
        Interpreter {
            program,
            checked,
            policy,
            functions,
            globals: BTreeMap::new(),
            env: vec![BTreeMap::new()],
            steps: 0,
            depth: 0,
            rng_state,
            output: String::new(),
        }
    }

    fn boot(&mut self) -> Result<(), Trap> {
        for item in &self.program.items {
            if let Item::Global(decl) = item {
                self.tick(decl.span)?;
                let value = self.eval(&decl.value)?;
                self.globals.insert(decl.name.clone(), value);
            }
        }
        Ok(())
    }

    fn tick(&mut self, span: Span) -> Result<(), Trap> {
        self.steps += 1;
        if self.steps > self.policy.max_steps {
            return Err(Trap::new(
                E0701,
                format!(
                    "step budget exceeded ({} steps)",
                    self.policy.max_steps
                ),
                span,
            )
            .help("Run with a higher `--max-steps`, or restructure the loop so total work is bounded."));
        }
        Ok(())
    }

    fn require_effect(&self, effect: &str, span: Span) -> Result<(), Trap> {
        if self.policy.allowed_effects.contains(effect) {
            Ok(())
        } else {
            Err(Trap::new(
                E0401,
                format!("effect `{effect}` is denied by the run policy"),
                span,
            )
            .help(format!(
                "Re-run with `--allow {effect}` only if this program should be trusted with it."
            )))
        }
    }

    fn fs_escape_trap(&self, raw: &str, span: Span) -> Trap {
        Trap::new(
            E0703,
            format!("path `{raw}` escapes the filesystem root"),
            span,
        )
        .help(format!(
            "All filesystem access is confined to {}.",
            self.policy.fs_root.display()
        ))
    }

    /// Open `raw` under the filesystem root without a resolve-then-open
    /// race. On Linux the path is walked component by component anchored
    /// to already-open directory fds (via `/proc/self/fd/<fd>/<name>`),
    /// with `O_NOFOLLOW` on every component: a symlink swapped in at any
    /// depth — including one created after any conceptual check — fails
    /// the open (`ELOOP`) instead of redirecting access, and is denied
    /// as E0703. On Linux, any symlink component is denied, even one pointing back
    /// inside the root. Other platforms keep the canonicalize-then-open
    /// path (documented residual risk in docs/SECURITY.md).
    fn open_under_root(
        &self,
        raw: &str,
        span: Span,
        write: bool,
    ) -> Result<std::fs::File, FsOpenError> {
        #[cfg(target_os = "linux")]
        {
            self.open_under_root_linux(raw, span, write)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let resolved = self
                .resolve_fs_path(raw, span)
                .map_err(FsOpenError::Escape)?;
            if write && let Some(parent) = resolved.parent() {
                // Preserve the historical create-parents semantics the
                // old callers had before this refactor.
                std::fs::create_dir_all(parent).map_err(FsOpenError::Io)?;
            }
            let mut opts = std::fs::OpenOptions::new();
            if write {
                opts.write(true).create(true).truncate(true);
            } else {
                opts.read(true);
            }
            opts.open(&resolved).map_err(FsOpenError::Io)
        }
    }

    #[cfg(target_os = "linux")]
    fn open_under_root_linux(
        &self,
        raw: &str,
        span: Span,
        write: bool,
    ) -> Result<std::fs::File, FsOpenError> {
        use std::ffi::OsString;
        use std::io;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        let escape = |this: &Self| this.fs_escape_trap(raw, span);

        let root_lexical = lexical_normalize(&self.policy.fs_root);
        let candidate = Path::new(raw);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root_lexical.join(candidate)
        };
        let normalized = lexical_normalize(&joined);
        let relative = normalized
            .strip_prefix(&root_lexical)
            .map_err(|_| FsOpenError::Escape(escape(self)))?;
        let parts: Vec<OsString> = relative
            .components()
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        if parts.is_empty() {
            // The root itself: opening it as a file fails as a directory,
            // matching the historical read_to_string/fs::write errors.
            return Err(FsOpenError::Io(io::Error::from_raw_os_error(21)));
        }

        let root_canonical = self
            .policy
            .fs_root
            .canonicalize()
            .map_err(FsOpenError::Io)?;
        let mut dir = std::fs::File::open(&root_canonical).map_err(FsOpenError::Io)?;
        if !dir.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            return Err(FsOpenError::Io(io::Error::from_raw_os_error(20)));
        }

        let anchored = |dir_fd: i32, part: &std::ffi::OsStr| {
            let mut p = PathBuf::from(format!("/proc/self/fd/{dir_fd}"));
            p.push(part);
            p
        };

        for (index, part) in parts.iter().enumerate() {
            let is_last = index + 1 == parts.len();
            let path = anchored(dir.as_raw_fd(), part);
            if is_last {
                let mut opts = std::fs::OpenOptions::new();
                if write {
                    opts.write(true).create(true).truncate(true);
                } else {
                    opts.read(true);
                }
                opts.custom_flags(O_NOFOLLOW);
                return opts.open(&path).map_err(|e| {
                    if is_loop_error(&e) {
                        FsOpenError::Escape(escape(self))
                    } else {
                        FsOpenError::Io(e)
                    }
                });
            }
            // O_NOFOLLOW alone (not with O_DIRECTORY, which masks ELOOP
            // as ENOTDIR): a symlink component fails ELOOP here; a
            // regular file opens but is rejected by the is_dir check.
            let mut dir_opts = std::fs::OpenOptions::new();
            dir_opts.read(true).custom_flags(O_NOFOLLOW);
            match dir_opts.open(&path) {
                Ok(opened) => {
                    if !opened.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                        return Err(FsOpenError::Io(io::Error::from_raw_os_error(20)));
                    }
                    dir = opened;
                }
                Err(e) if is_loop_error(&e) => {
                    return Err(FsOpenError::Escape(escape(self)));
                }
                Err(e) if write && e.kind() == io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&path) {
                        Ok(()) => match dir_opts.open(&path) {
                            Ok(opened) => dir = opened,
                            Err(e2) if is_loop_error(&e2) => {
                                return Err(FsOpenError::Escape(escape(self)));
                            }
                            Err(e2) => return Err(FsOpenError::Io(e2)),
                        },
                        Err(create_err) => match dir_opts.open(&path) {
                            Ok(opened) => {
                                if !opened.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                                    return Err(FsOpenError::Io(io::Error::from_raw_os_error(20)));
                                }
                                dir = opened;
                            }
                            Err(e2) if is_loop_error(&e2) => {
                                return Err(FsOpenError::Escape(escape(self)));
                            }
                            Err(_) => return Err(FsOpenError::Io(create_err)),
                        },
                    }
                }
                Err(e) => return Err(FsOpenError::Io(e)),
            }
        }
        unreachable!("parts is non-empty, so the loop always returns")
    }

    #[cfg(not(target_os = "linux"))]
    fn resolve_fs_path(&self, raw: &str, span: Span) -> Result<PathBuf, Trap> {
        let root = &self.policy.fs_root;
        let candidate = Path::new(raw);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root.join(candidate)
        };
        // Lexical normalization: collapse `.`/`..` without touching the disk,
        // then require the result to stay under the canonical root.
        let normalized = lexical_normalize(&joined);
        let root_canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
        // Resolve symlinks in whatever prefix exists: the full path when it
        // exists (an in-root symlink pointing outside must not leak), else
        // the parent directory (for files about to be created).
        let (check_against, resolved) = if normalized.exists() {
            (
                normalized
                    .canonicalize()
                    .unwrap_or_else(|_| normalized.clone()),
                true,
            )
        } else {
            match normalized.parent() {
                Some(parent) if parent.exists() => (
                    parent
                        .canonicalize()
                        .unwrap_or_else(|_| parent.to_path_buf()),
                    true,
                ),
                _ => (normalized.clone(), false),
            }
        };
        // When a real path was resolved, symlinks have already been chased,
        // so the canonical check alone decides. Only purely lexical paths
        // (nothing on disk yet) fall back to the lexical prefix check.
        let under_root = if resolved {
            check_against.starts_with(&root_canonical)
        } else {
            check_against.starts_with(&root_canonical) || normalized.starts_with(root)
        };
        if !under_root {
            return Err(self.fs_escape_trap(raw, span));
        }
        Ok(normalized)
    }

    // --------------------------------------------------------------- scoping

    fn push_scope(&mut self) {
        self.env.push(BTreeMap::new());
    }

    fn pop_scope(&mut self) {
        self.env.pop();
    }

    fn bind(&mut self, name: &str, value: Value) {
        if let Some(frame) = self.env.last_mut() {
            frame.insert(name.to_string(), value);
        }
    }

    fn lookup(&self, name: &str) -> Option<Value> {
        for frame in self.env.iter().rev() {
            if let Some(value) = frame.get(name) {
                return Some(value.clone());
            }
        }
        self.globals.get(name).cloned()
    }

    fn assign(&mut self, name: &str, value: Value) -> bool {
        for frame in self.env.iter_mut().rev() {
            if frame.contains_key(name) {
                frame.insert(name.to_string(), value);
                return true;
            }
        }
        false
    }

    // ------------------------------------------------------------- statements

    fn exec_block(&mut self, block: &Block) -> Result<Value, Trap> {
        match self.exec_block_signal(block) {
            Ok(Signal::Normal) => Ok(Value::Nil),
            Ok(Signal::Return(value)) => Ok(value),
            Ok(Signal::Break) => Err(Trap::new(E0606, "`break` outside a loop", block.span)),
            Ok(Signal::Continue) => Err(Trap::new(E0606, "`continue` outside a loop", block.span)),
            Err(trap) => match trap.flow.clone().map(|f| *f) {
                Some(Flow::Return(value)) => Ok(value),
                Some(_) => Err(Trap::new(E0606, "loop control outside a loop", block.span)),
                None => Err(trap),
            },
        }
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> StmtResult {
        self.tick(stmt.span())?;
        match stmt {
            Stmt::Let { name, value, .. } => {
                let evaluated = self.eval(value)?;
                self.bind(name, evaluated);
                Ok(Signal::Normal)
            }
            Stmt::Assign { target, value, .. } => {
                let evaluated = self.eval(value)?;
                self.assign_place(target, evaluated)?;
                Ok(Signal::Normal)
            }
            Stmt::Expr(expr) => {
                self.eval(expr)?;
                Ok(Signal::Normal)
            }
            Stmt::Return { value, .. } => {
                let evaluated = match value {
                    Some(expr) => self.eval(expr)?,
                    None => Value::Nil,
                };
                Ok(Signal::Return(evaluated))
            }
            Stmt::While { cond, body, .. } => {
                loop {
                    self.tick(cond.span)?;
                    let condition = self.eval(cond)?;
                    if !matches!(condition, Value::Bool(true)) {
                        break;
                    }
                    match self.exec_block_signal(body)? {
                        Signal::Normal | Signal::Continue => {}
                        Signal::Break => break,
                        Signal::Return(value) => return Ok(Signal::Return(value)),
                    }
                }
                Ok(Signal::Normal)
            }
            Stmt::For {
                name, iter, body, ..
            } => {
                let iterable = self.eval(iter)?;
                let items = match iterable {
                    Value::List(items) => items.borrow().clone(),
                    other => {
                        return Err(Trap::new(
                            E0606,
                            format!("`for` cannot iterate over {}", other.type_name()),
                            iter.span,
                        ));
                    }
                };
                for item in items {
                    self.push_scope();
                    self.bind(name, item);
                    let signal = self.exec_block_signal(body);
                    self.pop_scope();
                    match signal? {
                        Signal::Normal | Signal::Continue => {}
                        Signal::Break => break,
                        Signal::Return(value) => return Ok(Signal::Return(value)),
                    }
                }
                Ok(Signal::Normal)
            }
            Stmt::Break(_) => Ok(Signal::Break),
            Stmt::Continue(_) => Ok(Signal::Continue),
        }
    }

    /// Execute a block that may raise control-flow signals, returning the
    /// signal instead of flattening it into a value.
    fn exec_block_signal(&mut self, block: &Block) -> StmtResult {
        self.push_scope();
        let result = self.exec_block_signal_inner(block);
        self.pop_scope();
        result
    }

    fn exec_block_signal_inner(&mut self, block: &Block) -> StmtResult {
        for stmt in &block.stmts {
            match self.exec_stmt(stmt) {
                Ok(Signal::Normal) => {}
                Ok(signal) => return Ok(signal),
                Err(trap) => match trap.flow.clone().map(|f| *f) {
                    Some(Flow::Return(value)) => return Ok(Signal::Return(value)),
                    Some(Flow::Break) => return Ok(Signal::Break),
                    Some(Flow::Continue) => return Ok(Signal::Continue),
                    None => return Err(trap),
                },
            }
        }
        if let Some(tail) = &block.tail {
            // A tail expression in a loop body is discarded; evaluate it for
            // its effects/errors, then continue normally.
            self.eval(tail)?;
        }
        Ok(Signal::Normal)
    }

    fn assign_place(&mut self, target: &Expr, value: Value) -> Result<(), Trap> {
        match &target.kind {
            ExprKind::Path(path) if path.len() == 1 => {
                if self.assign(&path[0], value) {
                    Ok(())
                } else {
                    Err(Trap::new(
                        E0606,
                        format!("cannot assign to unknown name `{}`", path[0]),
                        target.span,
                    ))
                }
            }
            ExprKind::Index(base, index) => {
                let base_value = self.eval(base)?;
                let index_value = self.eval(index)?;
                match base_value {
                    Value::List(items) => {
                        let position = match index_value {
                            Value::Int(v) => v,
                            _ => {
                                return Err(Trap::new(E0606, "list index must be Int", index.span));
                            }
                        };
                        let mut guard = items.borrow_mut();
                        if position < 0 || position as usize >= guard.len() {
                            return Err(Trap::new(
                                E0603,
                                format!(
                                    "list index {position} out of bounds (length {})",
                                    guard.len()
                                ),
                                target.span,
                            ));
                        }
                        guard[position as usize] = value;
                        Ok(())
                    }
                    Value::Map(map) => {
                        let key = map_key(&index_value, index.span)?;
                        map.borrow_mut().insert(key, value);
                        Ok(())
                    }
                    other => Err(Trap::new(
                        E0606,
                        format!("cannot index a {}", other.type_name()),
                        base.span,
                    )),
                }
            }
            _ => Err(Trap::new(
                E0606,
                "invalid assignment target at runtime",
                target.span,
            )),
        }
    }

    // ------------------------------------------------------------ expressions

    fn eval(&mut self, expr: &Expr) -> EvalResult {
        self.tick(expr.span)?;
        match &expr.kind {
            ExprKind::Int(v) => Ok(Value::Int(*v)),
            ExprKind::Float(v) => Ok(Value::Float(*v)),
            ExprKind::Bool(v) => Ok(Value::Bool(*v)),
            ExprKind::Str(v) => Ok(Value::str(v.clone())),
            ExprKind::Nil => Ok(Value::Nil),
            ExprKind::Interp(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        StrPart::Text(text) => out.push_str(text),
                        StrPart::Expr(inner) => {
                            let value = self.eval(inner)?;
                            out.push_str(&value.display());
                        }
                    }
                }
                Ok(Value::str(out))
            }
            ExprKind::Path(path) => self.eval_path(path, expr.span),
            ExprKind::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.eval(item)?);
                }
                Ok(Value::list(values))
            }
            ExprKind::MapLit(entries) => {
                let mut map = BTreeMap::new();
                for (key_expr, value_expr) in entries {
                    let key_value = self.eval(key_expr)?;
                    let key = map_key(&key_value, key_expr.span)?;
                    let value = self.eval(value_expr)?;
                    map.insert(key, value);
                }
                Ok(Value::Map(Rc::new(RefCell::new(map))))
            }
            ExprKind::Field(base, field, field_span) => {
                let base_value = self.eval(base)?;
                match base_value {
                    Value::Record(fields) => {
                        let guard = fields.borrow();
                        match guard.get(field) {
                            Some(value) => Ok(value.clone()),
                            None => Err(Trap::new(
                                E0606,
                                format!("record has no field `{field}`"),
                                *field_span,
                            )),
                        }
                    }
                    other => Err(Trap::new(
                        E0606,
                        format!("type `{}` has no field `{field}`", other.type_name()),
                        *field_span,
                    )),
                }
            }
            ExprKind::Index(base, index) => {
                let base_value = self.eval(base)?;
                let index_value = self.eval(index)?;
                match base_value {
                    Value::List(items) => {
                        let position = match index_value {
                            Value::Int(v) => v,
                            _ => {
                                return Err(Trap::new(E0606, "list index must be Int", index.span));
                            }
                        };
                        let guard = items.borrow();
                        if position < 0 || position as usize >= guard.len() {
                            return Err(Trap::new(
                                E0603,
                                format!(
                                    "list index {position} out of bounds (length {})",
                                    guard.len()
                                ),
                                expr.span,
                            ));
                        }
                        Ok(guard[position as usize].clone())
                    }
                    Value::Map(map) => {
                        let key = map_key(&index_value, index.span)?;
                        let guard = map.borrow();
                        match guard.get(&key) {
                            Some(value) => Ok(value.clone()),
                            None => Err(Trap::new(
                                E0604,
                                format!("map has no key {}", key.render()),
                                expr.span,
                            )
                            .help("Use `get(map, key)` when a missing key is expected.")),
                        }
                    }
                    other => Err(Trap::new(
                        E0606,
                        format!("cannot index a {}", other.type_name()),
                        base.span,
                    )),
                }
            }
            ExprKind::Call(callee, args) => self.eval_call(callee, args, expr.span),
            ExprKind::Unary(op, operand) => {
                let value = self.eval(operand)?;
                match (op, value) {
                    (UnOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
                    (UnOp::Neg, Value::Int(v)) => v
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| overflow_trap(expr.span)),
                    (UnOp::Neg, Value::Float(v)) => Ok(Value::Float(-v)),
                    (_, other) => Err(Trap::new(
                        E0606,
                        format!("operator cannot be applied to {}", other.type_name()),
                        expr.span,
                    )),
                }
            }
            ExprKind::Binary(op, lhs, rhs) => self.eval_binary(*op, lhs, rhs, expr.span),
            ExprKind::If(cond, then_block, else_block) => {
                let condition = self.eval(cond)?;
                if matches!(condition, Value::Bool(true)) {
                    self.eval_block_value(then_block)
                } else if let Some(block) = else_block {
                    self.eval_block_value(block)
                } else {
                    Ok(Value::Nil)
                }
            }
            ExprKind::Match(scrutinee, arms) => {
                let value = self.eval(scrutinee)?;
                for arm in arms {
                    self.push_scope();
                    let matched = self.match_pattern(&arm.pattern, &value);
                    let result = if matched {
                        match &arm.guard {
                            Some(guard) => {
                                let guard_value = self.eval(guard);
                                match guard_value {
                                    Ok(Value::Bool(true)) => Some(self.eval(&arm.body)),
                                    Ok(_) => None,
                                    Err(trap) => {
                                        self.pop_scope();
                                        return Err(trap);
                                    }
                                }
                            }
                            None => Some(self.eval(&arm.body)),
                        }
                    } else {
                        None
                    };
                    self.pop_scope();
                    if let Some(result) = result {
                        return result;
                    }
                }
                Err(Trap::new(
                    E0606,
                    "no match arm matched at runtime (checker should have caught this)",
                    expr.span,
                ))
            }
            ExprKind::Block(block) => self.eval_block_value(block),
            ExprKind::Try(inner) => {
                let value = self.eval(inner)?;
                match value {
                    Value::Result(true, payload) => Ok(*payload),
                    Value::Result(false, _) => Err(Trap::flow_return(value, expr.span)),
                    Value::Option(Some(payload)) => Ok(*payload),
                    Value::Option(None) => Err(Trap::flow_return(value, expr.span)),
                    _ => Err(Trap::new(
                        E0606,
                        "`?` applied to a non-Result/Option value",
                        expr.span,
                    )),
                }
            }
        }
    }

    fn eval_block_value(&mut self, block: &Block) -> EvalResult {
        self.push_scope();
        let result = self.eval_block_value_inner(block);
        self.pop_scope();
        result
    }

    fn eval_block_value_inner(&mut self, block: &Block) -> EvalResult {
        for stmt in &block.stmts {
            match self.exec_stmt(stmt)? {
                Signal::Normal => {}
                Signal::Return(value) => return Err(Trap::flow_return(value, stmt.span())),
                Signal::Break => return Err(Trap::flow_break(stmt.span())),
                Signal::Continue => return Err(Trap::flow_continue(stmt.span())),
            }
        }
        match &block.tail {
            Some(expr) => self.eval(expr),
            None => Ok(Value::Nil),
        }
    }

    fn eval_binary(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr, span: Span) -> EvalResult {
        match op {
            BinOp::And => {
                let left = self.eval(lhs)?;
                if !matches!(left, Value::Bool(true)) {
                    return Ok(Value::Bool(false));
                }
                return self.eval(rhs);
            }
            BinOp::Or => {
                let left = self.eval(lhs)?;
                if matches!(left, Value::Bool(true)) {
                    return Ok(Value::Bool(true));
                }
                return self.eval(rhs);
            }
            _ => {}
        }
        let left = self.eval(lhs)?;
        let right = self.eval(rhs)?;
        match op {
            BinOp::Eq => Ok(Value::Bool(values_equal(&left, &right, span)?)),
            BinOp::Ne => Ok(Value::Bool(!values_equal(&left, &right, span)?)),
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let ordering = compare_values(&left, &right).ok_or_else(|| {
                    Trap::new(
                        E0606,
                        format!(
                            "cannot order `{}` and `{}`",
                            left.type_name(),
                            right.type_name()
                        ),
                        span,
                    )
                })?;
                let result = match op {
                    BinOp::Lt => ordering == std::cmp::Ordering::Less,
                    BinOp::Le => ordering != std::cmp::Ordering::Greater,
                    BinOp::Gt => ordering == std::cmp::Ordering::Greater,
                    _ => ordering != std::cmp::Ordering::Less,
                };
                Ok(Value::Bool(result))
            }
            BinOp::Add => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_add(*b)
                    .map(Value::Int)
                    .ok_or_else(|| overflow_trap(span)),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a + b)),
                (Value::Str(a), Value::Str(b)) => {
                    let mut combined = (**a).clone();
                    combined.push_str(b);
                    Ok(Value::str(combined))
                }
                (Value::List(a), Value::List(b)) => {
                    let mut combined = a.borrow().clone();
                    combined.extend(b.borrow().iter().cloned());
                    Ok(Value::list(combined))
                }
                _ => Err(binop_type_trap(op, &left, &right, span)),
            },
            BinOp::Sub => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_sub(*b)
                    .map(Value::Int)
                    .ok_or_else(|| overflow_trap(span)),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a - b)),
                _ => Err(binop_type_trap(op, &left, &right, span)),
            },
            BinOp::Mul => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_mul(*b)
                    .map(Value::Int)
                    .ok_or_else(|| overflow_trap(span)),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a * b)),
                _ => Err(binop_type_trap(op, &left, &right, span)),
            },
            BinOp::Div => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => {
                    if *b == 0 {
                        return Err(div_zero_trap(span));
                    }
                    a.checked_div(*b)
                        .map(Value::Int)
                        .ok_or_else(|| overflow_trap(span))
                }
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a / b)),
                _ => Err(binop_type_trap(op, &left, &right, span)),
            },
            BinOp::Rem => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => {
                    if *b == 0 {
                        return Err(div_zero_trap(span));
                    }
                    a.checked_rem(*b)
                        .map(Value::Int)
                        .ok_or_else(|| overflow_trap(span))
                }
                _ => Err(binop_type_trap(op, &left, &right, span)),
            },
            BinOp::And | BinOp::Or => unreachable!("handled above"),
        }
    }

    fn eval_path(&mut self, path: &[String], span: Span) -> EvalResult {
        if path.is_empty() {
            return Ok(Value::Nil);
        }
        if path.len() == 1 {
            let name = &path[0];
            if let Some(value) = self.lookup(name) {
                return Ok(value);
            }
            if name.as_str() == "None" {
                return Ok(Value::Option(None));
            }
            return Err(Trap::new(
                E0606,
                format!("unknown name `{name}` at runtime"),
                span,
            ));
        }
        // Dotted: variable field chain first, then enum/Option namespaces.
        if let Some(mut value) = self.lookup(&path[0]) {
            for field in &path[1..] {
                value = match value {
                    Value::Record(fields) => {
                        let guard = fields.borrow();
                        match guard.get(field) {
                            Some(inner) => inner.clone(),
                            None => {
                                return Err(Trap::new(
                                    E0606,
                                    format!("record has no field `{field}`"),
                                    span,
                                ));
                            }
                        }
                    }
                    other => {
                        return Err(Trap::new(
                            E0606,
                            format!("type `{}` has no field `{field}`", other.type_name()),
                            span,
                        ));
                    }
                };
            }
            return Ok(value);
        }
        if path.len() == 2 {
            match path[0].as_str() {
                "Option" if path[1] == "None" => return Ok(Value::Option(None)),
                _ => {}
            }
            if self.checked.enums.contains_key(&path[0]) {
                return Ok(Value::Enum {
                    enum_name: path[0].clone(),
                    variant: path[1].clone(),
                    payload: Vec::new(),
                });
            }
        }
        Err(Trap::new(
            E0606,
            format!("unknown path `{}` at runtime", path.join(".")),
            span,
        ))
    }

    fn eval_call(&mut self, callee: &Expr, args: &[Arg], span: Span) -> EvalResult {
        let ExprKind::Path(path) = &callee.kind else {
            return Err(Trap::new(
                E0606,
                "expression is not callable at runtime",
                callee.span,
            ));
        };
        if path.len() == 1 {
            let name = path[0].clone();
            if is_builtin(&name) {
                return self.eval_builtin(&name, args, span);
            }
            if self.functions.contains_key(&name) {
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(self.eval(&arg.value)?);
                }
                return self.call_function(&name, values, span);
            }
            match name.as_str() {
                "Some" => {
                    let value = self.eval_single(args, span)?;
                    return Ok(Value::Option(Some(Box::new(value))));
                }
                "Ok" => {
                    let value = self.eval_single(args, span)?;
                    return Ok(Value::Result(true, Box::new(value)));
                }
                "Err" => {
                    let value = self.eval_single(args, span)?;
                    return Ok(Value::Result(false, Box::new(value)));
                }
                _ => {}
            }
            if let Some(ty) = self.checked.aliases.get(&name)
                && matches!(ty, crate::types::Type::Record(_))
            {
                let mut fields = BTreeMap::new();
                for arg in args {
                    let field = arg.name.clone().ok_or_else(|| {
                        Trap::new(
                            E0606,
                            "record constructor requires named arguments",
                            arg.value.span,
                        )
                    })?;
                    fields.insert(field, self.eval(&arg.value)?);
                }
                return Ok(Value::Record(Rc::new(RefCell::new(fields))));
            }
            return Err(Trap::new(
                E0606,
                format!("unknown function `{name}` at runtime"),
                span,
            ));
        }
        if path.len() == 2 {
            match (path[0].as_str(), path[1].as_str()) {
                ("Option", "None") => return Ok(Value::Option(None)),
                ("Option", "Some") => {
                    let value = self.eval_single(args, span)?;
                    return Ok(Value::Option(Some(Box::new(value))));
                }
                ("Result", "Ok") => {
                    let value = self.eval_single(args, span)?;
                    return Ok(Value::Result(true, Box::new(value)));
                }
                ("Result", "Err") => {
                    let value = self.eval_single(args, span)?;
                    return Ok(Value::Result(false, Box::new(value)));
                }
                _ => {}
            }
            if self.checked.enums.contains_key(&path[0]) {
                let mut payload = Vec::with_capacity(args.len());
                for arg in args {
                    payload.push(self.eval(&arg.value)?);
                }
                return Ok(Value::Enum {
                    enum_name: path[0].clone(),
                    variant: path[1].clone(),
                    payload,
                });
            }
        }
        Err(Trap::new(
            E0606,
            format!("unknown callable `{}` at runtime", path.join(".")),
            span,
        ))
    }

    fn eval_single(&mut self, args: &[Arg], span: Span) -> EvalResult {
        match args.first() {
            Some(arg) => self.eval(&arg.value),
            None => Err(Trap::new(E0606, "constructor requires an argument", span)),
        }
    }

    fn call_function(&mut self, name: &str, arg_values: Vec<Value>, span: Span) -> EvalResult {
        let decl = *self
            .functions
            .get(name)
            .ok_or_else(|| Trap::new(E0606, format!("unknown function `{name}`"), span))?;
        if self.depth >= self.policy.max_depth {
            return Err(Trap::new(
                E0702,
                format!("maximum call depth ({}) exceeded", self.policy.max_depth),
                span,
            ));
        }
        self.depth += 1;
        let result = self.call_function_inner(decl, arg_values, span);
        self.depth -= 1;
        result
    }

    fn call_function_inner(
        &mut self,
        decl: &FnDecl,
        arg_values: Vec<Value>,
        span: Span,
    ) -> EvalResult {
        self.push_scope();
        for (param, value) in decl.params.iter().zip(arg_values) {
            self.bind(&param.name, value);
        }
        // Preconditions.
        for condition in &decl.requires {
            let checked_value = self.eval(condition);
            match checked_value {
                Ok(Value::Bool(true)) => {}
                Ok(_) => {
                    self.pop_scope();
                    return Err(Trap::new(
                        E0501,
                        format!("`requires` of `{}` evaluated to false", decl.name),
                        condition.span,
                    ));
                }
                Err(trap) => {
                    self.pop_scope();
                    return Err(trap);
                }
            }
        }
        // Body. `return` signals and `?` propagations arrive as traps.
        let body_result = self.exec_block_as_function(&decl.body);
        let value = match body_result {
            Ok(value) => value,
            Err(trap) => match trap.flow.clone().map(|f| *f) {
                Some(Flow::Return(value)) => value,
                Some(_) => {
                    self.pop_scope();
                    return Err(Trap::new(
                        E0606,
                        "loop control escaped its function",
                        trap.span.unwrap_or(span),
                    ));
                }
                None => {
                    self.pop_scope();
                    return Err(trap);
                }
            },
        };
        let _ = span;
        // Postconditions see `result`.
        if !decl.ensures.is_empty() {
            self.bind("result", value.clone());
            for condition in &decl.ensures {
                match self.eval(condition) {
                    Ok(Value::Bool(true)) => {}
                    Ok(_) => {
                        self.pop_scope();
                        return Err(Trap::new(
                            E0502,
                            format!("`ensures` of `{}` evaluated to false", decl.name),
                            condition.span,
                        ));
                    }
                    Err(trap) => {
                        self.pop_scope();
                        return Err(trap);
                    }
                }
            }
        }
        self.pop_scope();
        Ok(value)
    }

    fn exec_block_as_function(&mut self, block: &Block) -> EvalResult {
        // The function body block itself introduces no extra scope beyond the
        // parameter frame already pushed (checker modeled it the same way).
        for stmt in &block.stmts {
            match self.exec_stmt(stmt)? {
                Signal::Normal => {}
                Signal::Return(value) => return Err(Trap::flow_return(value, stmt.span())),
                Signal::Break => {
                    return Err(Trap::new(
                        E0606,
                        "`break` outside a loop at runtime",
                        stmt.span(),
                    ));
                }
                Signal::Continue => {
                    return Err(Trap::new(
                        E0606,
                        "`continue` outside a loop at runtime",
                        stmt.span(),
                    ));
                }
            }
        }
        match &block.tail {
            Some(expr) => self.eval(expr),
            None => Ok(Value::Nil),
        }
    }

    fn match_pattern(&mut self, pattern: &Pattern, value: &Value) -> bool {
        match pattern {
            Pattern::Wild(_) => true,
            Pattern::Bind(name, _) => {
                self.bind(name, value.clone());
                true
            }
            Pattern::Int(expected, _) => matches!(value, Value::Int(actual) if actual == expected),
            Pattern::Float(expected, _) => {
                matches!(value, Value::Float(actual) if actual == expected)
            }
            Pattern::Str(expected, _) => {
                matches!(value, Value::Str(actual) if &**actual == expected)
            }
            Pattern::Bool(expected, _) => {
                matches!(value, Value::Bool(actual) if actual == expected)
            }
            Pattern::Nil(_) => matches!(value, Value::Nil),
            Pattern::Variant { path, args, .. } => {
                let last = path.last().map(String::as_str).unwrap_or("");
                match value {
                    Value::Option(Some(inner)) if last == "Some" => {
                        args.len() == 1 && self.match_pattern(&args[0], inner)
                    }
                    Value::Option(None) => last == "None" && args.is_empty(),
                    Value::Result(true, inner) if last == "Ok" => {
                        args.len() == 1 && self.match_pattern(&args[0], inner)
                    }
                    Value::Result(false, inner) if last == "Err" => {
                        args.len() == 1 && self.match_pattern(&args[0], inner)
                    }
                    Value::Enum {
                        variant, payload, ..
                    } => {
                        if variant.as_str() != last || payload.len() != args.len() {
                            return false;
                        }
                        // Bind sub-patterns only if every one matches: use a
                        // scratch frame so a late mismatch cannot leak binds.
                        self.push_scope();
                        let ok = payload
                            .iter()
                            .zip(args.iter())
                            .all(|(item, sub)| self.match_pattern(sub, item));
                        if ok {
                            let frame = self.env.pop().unwrap_or_default();
                            if let Some(target) = self.env.last_mut() {
                                target.extend(frame);
                            }
                            true
                        } else {
                            self.pop_scope();
                            false
                        }
                    }
                    _ => false,
                }
            }
        }
    }

    fn next_rand(&mut self) -> u64 {
        // xorshift64*: deterministic across runs for a given seed.
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    // --------------------------------------------------------------- builtins

    fn eval_builtin(&mut self, name: &str, args: &[Arg], span: Span) -> EvalResult {
        // Effect gates fire before argument evaluation would be surprising;
        // evaluate arguments first is also fine because effectful arguments
        // gate themselves. Gate first for a clear E0401.
        match name {
            "print" => self.require_effect("io", span)?,
            "clock_ms" => self.require_effect("time", span)?,
            "rand_int" => self.require_effect("rand", span)?,
            "read_file" | "write_file" => self.require_effect("fs", span)?,
            _ => {}
        }
        let mut values: Vec<Value> = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.eval(&arg.value)?);
        }
        let arg = |index: usize| -> &Value { values.get(index).unwrap_or(&Value::Nil) };
        match name {
            "print" => {
                self.output.push_str(&arg(0).display());
                self.output.push('\n');
                Ok(Value::Nil)
            }
            "str" => Ok(Value::str(arg(0).display())),
            "type_of" => Ok(Value::str(value_type_label(arg(0)))),
            "len" => match arg(0) {
                Value::Str(s) => Ok(Value::Int(s.chars().count() as i64)),
                Value::List(items) => Ok(Value::Int(items.borrow().len() as i64)),
                Value::Map(map) => Ok(Value::Int(map.borrow().len() as i64)),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "push" => match arg(0) {
                Value::List(items) => {
                    items.borrow_mut().push(arg(1).clone());
                    Ok(Value::Nil)
                }
                other => Err(builtin_type_trap(name, other, span)),
            },
            "pop" => match arg(0) {
                Value::List(items) => Ok(pop_value(items)),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "get" => match arg(0) {
                Value::Map(map) => {
                    let key = map_key(arg(1), args[1].value.span)?;
                    Ok(Value::Option(map.borrow().get(&key).cloned().map(Box::new)))
                }
                other => Err(builtin_type_trap(name, other, span)),
            },
            "set" => match arg(0) {
                Value::Map(map) => {
                    let key = map_key(arg(1), args[1].value.span)?;
                    map.borrow_mut().insert(key, arg(2).clone());
                    Ok(Value::Nil)
                }
                other => Err(builtin_type_trap(name, other, span)),
            },
            "keys" => match arg(0) {
                Value::Map(map) => {
                    let keys: Vec<Value> = map
                        .borrow()
                        .keys()
                        .map(|key| match key {
                            MapKey::Bool(b) => Value::Bool(*b),
                            MapKey::Int(v) => Value::Int(*v),
                            MapKey::Str(s) => Value::str(s.clone()),
                        })
                        .collect();
                    Ok(Value::list(keys))
                }
                other => Err(builtin_type_trap(name, other, span)),
            },
            "has" => match arg(0) {
                Value::Map(map) => {
                    let key = map_key(arg(1), args[1].value.span)?;
                    Ok(Value::Bool(map.borrow().contains_key(&key)))
                }
                other => Err(builtin_type_trap(name, other, span)),
            },
            "join" => match (arg(0), arg(1)) {
                (Value::List(items), Value::Str(separator)) => {
                    let parts: Vec<String> = items
                        .borrow()
                        .iter()
                        .map(|item| match item {
                            Value::Str(s) => (**s).clone(),
                            other => other.display(),
                        })
                        .collect();
                    Ok(Value::str(parts.join(separator)))
                }
                (other, _) => Err(builtin_type_trap(name, other, span)),
            },
            "split" => match (arg(0), arg(1)) {
                (Value::Str(text), Value::Str(separator)) => {
                    let parts: Vec<Value> = if separator.is_empty() {
                        text.chars().map(|c| Value::str(c.to_string())).collect()
                    } else {
                        text.split(separator.as_str())
                            .map(|piece| Value::str(piece.to_string()))
                            .collect()
                    };
                    Ok(Value::list(parts))
                }
                (other, _) => Err(builtin_type_trap(name, other, span)),
            },
            "trim" => match arg(0) {
                Value::Str(s) => Ok(Value::str(s.trim().to_string())),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "contains" => str_predicate(name, arg(0), arg(1), span),
            "starts_with" => str_predicate(name, arg(0), arg(1), span),
            "ends_with" => str_predicate(name, arg(0), arg(1), span),
            "chars" => match arg(0) {
                Value::Str(s) => Ok(Value::list(
                    s.chars().map(|c| Value::str(c.to_string())).collect(),
                )),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "parse_int" => match arg(0) {
                Value::Str(s) => Ok(Value::Option(
                    s.trim()
                        .parse::<i64>()
                        .ok()
                        .map(|v| Box::new(Value::Int(v))),
                )),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "parse_float" => match arg(0) {
                Value::Str(s) => Ok(Value::Option(
                    s.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .map(|v| Box::new(Value::Float(v))),
                )),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "abs" => match arg(0) {
                Value::Int(v) => v
                    .checked_abs()
                    .map(Value::Int)
                    .ok_or_else(|| overflow_trap(span)),
                Value::Float(v) => Ok(Value::Float(v.abs())),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "min" | "max" => {
                let order = compare_values(arg(0), arg(1)).ok_or_else(|| {
                    Trap::new(
                        E0606,
                        format!("`{name}` cannot compare its arguments"),
                        span,
                    )
                })?;
                let pick_first = if name == "min" {
                    order != std::cmp::Ordering::Greater
                } else {
                    order != std::cmp::Ordering::Less
                };
                Ok(if pick_first {
                    arg(0).clone()
                } else {
                    arg(1).clone()
                })
            }
            "range" => match (arg(0), arg(1)) {
                (Value::Int(start), Value::Int(end)) => {
                    let mut items = Vec::new();
                    let mut current = *start;
                    while current < *end {
                        items.push(Value::Int(current));
                        match current.checked_add(1) {
                            Some(next) => current = next,
                            None => break,
                        }
                        self.tick(span)?;
                    }
                    Ok(Value::list(items))
                }
                (other, _) => Err(builtin_type_trap(name, other, span)),
            },
            "assert" => match arg(0) {
                Value::Bool(true) => Ok(Value::Nil),
                Value::Bool(false) => Err(Trap::new(E0503, "assertion failed", span)),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "assert_eq" => {
                if values_equal(arg(0), arg(1), span)? {
                    Ok(Value::Nil)
                } else {
                    Err(Trap::new(
                        E0503,
                        format!("assertion failed: {} != {}", arg(0).debug(), arg(1).debug()),
                        span,
                    ))
                }
            }
            "panic" => Err(Trap::new(
                E0605,
                match arg(0) {
                    Value::Str(s) => (**s).clone(),
                    other => other.display(),
                },
                span,
            )),
            "float" => match arg(0) {
                Value::Int(v) => Ok(Value::Float(*v as f64)),
                Value::Float(v) => Ok(Value::Float(*v)),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "int" => match arg(0) {
                Value::Float(v) => {
                    if v.is_finite() && *v >= i64::MIN as f64 && *v <= i64::MAX as f64 {
                        Ok(Value::Int(*v as i64))
                    } else {
                        Err(Trap::new(
                            E0601,
                            format!("float {v} is outside the Int range"),
                            span,
                        ))
                    }
                }
                Value::Int(v) => Ok(Value::Int(*v)),
                other => Err(builtin_type_trap(name, other, span)),
            },
            "clock_ms" => {
                let millis = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                Ok(Value::Int(millis))
            }
            "rand_int" => match (arg(0), arg(1)) {
                (Value::Int(low), Value::Int(high)) => {
                    if high <= low {
                        return Err(Trap::new(
                            E0606,
                            format!("`rand_int` requires low < high, found [{low}, {high})"),
                            span,
                        ));
                    }
                    let span_width = (*high as i128 - *low as i128) as u64;
                    let offset = (self.next_rand() % span_width) as i64;
                    Ok(Value::Int(low + offset))
                }
                (other, _) => Err(builtin_type_trap(name, other, span)),
            },
            "read_file" => match arg(0) {
                Value::Str(path) => match self.open_under_root(path, span, false) {
                    Ok(mut file) => {
                        let mut contents = String::new();
                        match file.read_to_string(&mut contents) {
                            Ok(_) => Ok(Value::Result(true, Box::new(Value::str(contents)))),
                            Err(error) => Ok(Value::Result(
                                false,
                                Box::new(Value::str(format!("{error}"))),
                            )),
                        }
                    }
                    Err(FsOpenError::Escape(trap)) => Err(trap),
                    Err(FsOpenError::Io(error)) => Ok(Value::Result(
                        false,
                        Box::new(Value::str(format!("{error}"))),
                    )),
                },
                other => Err(builtin_type_trap(name, other, span)),
            },
            "write_file" => match (arg(0), arg(1)) {
                (Value::Str(path), Value::Str(contents)) => {
                    match self.open_under_root(path, span, true) {
                        Ok(mut file) => match file.write_all(contents.as_bytes()) {
                            Ok(()) => Ok(Value::Result(true, Box::new(Value::Nil))),
                            Err(error) => Ok(Value::Result(
                                false,
                                Box::new(Value::str(format!("{error}"))),
                            )),
                        },
                        Err(FsOpenError::Escape(trap)) => Err(trap),
                        Err(FsOpenError::Io(error)) => Ok(Value::Result(
                            false,
                            Box::new(Value::str(format!("{error}"))),
                        )),
                    }
                }
                (other, _) => Err(builtin_type_trap(name, other, span)),
            },
            _ => Err(Trap::new(E0606, format!("unknown builtin `{name}`"), span)),
        }
    }
}

fn pop_value(items: &Rc<RefCell<Vec<Value>>>) -> Value {
    match items.borrow_mut().pop() {
        Some(value) => Value::Option(Some(Box::new(value))),
        None => Value::Option(None),
    }
}

fn value_type_label(value: &Value) -> String {
    match value {
        Value::Enum { enum_name, .. } => enum_name.clone(),
        Value::List(items) => match items.borrow().first() {
            Some(first) => format!("List<{}>", value_type_label(first)),
            None => "List".to_string(),
        },
        _ => value.type_name().to_string(),
    }
}

fn str_predicate(name: &str, haystack: &Value, needle: &Value, span: Span) -> EvalResult {
    match (haystack, needle) {
        (Value::Str(text), Value::Str(part)) => {
            let result = match name {
                "contains" => text.contains(part.as_str()),
                "starts_with" => text.starts_with(part.as_str()),
                _ => text.ends_with(part.as_str()),
            };
            Ok(Value::Bool(result))
        }
        (other, _) => Err(builtin_type_trap(name, other, span)),
    }
}

fn compare_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Str(x), Value::Str(y)) => Some((**x).cmp(y)),
        _ => None,
    }
}

fn map_key(value: &Value, span: Span) -> Result<MapKey, Trap> {
    match value {
        Value::Bool(b) => Ok(MapKey::Bool(*b)),
        Value::Int(v) => Ok(MapKey::Int(*v)),
        Value::Str(s) => Ok(MapKey::Str((**s).clone())),
        other => Err(Trap::new(
            E0312,
            format!("{} cannot be a map key", other.type_name()),
            span,
        )),
    }
}

fn overflow_trap(span: Span) -> Trap {
    Trap::new(E0601, "integer overflow", span)
        .help("Magilingua never wraps silently; restructure the computation or use Float.")
}

fn div_zero_trap(span: Span) -> Trap {
    Trap::new(E0602, "division by zero", span)
}

fn binop_type_trap(op: BinOp, left: &Value, right: &Value, span: Span) -> Trap {
    Trap::new(
        E0606,
        format!(
            "operator `{}` cannot combine `{}` and `{}`",
            op.symbol(),
            left.type_name(),
            right.type_name()
        ),
        span,
    )
}

fn builtin_type_trap(name: &str, value: &Value, span: Span) -> Trap {
    Trap::new(
        E0606,
        format!("`{name}` cannot be applied to a {}", value.type_name()),
        span,
    )
}

fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "print"
            | "str"
            | "type_of"
            | "len"
            | "push"
            | "pop"
            | "get"
            | "set"
            | "keys"
            | "has"
            | "join"
            | "split"
            | "trim"
            | "contains"
            | "starts_with"
            | "ends_with"
            | "chars"
            | "parse_int"
            | "parse_float"
            | "abs"
            | "min"
            | "max"
            | "range"
            | "assert"
            | "assert_eq"
            | "panic"
            | "float"
            | "int"
            | "clock_ms"
            | "rand_int"
            | "read_file"
            | "write_file"
    )
}

// `?` propagation and `return` travel through the same channel as traps so
// expression evaluation stays simple; `call_function_inner` unwraps them and
// still runs postconditions on the propagated value.
impl Trap {
    fn flow_return(value: Value, span: Span) -> Trap {
        Trap {
            code: "__return__".to_string(),
            message: String::new(),
            span: Some(span),
            help: None,
            flow: Some(Box::new(Flow::Return(value))),
        }
    }

    fn flow_break(span: Span) -> Trap {
        Trap {
            code: "__break__".to_string(),
            message: String::new(),
            span: Some(span),
            help: None,
            flow: Some(Box::new(Flow::Break)),
        }
    }

    fn flow_continue(span: Span) -> Trap {
        Trap {
            code: "__continue__".to_string(),
            message: String::new(),
            span: Some(span),
            help: None,
            flow: Some(Box::new(Flow::Continue)),
        }
    }

    pub fn flow_value(&self) -> Option<Value> {
        match self.flow.as_deref() {
            Some(Flow::Return(value)) => Some(value.clone()),
            _ => None,
        }
    }
}
