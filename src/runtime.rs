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
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ast::*;
use crate::builtins::Builtin;
use crate::diag::{
    Diagnostic, E0208, E0301, E0308, E0312, E0401, E0501, E0502, E0503, E0601, E0602, E0603, E0604,
    E0605, E0606, E0607, E0608, E0609, E0610, E0611, E0612, E0701, E0702, E0704, E0705,
};
use crate::fs_sandbox::{FsOpenError, open_under_root};
use crate::span::Span;
use crate::types::{Checked, Effect};

/// Execution engine selection. `Tree` is the reference interpreter
/// (default); `Vm` is the bytecode VM with identical checker,
/// policy, charges, and trap codes/messages (step-budget trap
/// *points* may differ: the VM ticks per instruction, the tree
/// walker per expression/statement evaluation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Engine {
    #[default]
    Tree,
    Vm,
    /// AOT native backend: compiles the checked program (bounded
    /// subset) to a self-contained Rust binary via `rustc` and
    /// runs it as a subprocess. Programs outside the subset
    /// fail closed with E0705.
    Native,
}

/// Host-provided services: the host effects seam.
///
/// The default (`None` in [`Policy::host_effects`]) is the
/// built-in sandbox: paths are confined component-by-component
/// under `Policy::fs_root` (see `fs_sandbox`). A host embedding
/// Magilingua as a library (e.g. an agent runtime) may instead
/// supply its own implementation — an in-memory filesystem, an
/// audited/checkpointed store, a remote service — and Magilingua
/// code still cannot name an ungranted capability: every
/// `read_file`/`write_file` passes the same `fs` effect gate
/// before the host is consulted, and host errors surface as
/// `Result.Err` values exactly like sandbox I/O errors. Host
/// implementations are trusted code: confining paths is their
/// responsibility (the sandbox default does it for them). The
/// seam is held via `Rc`, so a `Policy` carrying a host is
/// `!Send`/`!Sync` — both engines are single-threaded
/// (`Rc`/`RefCell` throughout) regardless; switch the seam to
/// `Arc<dyn HostEffects + Send + Sync>` when a host first needs
/// to move a policy across threads.
///
/// The same gating discipline extends per-effect to `time` and
/// `rand`: [`clock_ms`](HostEffects::clock_ms) and
/// [`next_u64`](HostEffects::next_u64) let a host supply a
/// (virtual) clock or an entropy stream, behind the `time` /
/// `rand` effect gates. Returning `None` from either keeps the
/// core behavior for that effect — system time, or the seeded
/// xorshift64* stream — so a filesystem-only host changes
/// nothing about determinism. A host that supplies values opts
/// the run out of per-seed determinism for that effect; that is
/// the host's explicit choice, never the program's. The native
/// engine cannot consult a library host at all: a configured
/// `host_effects` fails closed E0705 there, exactly as for `fs`.
pub trait HostEffects: std::fmt::Debug {
    fn read_file(&self, path: &str) -> Result<String, String>;
    fn write_file(&self, path: &str, contents: &str) -> Result<(), String>;

    /// Host clock backing `clock_ms`: `Some(millis)` is returned
    /// to the program verbatim (the host owns the value's meaning
    /// and range; hosts are trusted code). `None` (the default)
    /// keeps the core system-time clock. Consulted only after
    /// the `time` effect gate passes.
    fn clock_ms(&self) -> Option<i64> {
        None
    }

    /// Host entropy stream backing `rand_int`: each `Some(word)`
    /// replaces one core xorshift64* step, and `rand_int` applies
    /// the same range mapping to host words as to core words.
    /// `None` (the default) keeps the seeded core stream, so
    /// per-seed determinism holds. Consulted only after the
    /// `rand` effect gate passes.
    fn next_u64(&self) -> Option<u64> {
        None
    }
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub engine: Engine,
    pub allowed_effects: BTreeSet<Effect>,
    pub fs_root: PathBuf,
    /// Optional host services (see [`HostEffects`]);
    /// `None` selects the built-in `fs_root` sandbox and the
    /// core clock/PRNG.
    pub host_effects: Option<Rc<dyn HostEffects>>,
    pub max_steps: u64,
    pub max_depth: usize,
    pub max_alloc_bytes: u64,
    pub seed: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            engine: Engine::Tree,
            allowed_effects: [Effect::Io].into_iter().collect(),
            fs_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            max_steps: 5_000_000,
            max_depth: 256,
            max_alloc_bytes: 268_435_456,
            seed: 0x5eed_1234_5678_9abc,
            host_effects: None,
        }
    }
}

/// The single control channel for execution: ordinary failures are
/// traps; `return`/`break`/`continue` and `?`-propagation travel the
/// same channel as `Return`, unwrapped only where the construct that
/// owns them sits (function body, loop body). One channel, one block
/// executor — no sentinel codes, no conversions between spellings.
#[derive(Clone, Debug)]
pub enum Control {
    Trap(Trap),
    Return(Value),
    Break,
    Continue,
}

impl From<Trap> for Control {
    fn from(trap: Trap) -> Control {
        Control::Trap(trap)
    }
}

/// Collapse a control outcome that has escaped its owner (a whole
/// program or test run) into the trap reported to the host.
pub(crate) fn control_into_trap(control: Control, span: Span) -> Trap {
    match control {
        Control::Trap(trap) => trap,
        Control::Return(_) => Trap::new(E0608, "return escaped its function", span),
        Control::Break => Trap::new(E0608, "`break` outside a loop", span),
        Control::Continue => Trap::new(E0608, "`continue` outside a loop", span),
    }
}

#[derive(Clone, Debug)]
pub struct Trap {
    pub code: String,
    pub message: String,
    pub span: Option<Span>,
    pub help: Option<String>,
}

impl Trap {
    pub(crate) fn new(code: &str, message: impl Into<String>, span: Span) -> Trap {
        Trap {
            code: code.to_string(),
            message: message.into(),
            span: Some(span),
            help: None,
        }
    }

    pub(crate) fn help(mut self, help: impl Into<String>) -> Trap {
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
    pub(crate) fn render(&self) -> String {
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
        // Rc-wrapped like every other container: cloning an enum
        // value (variable reads, push, set) bumps pointers instead
        // of deep-copying the payload — the outlier whose clone
        // retained ~12KB per push while charged at 24 bytes.
        enum_name: Rc<str>,
        variant: Rc<str>,
        payload: Rc<Vec<Value>>,
    },
    /// A JSON value tree (see `JsonValue`): produced by
    /// `parse_json` only; immutable, structurally compared,
    /// rendered as canonical JSON text.
    Json(Rc<JsonValue>),
    /// A closure value: the lambda declaration, the locals
    /// captured by value at creation (innermost binding per
    /// name; globals are resolved by name at call time and
    /// are not captured), and — for VM-created closures —
    /// the compiled lambda index (`vm_index`; unused by the
    /// tree walker). Identity for equality is the
    /// declaration span (the creation site) plus capture
    /// values.
    Fn {
        decl: Rc<LambdaDecl>,
        captures: Rc<BTreeMap<String, Value>>,
        vm_index: usize,
    },
}

/// A JSON tree: the payload of `Value::Json`. Immutable and
/// Rc-shared per node. Numbers keep the addressed type: a
/// lexeme with fraction/exponent (or an integer lexeme beyond
/// `i64`) is a `Float`, a plain in-range integer lexeme an
/// `Int`. Object keys are sorted (`BTreeMap`); duplicate keys
/// in the input keep the last value.
#[derive(Clone, Debug)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<String>),
    List(Vec<Rc<JsonValue>>),
    Map(Rc<BTreeMap<String, Rc<JsonValue>>>),
}

/// Maximum nesting depth accepted by `parse_json` for arrays
/// and objects (mirrors the render/equality depth bound).
pub(crate) const MAX_JSON_DEPTH: usize = 512;
/// Maximum number of values (nodes) accepted by `parse_json`.
pub(crate) const MAX_JSON_NODES: usize = 100_000;

/// A parse failure: a message for the `Result.Err` arm, or a
/// budget trap that must propagate instead.
pub(crate) enum JsonFail {
    Message(String),
    Trap(Control),
}

struct JsonParser<'a, H: BuiltinHost> {
    host: &'a mut H,
    span: Span,
    bytes: &'a [u8],
    pos: usize,
    nodes: usize,
}

impl<H: BuiltinHost> JsonParser<'_, H> {
    fn err(&self, detail: &str) -> JsonFail {
        JsonFail::Message(format!("json: {detail} at offset {}", self.pos))
    }

    fn tick_node(&mut self) -> Result<(), JsonFail> {
        self.nodes += 1;
        if self.nodes > MAX_JSON_NODES {
            return Err(self.err("too many values"));
        }
        self.host.tick(self.span).map_err(JsonFail::Trap)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Rc<JsonValue>, JsonFail> {
        self.tick_node()?;
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => Ok(Rc::new(JsonValue::Str(Rc::new(self.parse_string()?)))),
            Some(b't') => self.parse_literal("true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_literal("false", JsonValue::Bool(false)),
            Some(b'n') => self.parse_literal("null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(self.err("expected value")),
        }
    }

    fn parse_literal(&mut self, word: &str, value: JsonValue) -> Result<Rc<JsonValue>, JsonFail> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(Rc::new(value))
        } else {
            Err(self.err("invalid literal"))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Rc<JsonValue>, JsonFail> {
        if depth >= MAX_JSON_DEPTH {
            return Err(self.err("nesting too deep"));
        }
        self.pos += 1; // consume '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Rc::new(JsonValue::List(items)));
        }
        loop {
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Rc::new(JsonValue::List(items)));
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<Rc<JsonValue>, JsonFail> {
        if depth >= MAX_JSON_DEPTH {
            return Err(self.err("nesting too deep"));
        }
        self.pos += 1; // consume '{'
        let mut map: BTreeMap<String, Rc<JsonValue>> = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Rc::new(JsonValue::Map(Rc::new(map))));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected object key"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':'"));
            }
            self.pos += 1;
            let value = self.parse_value(depth + 1)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Rc::new(JsonValue::Map(Rc::new(map))));
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, JsonFail> {
        self.pos += 1; // consume opening quote
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                return Err(self.err("unterminated string"));
            };
            match b {
                b'"' => {
                    self.pos += 1;
                    break;
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let cp = self.parse_hex4()?;
                            let ch = if (0xD800..0xDC00).contains(&cp) {
                                // High surrogate: a low surrogate must follow.
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let lo = self.parse_hex4()?;
                                    if !(0xDC00..0xE000).contains(&lo) {
                                        return Err(self.err("invalid surrogate pair"));
                                    }
                                    let c = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                    char::from_u32(c)
                                        .ok_or_else(|| self.err("invalid unicode escape"))?
                                } else {
                                    return Err(self.err("unpaired surrogate"));
                                }
                            } else if (0xDC00..0xE000).contains(&cp) {
                                return Err(self.err("unpaired surrogate"));
                            } else {
                                char::from_u32(cp)
                                    .ok_or_else(|| self.err("invalid unicode escape"))?
                            };
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return Err(self.err("invalid escape")),
                    }
                }
                0x00..=0x1F => return Err(self.err("unescaped control character in string")),
                _ => {
                    out.push(b);
                    self.pos += 1;
                }
            }
        }
        String::from_utf8(out).map_err(|_| self.err("invalid utf-8 in string"))
    }

    fn parse_hex4(&mut self) -> Result<u32, JsonFail> {
        let mut value: u32 = 0;
        for _ in 0..4 {
            let Some(b) = self.peek() else {
                return Err(self.err("unterminated unicode escape"));
            };
            let digit = match b {
                b'0'..=b'9' => u32::from(b - b'0'),
                b'a'..=b'f' => u32::from(b - b'a') + 10,
                b'A'..=b'F' => u32::from(b - b'A') + 10,
                _ => return Err(self.err("invalid unicode escape")),
            };
            value = value * 16 + digit;
            self.pos += 1;
        }
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<Rc<JsonValue>, JsonFail> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("invalid number"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        // The consumed slice is ASCII by construction.
        let lexeme = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| self.err("invalid number"))?;
        if !is_float && let Ok(v) = lexeme.parse::<i64>() {
            return Ok(Rc::new(JsonValue::Int(v)));
        }
        match lexeme.parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(Rc::new(JsonValue::Float(v))),
            _ => Err(self.err("number out of range")),
        }
    }
}

/// Parse `text` as one JSON document (trailing non-whitespace
/// is an error). Each value ticks the host once.
pub(crate) fn parse_json_document<H: BuiltinHost>(
    host: &mut H,
    text: &str,
    span: Span,
) -> Result<Rc<JsonValue>, JsonFail> {
    let mut parser = JsonParser {
        host,
        span,
        bytes: text.as_bytes(),
        pos: 0,
        nodes: 0,
    };
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(parser.err("trailing characters"));
    }
    Ok(value)
}

/// Append the JSON string literal for `s` (quoted, escaped) to `out`.
pub(crate) fn json_escape_into(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Canonical JSON text for `j`: compact separators, object keys
/// in sorted order, strings escaped. Floats render via
/// `format_float`.
pub(crate) fn json_emit(j: &JsonValue, out: &mut String) {
    match j {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Int(v) => out.push_str(&v.to_string()),
        JsonValue::Float(v) => out.push_str(&format_float(*v)),
        JsonValue::Str(s) => json_escape_into(s, out),
        JsonValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_emit(item, out);
            }
            out.push(']');
        }
        JsonValue::Map(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_escape_into(k, out);
                out.push(':');
                json_emit(v, out);
            }
            out.push('}');
        }
    }
}

/// Nesting depth of a JSON tree: scalars 0, each array/object
/// level adds 1. Parser-produced trees are ≤ `MAX_JSON_DEPTH`;
/// constructors enforce the same bound so built trees stay
/// drop-safe and render/equality budgets apply unchanged.
/// Every visited node ticks the host (the `parse_json`/`to_json`
/// precedent): a shared subtree repeated in a constructor
/// argument is re-walked per occurrence, and each walk must be
/// charged or constructor calls become an unticked CPU bypass
/// (review blocker on PR #72). Returns early once the bound is
/// exceeded — callers compare against `MAX_JSON_DEPTH` and trap.
pub(crate) fn json_depth_counted<H: BuiltinHost>(
    host: &mut H,
    span: Span,
    j: &JsonValue,
) -> Result<usize, Control> {
    let mut max = 0usize;
    let mut stack: Vec<(&JsonValue, usize)> = vec![(j, 0)];
    while let Some((node, level)) = stack.pop() {
        host.tick(span)?;
        match node {
            JsonValue::List(items) => {
                max = max.max(level + 1);
                if level + 1 > MAX_JSON_DEPTH {
                    return Ok(level + 1);
                }
                stack.extend(items.iter().map(|c| (&**c, level + 1)));
            }
            JsonValue::Map(map) => {
                max = max.max(level + 1);
                if level + 1 > MAX_JSON_DEPTH {
                    return Ok(level + 1);
                }
                stack.extend(map.values().map(|c| (&**c, level + 1)));
            }
            _ => {}
        }
    }
    Ok(max)
}

/// Number of nodes in a JSON tree (iterative).
pub(crate) fn json_node_count(j: &JsonValue) -> usize {
    let mut total = 0usize;
    let mut stack: Vec<&JsonValue> = vec![j];
    while let Some(node) = stack.pop() {
        total += 1;
        match node {
            JsonValue::List(items) => stack.extend(items.iter().map(|c| &**c)),
            JsonValue::Map(map) => stack.extend(map.values().map(|c| &**c)),
            _ => {}
        }
    }
    total
}

/// Structural JSON equality with the same depth bound as
/// `values_equal_at` (the caller supplies the depth count).
fn json_equal_at(a: &JsonValue, b: &JsonValue, depth: usize, span: Span) -> Result<bool, Control> {
    if depth > 512 {
        return Err(Control::Trap(Trap::new(
            E0607,
            "values are nested too deeply to compare for equality",
            span,
        )));
    }
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => Ok(true),
        (JsonValue::Bool(x), JsonValue::Bool(y)) => Ok(x == y),
        (JsonValue::Int(x), JsonValue::Int(y)) => Ok(x == y),
        (JsonValue::Float(x), JsonValue::Float(y)) => Ok(x == y),
        (JsonValue::Str(x), JsonValue::Str(y)) => Ok(**x == **y),
        (JsonValue::List(x), JsonValue::List(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for (p, q) in x.iter().zip(y.iter()) {
                if !json_equal_at(p, q, depth + 1, span)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (JsonValue::Map(x), JsonValue::Map(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for (k, v) in x.iter() {
                match y.get(k) {
                    Some(other) if json_equal_at(v, other, depth + 1, span)? => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Charged size of a JSON tree, under the same accounting as
/// `charged_size` for the corresponding Magilingua containers
/// (shared Rc subtrees count once).
fn json_charged_size(j: &Rc<JsonValue>) -> u64 {
    let mut total: u64 = 0;
    let mut seen: HashSet<usize> = HashSet::new();
    let mut stack: Vec<Rc<JsonValue>> = vec![j.clone()];
    while let Some(node) = stack.pop() {
        if !seen.insert(Rc::as_ptr(&node) as usize) {
            continue;
        }
        match &*node {
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Int(_) | JsonValue::Float(_) => {
                total += 16;
            }
            JsonValue::Str(s) => total += 16 + s.len() as u64,
            JsonValue::List(items) => {
                total += 16 + 8 * items.len() as u64;
                stack.extend(items.iter().cloned());
            }
            JsonValue::Map(map) => {
                total += 16;
                for (k, v) in map.iter() {
                    total += 16 + k.len() as u64;
                    stack.push(v.clone());
                }
            }
        }
    }
    total
}

/// Render a JSON tree under the display budgets (depth/node
/// elision with `…`), counting like the `Value` render walker:
/// the current node has already been counted by the caller;
/// children are counted as they are entered.
fn json_render_go(j: &JsonValue, depth: usize, nodes: &mut usize, out: &mut String) {
    if depth > MAX_RENDER_DEPTH || *nodes > MAX_RENDER_NODES {
        out.push('\u{2026}');
        return;
    }
    match j {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Int(v) => out.push_str(&v.to_string()),
        JsonValue::Float(v) => out.push_str(&format_float(*v)),
        JsonValue::Str(s) => json_escape_into(s, out),
        JsonValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                *nodes += 1;
                if depth + 1 > MAX_RENDER_DEPTH || *nodes > MAX_RENDER_NODES {
                    out.push('\u{2026}');
                } else {
                    json_render_go(item, depth + 1, nodes, out);
                }
            }
            out.push(']');
        }
        JsonValue::Map(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_escape_into(k, out);
                out.push(':');
                *nodes += 1;
                if depth + 1 > MAX_RENDER_DEPTH || *nodes > MAX_RENDER_NODES {
                    out.push('\u{2026}');
                } else {
                    json_render_go(v, depth + 1, nodes, out);
                }
            }
            out.push('}');
        }
    }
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
            Value::Json(_) => "Json",
            Value::Fn { .. } => "Fn",
        }
    }

    pub fn display(&self) -> String {
        self.render(false)
    }

    /// Like `display`, but strings are quoted (used inside containers and in
    /// assertion messages so `["a"]` is distinguishable from `[a]`).
    pub fn debug(&self) -> String {
        self.render(true)
    }

    /// The one rendering traversal behind `display` and `debug`
    /// (differing only in top-level string quoting; container
    /// elements are always quoted, as before). Depth is owned
    /// here because rendering walks the same values equality does:
    /// past depth 512 (the `E0607` bound) subtrees elide to `…`
    /// instead of recursing unbounded, a container already on the
    /// ancestor path (a cycle) elides likewise, and a total node
    /// budget bounds shared-DAG blowup. Ordinary values render
    /// byte-identically to the former twin traversals.
    fn render(&self, quoted: bool) -> String {
        fn go(
            value: &Value,
            quoted: bool,
            depth: usize,
            ancestors: &mut Vec<usize>,
            nodes: &mut usize,
        ) -> String {
            *nodes += 1;
            if depth > MAX_RENDER_DEPTH || *nodes > MAX_RENDER_NODES {
                return "\u{2026}".to_string();
            }
            match value {
                Value::Nil => "nil".to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Int(v) => v.to_string(),
                Value::Float(v) => format_float(*v),
                Value::Str(s) => {
                    if quoted {
                        format!("\"{s}\"")
                    } else {
                        (**s).clone()
                    }
                }
                Value::List(items) => {
                    let ptr = Rc::as_ptr(items) as usize;
                    if ancestors.contains(&ptr) {
                        return "\u{2026}".to_string();
                    }
                    ancestors.push(ptr);
                    let rendered: Vec<String> = items
                        .borrow()
                        .iter()
                        .map(|v| go(v, true, depth + 1, ancestors, nodes))
                        .collect();
                    ancestors.pop();
                    format!("[{}]", rendered.join(", "))
                }
                Value::Map(map) => {
                    let ptr = Rc::as_ptr(map) as usize;
                    if ancestors.contains(&ptr) {
                        return "\u{2026}".to_string();
                    }
                    ancestors.push(ptr);
                    let rendered: Vec<String> = map
                        .borrow()
                        .iter()
                        .map(|(k, v)| {
                            format!(
                                "{}: {}",
                                k.render(),
                                go(v, true, depth + 1, ancestors, nodes)
                            )
                        })
                        .collect();
                    ancestors.pop();
                    format!("[{}]", rendered.join(", "))
                }
                Value::Record(fields) => {
                    let ptr = Rc::as_ptr(fields) as usize;
                    if ancestors.contains(&ptr) {
                        return "\u{2026}".to_string();
                    }
                    ancestors.push(ptr);
                    let rendered: Vec<String> = fields
                        .borrow()
                        .iter()
                        .map(|(k, v)| format!("{k}: {}", go(v, true, depth + 1, ancestors, nodes)))
                        .collect();
                    ancestors.pop();
                    format!("{{ {} }}", rendered.join(", "))
                }
                Value::Option(None) => "Option.None".to_string(),
                Value::Option(Some(inner)) => {
                    format!(
                        "Option.Some({})",
                        go(inner, true, depth + 1, ancestors, nodes)
                    )
                }
                Value::Result(ok, inner) => format!(
                    "Result.{}({})",
                    if *ok { "Ok" } else { "Err" },
                    go(inner, true, depth + 1, ancestors, nodes)
                ),
                Value::Enum {
                    enum_name,
                    variant,
                    payload,
                } => {
                    if payload.is_empty() {
                        format!("{enum_name}.{variant}")
                    } else {
                        let ptr = Rc::as_ptr(payload) as usize;
                        if ancestors.contains(&ptr) {
                            return "\u{2026}".to_string();
                        }
                        ancestors.push(ptr);
                        let rendered: Vec<String> = payload
                            .iter()
                            .map(|v| go(v, true, depth + 1, ancestors, nodes))
                            .collect();
                        ancestors.pop();
                        format!("{enum_name}.{variant}({})", rendered.join(", "))
                    }
                }
                // Closures render as the bare keyword: their
                // code and captures are not program output.
                Value::Json(j) => {
                    let mut rendered = String::new();
                    json_render_go(j, depth, nodes, &mut rendered);
                    rendered
                }
                Value::Fn { .. } => "fn".to_string(),
            }
        }
        go(self, quoted, 0, &mut Vec::new(), &mut 0)
    }
}

/// Rendering bounds for `Value::render`: depth mirrors the equality
/// trap bound (512); the node budget bounds total rendered work for
/// heavily shared values. Beyond either bound a subtree elides to `…`.
const MAX_RENDER_DEPTH: usize = 512;
const MAX_RENDER_NODES: usize = 10_000;

/// Estimated charged bytes for a freshly built value under the
/// allocation-accounting model: scalars 16, strings 16 + len,
/// containers 16 + per-entry overhead + children. Distinct `Rc`
/// containers are counted once per charge (shared structure is
/// charged once, mirroring actual allocation); the model is
/// cumulative across a run (see `Interpreter::charge`).
pub(crate) fn charged_size(value: &Value, seen: &mut HashSet<usize>) -> u64 {
    // Iterative over owned clones (every container clone is an Rc
    // bump, so pushing children is cheap): deep values (100k+)
    // must not recurse here either — this runs on the charge path
    // for ordinary operations.
    let mut total: u64 = 0;
    let mut stack: Vec<Value> = vec![value.clone()];
    while let Some(v) = stack.pop() {
        match &v {
            Value::Nil | Value::Bool(_) | Value::Int(_) | Value::Float(_) => total += 16,
            Value::Str(s) => total += 16 + s.len() as u64,
            Value::List(items) => {
                if seen.insert(Rc::as_ptr(items) as usize) {
                    let borrowed = items.borrow();
                    total += 16 + 8 * borrowed.len() as u64;
                    stack.extend(borrowed.iter().cloned());
                }
            }
            Value::Map(map) => {
                if seen.insert(Rc::as_ptr(map) as usize) {
                    let borrowed = map.borrow();
                    total += 16;
                    for (k, val) in borrowed.iter() {
                        total += match k {
                            MapKey::Bool(_) | MapKey::Int(_) => 16,
                            MapKey::Str(s) => 16 + s.len() as u64,
                        };
                        stack.push(val.clone());
                    }
                }
            }
            Value::Record(fields) => {
                if seen.insert(Rc::as_ptr(fields) as usize) {
                    let borrowed = fields.borrow();
                    total += 16;
                    for (k, val) in borrowed.iter() {
                        total += k.len() as u64;
                        stack.push(val.clone());
                    }
                }
            }
            Value::Option(None) => total += 16,
            Value::Option(Some(inner)) => {
                total += 16;
                stack.push((**inner).clone());
            }
            Value::Result(_, inner) => {
                total += 16;
                stack.push((**inner).clone());
            }
            Value::Enum {
                enum_name,
                variant,
                payload,
            } => {
                total += 16 + enum_name.len() as u64 + variant.len() as u64;
                if seen.insert(Rc::as_ptr(payload) as usize) {
                    stack.extend(payload.iter().cloned());
                }
            }
            Value::Json(j) => {
                total += json_charged_size(j);
            }
            Value::Fn { captures, .. } => {
                total += 16;
                if seen.insert(Rc::as_ptr(captures) as usize) {
                    stack.extend(captures.values().cloned());
                }
            }
        }
    }
    total
}

/// Creation charge for a closure value: header plus each
/// captured value's charged size (fresh seen set per
/// capture, mirroring per-value creation charges). Shared
/// by the tree walker and the VM so creation charges agree.
pub(crate) fn closure_charge(captures: &BTreeMap<String, Value>) -> u64 {
    let mut total: u64 = 16;
    for value in captures.values() {
        total += charged_size(value, &mut HashSet::new());
    }
    total
}

pub(crate) fn teardown_owned_values(roots: Vec<Value>) {
    // Each popped value has its contents replaced with empty
    // shells before it drops, so destructors never recurse: the
    // worklist carries children explicitly and every shell drops
    // shallow. Shared containers lose only our reference; cycles
    // leak (bounded by the allocation budget) instead of looping.
    let mut stack = roots;
    while let Some(mut value) = stack.pop() {
        match &mut value {
            Value::List(rc) => {
                let taken = std::mem::replace(rc, Rc::new(RefCell::new(Vec::new())));
                if let Ok(cell) = Rc::try_unwrap(taken) {
                    stack.extend(cell.into_inner());
                }
            }
            Value::Map(rc) => {
                let taken = std::mem::replace(rc, Rc::new(RefCell::new(BTreeMap::new())));
                if let Ok(cell) = Rc::try_unwrap(taken) {
                    stack.extend(cell.into_inner().into_values());
                }
            }
            Value::Record(rc) => {
                let taken = std::mem::replace(rc, Rc::new(RefCell::new(BTreeMap::new())));
                if let Ok(cell) = Rc::try_unwrap(taken) {
                    stack.extend(cell.into_inner().into_values());
                }
            }
            Value::Enum { payload, .. } => {
                let taken = std::mem::replace(payload, Rc::new(Vec::new()));
                if let Ok(values) = Rc::try_unwrap(taken) {
                    stack.extend(values);
                }
            }
            Value::Fn { captures, .. } => {
                let taken = std::mem::replace(captures, Rc::new(BTreeMap::new()));
                if let Ok(map) = Rc::try_unwrap(taken) {
                    stack.extend(map.into_values());
                }
            }
            Value::Option(Some(inner)) => {
                stack.push(std::mem::replace(&mut **inner, Value::Nil));
            }
            Value::Result(_, inner) => {
                stack.push(std::mem::replace(&mut **inner, Value::Nil));
            }
            _ => {}
        }
        // `value` is now a shell (Nil fields / dummy containers):
        // its Drop (below) takes the fast path or an empty shell.
        drop(value);
    }
}

/// Dropping a value never recurses, at any site: temporaries,
/// frame pops, container replacements, interpreter shutdown.
/// Scalars and strings drop plain; containers shell out their
/// contents to the iterative teardown first. This is what makes
/// the "no stack overflow from program values" property hold
/// universally instead of at enumerated sites.
impl Drop for Value {
    fn drop(&mut self) {
        // Fast path: scalars, strings (Rc drop is shallow), and
        // empty shells left behind by teardown_owned_values (its
        // dummy containers are all empty) drop plainly. Without
        // the shell check, teardown would re-enter Drop per node
        // through ever-fresh dummies — infinite regression.
        let shell = match self {
            Value::Nil | Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) => true,
            Value::List(rc) => rc.try_borrow().map(|v| v.is_empty()).unwrap_or(false),
            Value::Map(rc) => rc.try_borrow().map(|v| v.is_empty()).unwrap_or(false),
            Value::Record(rc) => rc.try_borrow().map(|v| v.is_empty()).unwrap_or(false),
            Value::Enum { payload, .. } => payload.is_empty(),
            Value::Fn { captures, .. } => captures.is_empty(),
            // Json trees are parser-bounded to depth 512, so
            // their Rc drop recursion is bounded too.
            Value::Json(_) => true,
            Value::Option(None) => true,
            Value::Option(Some(inner)) => matches!(&**inner, Value::Nil),
            Value::Result(_, inner) => matches!(&**inner, Value::Nil),
        };
        if !shell {
            let taken = std::mem::replace(self, Value::Nil);
            teardown_owned_values(vec![taken]);
        }
    }
}

fn values_equal_at(a: &Value, b: &Value, depth: usize, span: Span) -> Result<bool, Control> {
    if depth > 512 {
        return Err(Control::Trap(Trap::new(
            E0607,
            "values are nested too deeply to compare for equality",
            span,
        )));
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
            if ea != eb || va != vb {
                return Ok(false);
            }
            if Rc::ptr_eq(pa, pb) {
                return Ok(true);
            }
            if pa.len() != pb.len() {
                return Ok(false);
            }
            for (p, q) in pa.iter().zip(pb.iter()) {
                if !values_equal_at(p, q, depth + 1, span)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Json(x), Value::Json(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            json_equal_at(x, y, depth, span)
        }
        (
            Value::Fn {
                decl: da,
                captures: ca,
                ..
            },
            Value::Fn {
                decl: db,
                captures: cb,
                ..
            },
        ) => closures_equal(da, ca, db, cb, depth, span),
        _ => Ok(false),
    }
}

/// Closure equality: identity is the creation site
/// (declaration span); captures compare value-wise.
/// `#[inline(never)]` keeps this arm's frame out of the
/// recursive `values_equal_at` frame, whose depth is
/// bounded by the 512 trap but whose per-level frame must
/// stay small on small-stack threads.
#[inline(never)]
fn closures_equal(
    da: &LambdaDecl,
    ca: &Rc<BTreeMap<String, Value>>,
    db: &LambdaDecl,
    cb: &Rc<BTreeMap<String, Value>>,
    depth: usize,
    span: Span,
) -> Result<bool, Control> {
    if da.span != db.span {
        return Ok(false);
    }
    if Rc::ptr_eq(ca, cb) {
        return Ok(true);
    }
    if ca.len() != cb.len() {
        return Ok(false);
    }
    for (name, va) in ca.iter() {
        match cb.get(name) {
            Some(vb) if values_equal_at(va, vb, depth + 1, span)? => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

pub(crate) fn values_equal(a: &Value, b: &Value, span: Span) -> Result<bool, Control> {
    values_equal_at(a, b, 0, span)
}

pub(crate) fn format_float(v: f64) -> String {
    if !v.is_finite() {
        return "0.0".to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        // Integral values at/above 1e16 render via Display with no
        // '.' or exponent; appending ".0" keeps the rendering a
        // float literal on reparse (the formatter round-trips
        // through this function), so 1e16 formats as a Float,
        // not as the Int 10000000000000000.
        let rendered = format!("{v}");
        if rendered.contains('.') || rendered.contains('e') || rendered.contains('E') {
            rendered
        } else {
            format!("{rendered}.0")
        }
    }
}

type EvalResult = Result<Value, Control>;
type StmtResult = Result<(), Control>;

pub(crate) struct Interpreter<'a> {
    program: &'a Program,
    checked: &'a Checked,
    policy: Policy,
    functions: BTreeMap<String, &'a FnDecl>,
    globals: BTreeMap<String, Value>,
    env: Vec<BTreeMap<String, Value>>,
    steps: u64,
    depth: usize,
    rng_state: u64,
    alloc_bytes: u64,
    pub output: String,
}

pub fn run_main(program: &Program, checked: &Checked, policy: Policy) -> RunResult {
    if policy.engine == Engine::Vm {
        return crate::vm::run_main_vm(program, checked, policy);
    }
    if policy.engine == Engine::Native {
        return crate::native::run_main_native(program, checked, policy);
    }
    if let Some(span) = depth_excess_span(program) {
        return RunResult {
            output: String::new(),
            value: None,
            trap: Some(Trap::new(
                E0208,
                format!("program nested too deeply (limit {MAX_AST_DEPTH})"),
                span,
            )),
        };
    }
    let mut interp = Interpreter::new(program, checked, policy);
    let (value, trap) = match interp.boot() {
        Err(trap) => (None, Some(trap)),
        Ok(()) if !interp.functions.contains_key("main") => (
            None,
            Some(Trap {
                code: E0308.to_string(),
                message: "`main` is not defined".to_string(),
                span: None,
                help: Some("Add `fn main() { ... }` or use `magilingua test`.".to_string()),
            }),
        ),
        Ok(()) => match interp.call_function("main", Vec::new(), Span::point(0)) {
            Ok(value) => (Some(value), None),
            Err(control) => (None, Some(control_into_trap(control, Span::point(0)))),
        },
    };
    let output = std::mem::take(&mut interp.output);
    interp.teardown_values();
    RunResult {
        output,
        value,
        trap,
    }
}

pub fn run_test(
    program: &Program,
    checked: &Checked,
    policy: Policy,
    test_name: &str,
) -> RunResult {
    if policy.engine == Engine::Vm {
        return crate::vm::run_test_vm(program, checked, policy, test_name);
    }
    if policy.engine == Engine::Native {
        return crate::native::run_test_native(program, checked, policy, test_name);
    }
    if let Some(span) = depth_excess_span(program) {
        return RunResult {
            output: String::new(),
            value: None,
            trap: Some(Trap::new(
                E0208,
                format!("program nested too deeply (limit {MAX_AST_DEPTH})"),
                span,
            )),
        };
    }
    let mut interp = Interpreter::new(program, checked, policy);
    let (value, trap) = match interp.boot() {
        Err(trap) => (None, Some(trap)),
        Ok(()) => {
            match program.items.iter().find_map(|item| match item {
                Item::Test(t) if t.name == test_name => Some(t),
                _ => None,
            }) {
                None => (
                    None,
                    Some(Trap {
                        code: E0301.to_string(),
                        message: format!("test `{test_name}` does not exist"),
                        span: None,
                        help: None,
                    }),
                ),
                Some(decl) => {
                    let old_frames = std::mem::replace(&mut interp.env, vec![BTreeMap::new()]);
                    teardown_owned_values(
                        old_frames
                            .into_iter()
                            .flat_map(|frame| frame.into_values())
                            .collect(),
                    );
                    match interp.exec_block(&decl.body, true) {
                        Ok(_) | Err(Control::Return(_)) => (Some(Value::Nil), None),
                        Err(control) => (None, Some(control_into_trap(control, decl.body.span))),
                    }
                }
            }
        }
    };
    let output = std::mem::take(&mut interp.output);
    interp.teardown_values();
    RunResult {
        output,
        value,
        trap,
    }
}

/// Shared step-budget tick (both engines): increments and traps
/// E0701 past the limit. Single home for the message/shape.
pub(crate) fn tick_step(steps: &mut u64, max_steps: u64, span: Span) -> Result<(), Trap> {
    *steps += 1;
    if *steps > max_steps {
        return Err(Trap::new(
            E0701,
            format!("step budget exceeded ({max_steps} steps)"),
            span,
        )
        .help(
            "Run with a higher `--max-steps`, or restructure the loop so total work is bounded.",
        ));
    }
    Ok(())
}

/// Shared allocation charge (both engines): saturating counter,
/// E0704 trap past the limit. Single home for message/shape.
pub(crate) fn charge_bytes(
    alloc_bytes: &mut u64,
    max_alloc_bytes: u64,
    bytes: u64,
    span: Span,
) -> Result<(), Control> {
    *alloc_bytes = alloc_bytes.saturating_add(bytes);
    if *alloc_bytes > max_alloc_bytes {
        return Err(Control::Trap(
            Trap::new(
                E0704,
                format!(
                    "allocation budget exceeded ({alloc_bytes} bytes charged, limit {max_alloc_bytes})"
                ),
                span,
            )
            .help("Raise --max-memory or reduce string/container allocation."),
        ));
    }
    Ok(())
}

/// Shared effect gate (both engines).
pub(crate) fn check_effect(
    allowed: &BTreeSet<Effect>,
    effect: Effect,
    span: Span,
) -> Result<(), Trap> {
    if allowed.contains(&effect) {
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

/// Host capabilities builtin execution needs. The tree-walking
/// interpreter is the first adapter; the bytecode VM (next
/// landing) is the second — one execution definition shared by
/// both engines so builtin semantics and charges cannot drift.
pub(crate) trait BuiltinHost {
    fn require_effect(&mut self, effect: Effect, span: Span) -> Result<(), Control>;
    fn charge(&mut self, bytes: u64, span: Span) -> Result<(), Control>;
    fn charge_key(&mut self, key: &Value, span: Span) -> Result<(), Control>;
    fn tick(&mut self, span: Span) -> Result<(), Control>;
    fn output(&mut self) -> &mut String;
    fn fs_root(&self) -> &std::path::Path;
    fn host_effects(&self) -> Option<&dyn HostEffects>;
    fn rng_state(&mut self) -> &mut u64;

    /// Invoke a `sort_by` comparator closure on two elements.
    /// The tree host runs it in-process; the VM runs it on a
    /// child VM sharing the compiled program and policy
    /// (steps/alloc/output/RNG merged back — see vm.rs). The
    /// default exists for stub hosts in tests.
    fn call_less(
        &mut self,
        _less: &Value,
        _a: &Value,
        _b: &Value,
        span: Span,
    ) -> Result<bool, Control> {
        Err(Control::Trap(Trap::new(
            E0705,
            "sort_by is not supported by this host",
            span,
        )))
    }

    /// xorshift64*: deterministic per seed, shared by all engines.
    fn next_rand(&mut self) -> u64 {
        let state = self.rng_state();
        let mut x = *state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

impl BuiltinHost for Interpreter<'_> {
    fn require_effect(&mut self, effect: Effect, span: Span) -> Result<(), Control> {
        Interpreter::require_effect(self, effect, span).map_err(Control::Trap)
    }

    fn charge(&mut self, bytes: u64, span: Span) -> Result<(), Control> {
        Interpreter::charge(self, bytes, span)
    }

    fn charge_key(&mut self, key: &Value, span: Span) -> Result<(), Control> {
        Interpreter::charge_key(self, key, span)
    }

    fn tick(&mut self, span: Span) -> Result<(), Control> {
        self.tick(span).map_err(Control::Trap)
    }

    fn output(&mut self) -> &mut String {
        &mut self.output
    }

    fn fs_root(&self) -> &std::path::Path {
        &self.policy.fs_root
    }

    fn host_effects(&self) -> Option<&dyn HostEffects> {
        self.policy.host_effects.as_deref()
    }

    fn rng_state(&mut self) -> &mut u64 {
        &mut self.rng_state
    }

    fn call_less(
        &mut self,
        less: &Value,
        a: &Value,
        b: &Value,
        span: Span,
    ) -> Result<bool, Control> {
        match less {
            Value::Fn { decl, captures, .. } => {
                let result = self.call_closure(decl, captures, vec![a.clone(), b.clone()], span)?;
                match result {
                    Value::Bool(v) => Ok(v),
                    _ => Err(Control::Trap(Trap::new(
                        E0611,
                        "`sort_by` comparator must return Bool",
                        span,
                    ))),
                }
            }
            _ => Err(Control::Trap(Trap::new(
                E0606,
                "`sort_by` comparator is not callable",
                span,
            ))),
        }
    }
}

/// Default `read_file` backend: the `fs_root` sandbox. Used
/// when the policy carries no host effects implementation.
fn sandbox_read_file(root: &std::path::Path, path: &str, span: Span) -> EvalResult {
    match open_under_root(root, path, span, false) {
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
        Err(FsOpenError::Escape(trap)) => Err(Control::Trap(trap)),
        Err(FsOpenError::Io(error)) => Ok(Value::Result(
            false,
            Box::new(Value::str(format!("{error}"))),
        )),
    }
}

/// Default `write_file` backend: the `fs_root` sandbox.
fn sandbox_write_file(
    root: &std::path::Path,
    path: &str,
    contents: &str,
    span: Span,
) -> EvalResult {
    match open_under_root(root, path, span, true) {
        Ok(mut file) => match file.write_all(contents.as_bytes()) {
            Ok(()) => Ok(Value::Result(true, Box::new(Value::Nil))),
            Err(error) => Ok(Value::Result(
                false,
                Box::new(Value::str(format!("{error}"))),
            )),
        },
        Err(FsOpenError::Escape(trap)) => Err(Control::Trap(trap)),
        Err(FsOpenError::Io(error)) => Ok(Value::Result(
            false,
            Box::new(Value::str(format!("{error}"))),
        )),
    }
}

/// The JSON payload of a `Json` value, for the `json_*`
/// accessor arms (wrong Magilingua types trap in the arms
/// themselves via `builtin_type_trap`).
fn as_json(value: &Value) -> Option<&Rc<JsonValue>> {
    match value {
        Value::Json(j) => Some(j),
        _ => None,
    }
}

pub(crate) fn execute_builtin<H: BuiltinHost>(
    host: &mut H,
    builtin: Builtin,
    args: &[Value],
    arg_spans: &[Span],
    span: Span,
) -> EvalResult {
    debug_assert_eq!(args.len(), arg_spans.len(), "args and spans are parallel");
    let name = builtin.name();
    if let Some(effect) = builtin.effect() {
        host.require_effect(effect, span)?;
    }
    // Callers append a Nil sentinel as the last element;
    // out-of-range reads clamp to it (see eval_builtin).
    let arg = |index: usize| -> &Value { &args[index.min(args.len() - 1)] };
    match builtin {
        Builtin::Print => {
            let rendered = arg(0).display();
            host.charge(16 + rendered.len() as u64, span)?;
            host.output().push_str(&rendered);
            host.output().push('\n');
            Ok(Value::Nil)
        }
        Builtin::Str => Ok(Value::str(arg(0).display())),
        Builtin::TypeOf => Ok(Value::str(value_type_label(arg(0)))),
        Builtin::Len => match arg(0) {
            Value::Str(s) => Ok(Value::Int(s.chars().count() as i64)),
            Value::List(items) => Ok(Value::Int(items.borrow().len() as i64)),
            Value::Map(map) => Ok(Value::Int(map.borrow().len() as i64)),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Push => match arg(0) {
            Value::List(items) => {
                items.borrow_mut().push(arg(1).clone());
                Ok(Value::Nil)
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Pop => match arg(0) {
            Value::List(items) => Ok(pop_value(items)),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Get => match arg(0) {
            Value::Map(map) => {
                host.charge_key(arg(1), arg_spans[1])?;
                let key = map_key(arg(1), arg_spans[1])?;
                Ok(Value::Option(map.borrow().get(&key).cloned().map(Box::new)))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Set => match arg(0) {
            Value::Map(map) => {
                host.charge_key(arg(1), arg_spans[1])?;
                let key = map_key(arg(1), arg_spans[1])?;
                map.borrow_mut().insert(key, arg(2).clone());
                Ok(Value::Nil)
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Keys => match arg(0) {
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
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Has => match arg(0) {
            Value::Map(map) => {
                host.charge_key(arg(1), arg_spans[1])?;
                let key = map_key(arg(1), arg_spans[1])?;
                Ok(Value::Bool(map.borrow().contains_key(&key)))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Join => match (arg(0), arg(1)) {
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
            (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Split => match (arg(0), arg(1)) {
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
            (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Trim => match arg(0) {
            Value::Str(s) => Ok(Value::str(s.trim().to_string())),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Contains => str_predicate(name, arg(0), arg(1), span, |s, part| s.contains(part)),
        Builtin::StartsWith => {
            str_predicate(name, arg(0), arg(1), span, |s, part| s.starts_with(part))
        }
        Builtin::EndsWith => str_predicate(name, arg(0), arg(1), span, |s, part| s.ends_with(part)),
        Builtin::Chars => match arg(0) {
            Value::Str(s) => Ok(Value::list(
                s.chars().map(|c| Value::str(c.to_string())).collect(),
            )),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::ParseInt => match arg(0) {
            Value::Str(s) => Ok(Value::Option(
                s.trim()
                    .parse::<i64>()
                    .ok()
                    .map(|v| Box::new(Value::Int(v))),
            )),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::ParseFloat => match arg(0) {
            Value::Str(s) => Ok(Value::Option(
                s.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(|v| Box::new(Value::Float(v))),
            )),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Abs => match arg(0) {
            Value::Int(v) => v
                .checked_abs()
                .map(Value::Int)
                .ok_or_else(|| Control::Trap(overflow_trap(span))),
            Value::Float(v) => Ok(Value::Float(v.abs())),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Min | Builtin::Max => {
            let order = compare_values(arg(0), arg(1)).ok_or_else(|| {
                Trap::new(
                    E0611,
                    format!("`{name}` cannot compare its arguments"),
                    span,
                )
            })?;
            let pick_first = if builtin == Builtin::Min {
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
        Builtin::Range => match (arg(0), arg(1)) {
            (Value::Int(start), Value::Int(end)) => {
                let mut items = Vec::new();
                let mut current = *start;
                while current < *end {
                    items.push(Value::Int(current));
                    match current.checked_add(1) {
                        Some(next) => current = next,
                        None => break,
                    }
                    host.tick(span)?;
                }
                Ok(Value::list(items))
            }
            (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Sort => match arg(0) {
            Value::List(items) => {
                let mut elems = items.borrow().clone();
                let mut kind: Option<u8> = None;
                for v in &elems {
                    let tag = match v {
                        Value::Int(_) => 0,
                        Value::Float(f) => {
                            if f.is_nan() {
                                return Err(Control::Trap(Trap::new(
                                    E0611,
                                    format!("`{name}` cannot compare its arguments"),
                                    span,
                                )));
                            }
                            1
                        }
                        Value::Str(_) => 2,
                        other => {
                            return Err(Control::Trap(builtin_type_trap(name, other, span)));
                        }
                    };
                    if kind.is_none() {
                        kind = Some(tag);
                    } else if kind != Some(tag) {
                        return Err(Control::Trap(Trap::new(
                            E0611,
                            format!("`{name}` cannot compare its arguments"),
                            span,
                        )));
                    }
                    host.tick(span)?;
                }
                elems.sort_by(|a, b| compare_values(a, b).unwrap_or(std::cmp::Ordering::Equal));
                // No allocation charge here: both shared-engine
                // callers charge the builtin result themselves
                // (`charge_for`), and native charges its clone
                // once — an internal charge would double-count
                // on tree/VM and break memory parity.
                Ok(Value::list(elems))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::SortBy => match (arg(0), arg(1)) {
            (Value::List(items), less) => {
                let mut elems = items.borrow().clone();
                for _ in &elems {
                    host.tick(span)?;
                }
                // Stable sort; the comparator runs through the
                // host (tree in-process, VM child VM). The first
                // trap wins and stops further comparisons.
                let mut sort_err: Option<Control> = None;
                elems.sort_by(|a, b| {
                    if sort_err.is_some() {
                        return std::cmp::Ordering::Equal;
                    }
                    let ord = (|| -> Result<std::cmp::Ordering, Control> {
                        if host.call_less(less, a, b, span)? {
                            Ok(std::cmp::Ordering::Less)
                        } else if host.call_less(less, b, a, span)? {
                            Ok(std::cmp::Ordering::Greater)
                        } else {
                            Ok(std::cmp::Ordering::Equal)
                        }
                    })();
                    match ord {
                        Ok(o) => o,
                        Err(c) => {
                            sort_err = Some(c);
                            std::cmp::Ordering::Equal
                        }
                    }
                });
                if let Some(c) = sort_err {
                    return Err(c);
                }
                Ok(Value::list(elems))
            }
            (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::ParseJson => match arg(0) {
            Value::Str(text) => Ok(match parse_json_document(host, text, span) {
                Ok(v) => Value::Result(true, Box::new(Value::Json(v))),
                Err(JsonFail::Message(m)) => Value::Result(false, Box::new(Value::str(m))),
                Err(JsonFail::Trap(c)) => return Err(c),
            }),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::ToJson => match as_json(arg(0)) {
            Some(j) => {
                for _ in 0..json_node_count(j) {
                    host.tick(span)?;
                }
                let mut out = String::new();
                json_emit(j, &mut out);
                Ok(Value::str(out))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonType => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                Ok(Value::str(match &**j {
                    JsonValue::Null => "null",
                    JsonValue::Bool(_) => "bool",
                    JsonValue::Int(_) => "int",
                    JsonValue::Float(_) => "float",
                    JsonValue::Str(_) => "string",
                    JsonValue::List(_) => "array",
                    JsonValue::Map(_) => "object",
                }))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonGet => match (as_json(arg(0)), arg(1)) {
            (Some(j), Value::Str(key)) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::Map(map) => map.get(&**key).cloned(),
                    _ => None,
                };
                Ok(Value::Option(found.map(|v| Box::new(Value::Json(v)))))
            }
            (None, _) => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
            (Some(_), other) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonIndex => match (as_json(arg(0)), arg(1)) {
            (Some(j), Value::Int(i)) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::List(items) => usize::try_from(*i)
                        .ok()
                        .and_then(|idx| items.get(idx))
                        .cloned(),
                    _ => None,
                };
                Ok(Value::Option(found.map(|v| Box::new(Value::Json(v)))))
            }
            (None, _) => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
            (Some(_), other) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonStr => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::Str(s) => Some(Value::str((**s).clone())),
                    _ => None,
                };
                Ok(Value::Option(found.map(Box::new)))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonInt => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::Int(v) => Some(Value::Int(*v)),
                    _ => None,
                };
                Ok(Value::Option(found.map(Box::new)))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonFloat => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::Float(v) => Some(Value::Float(*v)),
                    JsonValue::Int(v) => Some(Value::Float(*v as f64)),
                    _ => None,
                };
                Ok(Value::Option(found.map(Box::new)))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonBool => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::Bool(v) => Some(Value::Bool(*v)),
                    _ => None,
                };
                Ok(Value::Option(found.map(Box::new)))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonLen => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::List(items) => Some(Value::Int(items.len() as i64)),
                    JsonValue::Map(map) => Some(Value::Int(map.len() as i64)),
                    _ => None,
                };
                Ok(Value::Option(found.map(Box::new)))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::JsonNull => {
            host.tick(span)?;
            Ok(Value::Json(Rc::new(JsonValue::Null)))
        }
        Builtin::JsonFromBool => match arg(0) {
            Value::Bool(v) => {
                host.tick(span)?;
                Ok(Value::Json(Rc::new(JsonValue::Bool(*v))))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonFromInt => match arg(0) {
            Value::Int(v) => {
                host.tick(span)?;
                Ok(Value::Json(Rc::new(JsonValue::Int(*v))))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonFromFloat => match arg(0) {
            Value::Float(v) => {
                host.tick(span)?;
                if !v.is_finite() {
                    return Err(Control::Trap(Trap::new(
                        E0611,
                        format!("`{name}` cannot represent a non-finite Float"),
                        span,
                    )));
                }
                Ok(Value::Json(Rc::new(JsonValue::Float(*v))))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonFromStr => match arg(0) {
            Value::Str(s) => {
                host.tick(span)?;
                Ok(Value::Json(Rc::new(JsonValue::Str(s.clone()))))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonArray => match arg(0) {
            Value::List(items) => {
                let mut elems: Vec<Rc<JsonValue>> = Vec::new();
                let mut max_child = 0usize;
                for e in items.borrow().iter() {
                    match e {
                        Value::Json(j) => {
                            max_child = max_child.max(json_depth_counted(host, span, j)?);
                            elems.push(j.clone());
                        }
                        other => {
                            return Err(Control::Trap(builtin_type_trap(name, other, span)));
                        }
                    }
                }
                if max_child + 1 > MAX_JSON_DEPTH {
                    return Err(Control::Trap(Trap::new(
                        E0607,
                        format!("`{name}` would nest JSON too deeply"),
                        span,
                    )));
                }
                Ok(Value::Json(Rc::new(JsonValue::List(elems))))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonObject => match arg(0) {
            Value::Map(map) => {
                let mut out: BTreeMap<String, Rc<JsonValue>> = BTreeMap::new();
                let mut max_child = 0usize;
                for (k, v) in map.borrow().iter() {
                    let key = match k {
                        MapKey::Str(s) => s.clone(),
                        _ => {
                            return Err(Control::Trap(Trap::new(
                                E0611,
                                format!("`{name}` expects Str keys"),
                                span,
                            )));
                        }
                    };
                    match v {
                        Value::Json(j) => {
                            max_child = max_child.max(json_depth_counted(host, span, j)?);
                            out.insert(key, j.clone());
                        }
                        other => {
                            return Err(Control::Trap(builtin_type_trap(name, other, span)));
                        }
                    }
                }
                if max_child + 1 > MAX_JSON_DEPTH {
                    return Err(Control::Trap(Trap::new(
                        E0607,
                        format!("`{name}` would nest JSON too deeply"),
                        span,
                    )));
                }
                Ok(Value::Json(Rc::new(JsonValue::Map(Rc::new(out)))))
            }
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::JsonKeys => match as_json(arg(0)) {
            Some(j) => {
                host.tick(span)?;
                let found = match &**j {
                    JsonValue::Map(map) => Some(Value::list(
                        map.keys().map(|k| Value::str(k.clone())).collect(),
                    )),
                    _ => None,
                };
                Ok(Value::Option(found.map(Box::new)))
            }
            None => Err(Control::Trap(builtin_type_trap(name, arg(0), span))),
        },
        Builtin::Assert => match arg(0) {
            Value::Bool(true) => Ok(Value::Nil),
            Value::Bool(false) => Err(Control::Trap(Trap::new(E0503, "assertion failed", span))),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::AssertEq => {
            if values_equal(arg(0), arg(1), span)? {
                Ok(Value::Nil)
            } else {
                let message = format!("assertion failed: {} != {}", arg(0).debug(), arg(1).debug());
                host.charge(message.len() as u64, span)?;
                Err(Control::Trap(Trap::new(E0503, message, span)))
            }
        }
        Builtin::Panic => Err(Control::Trap(Trap::new(
            E0605,
            match arg(0) {
                Value::Str(s) => (**s).clone(),
                other => other.display(),
            },
            span,
        ))),
        Builtin::Float => match arg(0) {
            Value::Int(v) => Ok(Value::Float(*v as f64)),
            Value::Float(v) => Ok(Value::Float(*v)),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::Int => match arg(0) {
            Value::Float(v) => {
                if v.is_finite() && *v >= i64::MIN as f64 && *v <= i64::MAX as f64 {
                    Ok(Value::Int(*v as i64))
                } else {
                    Err(Control::Trap(Trap::new(
                        E0601,
                        format!("float {v} is outside the Int range"),
                        span,
                    )))
                }
            }
            Value::Int(v) => Ok(Value::Int(*v)),
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::ClockMs => {
            // Host seam (after the `time` gate above): a host
            // clock answers verbatim; abstention keeps the core
            // system-time clock bit-for-bit.
            let millis = host
                .host_effects()
                .and_then(|he| he.clock_ms())
                .unwrap_or_else(|| {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0)
                });
            Ok(Value::Int(millis))
        }
        Builtin::RandInt => match (arg(0), arg(1)) {
            (Value::Int(low), Value::Int(high)) => {
                if high <= low {
                    return Err(Control::Trap(Trap::new(
                        E0611,
                        format!("`rand_int` requires low < high, found [{low}, {high})"),
                        span,
                    )));
                }
                let span_width = (*high as i128 - *low as i128) as u64;
                // Host seam (after the `rand` gate above): a host
                // word replaces one core xorshift64* step with the
                // same range mapping; abstention keeps the seeded
                // core stream.
                let word = host
                    .host_effects()
                    .and_then(|he| he.next_u64())
                    .unwrap_or_else(|| host.next_rand());
                // i128 offset: the u64 remainder can exceed
                // i64::MAX at full range; the sum fits i64 by
                // construction (offset < span_width).
                let offset = (word % span_width) as i128;
                Ok(Value::Int((*low as i128 + offset) as i64))
            }
            (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::ReadFile => match arg(0) {
            Value::Str(path) => match host.host_effects() {
                // Host seam: consulted only after the `fs` effect
                // gate above; host errors surface as Result.Err
                // exactly like sandbox I/O errors.
                Some(he) => Ok(match he.read_file(path) {
                    Ok(contents) => Value::Result(true, Box::new(Value::str(contents))),
                    Err(error) => Value::Result(false, Box::new(Value::str(error))),
                }),
                None => sandbox_read_file(host.fs_root(), path, span),
            },
            other => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
        Builtin::WriteFile => match (arg(0), arg(1)) {
            (Value::Str(path), Value::Str(contents)) => match host.host_effects() {
                Some(he) => Ok(match he.write_file(path, contents) {
                    Ok(()) => Value::Result(true, Box::new(Value::Nil)),
                    Err(error) => Value::Result(false, Box::new(Value::str(error))),
                }),
                None => sandbox_write_file(host.fs_root(), path, contents, span),
            },
            (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
        },
    }
}

impl<'a> Interpreter<'a> {
    pub(crate) fn new(program: &'a Program, checked: &'a Checked, policy: Policy) -> Self {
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
            alloc_bytes: 0,
            output: String::new(),
        }
    }

    fn boot(&mut self) -> Result<(), Trap> {
        for item in &self.program.items {
            if let Item::Global(decl) = item {
                self.tick(decl.span)?;
                let value = match self.eval(&decl.value) {
                    Ok(value) => value,
                    Err(control) => return Err(control_into_trap(control, decl.span)),
                };
                self.globals.insert(decl.name.clone(), value);
            }
        }
        Ok(())
    }

    fn tick(&mut self, span: Span) -> Result<(), Trap> {
        tick_step(&mut self.steps, self.policy.max_steps, span)
    }

    /// Charge `bytes` against the cumulative allocation budget,
    /// trapping E0704 past the policy limit. The budget counts
    /// charged bytes over the whole run (strings and containers
    /// at creation, builtin results, concat results), not live
    /// bytes: it bounds allocation work and growth together, and
    /// is deliberately conservative for shared/reused values.
    /// Scalar temporaries are bounded by the step budget instead.
    /// Flatten-drop every value reachable from frames and globals
    /// before the interpreter itself drops (see
    /// `teardown_owned_values`). Output is taken by callers first.
    fn teardown_values(&mut self) {
        let mut roots: Vec<Value> = Vec::new();
        for frame in self.env.drain(..) {
            roots.extend(frame.into_values());
        }
        roots.extend(std::mem::take(&mut self.globals).into_values());
        teardown_owned_values(roots);
    }

    fn charge(&mut self, bytes: u64, span: Span) -> Result<(), Control> {
        charge_bytes(
            &mut self.alloc_bytes,
            self.policy.max_alloc_bytes,
            bytes,
            span,
        )
    }

    fn charge_for(&mut self, value: &Value, span: Span) -> Result<(), Control> {
        let bytes = charged_size(value, &mut HashSet::new());
        self.charge(bytes, span)
    }

    /// Charge a map key about to be cloned by `map_key` conversion
    /// (insert or lookup): string keys clone their bytes, so they
    /// charge key bytes at every site, not just at creation.
    fn charge_key(&mut self, key: &Value, span: Span) -> Result<(), Control> {
        let bytes = match key {
            Value::Str(s) => 16 + s.len() as u64,
            _ => 16,
        };
        self.charge(bytes, span)
    }

    fn require_effect(&self, effect: Effect, span: Span) -> Result<(), Trap> {
        check_effect(&self.policy.allowed_effects, effect, span)
    }

    // --------------------------------------------------------------- scoping

    fn push_scope(&mut self) {
        self.env.push(BTreeMap::new());
    }

    /// Pop the top frame, flatten-dropping its bindings: a frame
    /// can hold a uniquely-owned deep value whose recursive Drop
    /// would overflow the stack here, mid-execution, long before
    /// run_main's shutdown teardown could run.
    fn pop_scope(&mut self) {
        if let Some(frame) = self.env.pop() {
            teardown_owned_values(frame.into_values().collect());
        }
    }

    fn bind(&mut self, name: &str, value: Value) {
        let replaced = self
            .env
            .last_mut()
            .map(|frame| frame.insert(name.to_string(), value));
        if let Some(Some(old)) = replaced {
            teardown_owned_values(vec![old]);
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
                let replaced = frame.insert(name.to_string(), value);
                if let Some(old) = replaced {
                    teardown_owned_values(vec![old]);
                }
                return true;
            }
        }
        false
    }

    // ------------------------------------------------------------- statements

    /// The one block executor. Runs statements, then the tail
    /// expression as the block's value. `enter_scope` distinguishes
    /// function bodies (parameter frame already pushed by the caller)
    /// from block/loop bodies (own frame). Control outcomes travel
    /// in the single `Control` channel: loops consume Break/Continue,
    /// function bodies unwrap Return, value contexts propagate all.
    fn exec_block(&mut self, block: &Block, enter_scope: bool) -> EvalResult {
        if enter_scope {
            self.push_scope();
        }
        let result = self.exec_block_inner(block);
        if enter_scope {
            self.pop_scope();
        }
        result
    }

    fn exec_block_inner(&mut self, block: &Block) -> EvalResult {
        for stmt in &block.stmts {
            self.exec_stmt(stmt)?;
        }
        match &block.tail {
            Some(expr) => self.eval(expr),
            None => Ok(Value::Nil),
        }
    }

    /// If `iter` is a positional `range(low, high)` call, evaluate
    /// its bounds once and return them for lazy iteration; anything
    /// else falls through to the materializing path. Bounds are
    /// evaluated exactly once, in order, mirroring builtin `range`
    /// (including its wrong-type trap code).
    fn try_eval_lazy_range(&mut self, iter: &Expr) -> Result<Option<(i64, i64)>, Control> {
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
        let low_value = self.eval(&args[0].value)?;
        let high_value = self.eval(&args[1].value)?;
        match (&low_value, &high_value) {
            (Value::Int(low), Value::Int(high)) => Ok(Some((*low, *high))),
            (other, _) if !matches!(other, Value::Int(_)) => {
                Err(Control::Trap(builtin_type_trap("range", other, iter.span)))
            }
            (_, other) => Err(Control::Trap(builtin_type_trap("range", other, iter.span))),
        }
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> StmtResult {
        self.tick(stmt.span())?;
        match stmt {
            Stmt::Let { name, value, .. } => {
                let evaluated = self.eval(value)?;
                self.bind(name, evaluated);
                Ok(())
            }
            Stmt::Assign { target, value, .. } => {
                let evaluated = self.eval(value)?;
                self.assign_place(target, evaluated)?;
                Ok(())
            }
            Stmt::Expr(expr) => {
                self.eval(expr)?;
                Ok(())
            }
            Stmt::Return { value, .. } => {
                let evaluated = match value {
                    Some(expr) => self.eval(expr)?,
                    None => Value::Nil,
                };
                Err(Control::Return(evaluated))
            }
            Stmt::While { cond, body, .. } => {
                loop {
                    self.tick(cond.span)?;
                    let condition = self.eval(cond)?;
                    if !matches!(condition, Value::Bool(true)) {
                        break;
                    }
                    match self.exec_block(body, true) {
                        Ok(_) | Err(Control::Continue) => {}
                        Err(Control::Break) => break,
                        Err(control) => return Err(control),
                    }
                }
                Ok(())
            }
            Stmt::For {
                name, iter, body, ..
            } => {
                if let Some((low, high)) = self.try_eval_lazy_range(iter)? {
                    // Lazy range: no materialized list (and no
                    // allocation charge for it); one tick per
                    // iteration mirrors the range builtin's
                    // per-element tick accounting.
                    let mut current = low;
                    while current < high {
                        self.tick(iter.span)?;
                        self.push_scope();
                        self.bind(name, Value::Int(current));
                        let result = self.exec_block(body, true);
                        self.pop_scope();
                        match result {
                            Ok(_) | Err(Control::Continue) => {}
                            Err(Control::Break) => break,
                            Err(control) => return Err(control),
                        }
                        match current.checked_add(1) {
                            Some(next) => current = next,
                            None => break,
                        }
                    }
                    return Ok(());
                }
                let iterable = self.eval(iter)?;
                let items = match &iterable {
                    Value::List(items) => items.borrow().clone(),
                    other => {
                        return Err(Control::Trap(Trap::new(
                            E0611,
                            format!("`for` cannot iterate over {}", other.type_name()),
                            iter.span,
                        )));
                    }
                };
                for item in items {
                    self.push_scope();
                    self.bind(name, item);
                    let result = self.exec_block(body, true);
                    self.pop_scope();
                    match result {
                        Ok(_) | Err(Control::Continue) => {}
                        Err(Control::Break) => break,
                        Err(control) => return Err(control),
                    }
                }
                Ok(())
            }
            Stmt::Break(_) => Err(Control::Break),
            Stmt::Continue(_) => Err(Control::Continue),
        }
    }

    fn assign_place(&mut self, target: &Expr, value: Value) -> StmtResult {
        match &target.kind {
            ExprKind::Path(path) if matches!(classify_path(path), PathClass::Single(_)) => {
                if self.assign(&path[0], value) {
                    Ok(())
                } else {
                    Err(Control::Trap(Trap::new(
                        E0612,
                        format!("cannot assign to unknown name `{}`", path[0]),
                        target.span,
                    )))
                }
            }
            ExprKind::Index(base, index) => {
                let base_value = self.eval(base)?;
                let index_value = self.eval(index)?;
                match &base_value {
                    Value::List(items) => {
                        let position = match index_value {
                            Value::Int(v) => v,
                            _ => {
                                return Err(Control::Trap(Trap::new(
                                    E0611,
                                    "list index must be Int",
                                    index.span,
                                )));
                            }
                        };
                        let mut guard = items.borrow_mut();
                        if position < 0 || position as usize >= guard.len() {
                            return Err(Control::Trap(Trap::new(
                                E0603,
                                format!(
                                    "list index {position} out of bounds (length {})",
                                    guard.len()
                                ),
                                target.span,
                            )));
                        }
                        guard[position as usize] = value;
                        Ok(())
                    }
                    Value::Map(map) => {
                        self.charge_key(&index_value, index.span)?;
                        let key = map_key(&index_value, index.span)?;
                        map.borrow_mut().insert(key, value);
                        Ok(())
                    }
                    other => Err(Control::Trap(Trap::new(
                        E0611,
                        format!("cannot index a {}", other.type_name()),
                        base.span,
                    ))),
                }
            }
            _ => Err(Control::Trap(Trap::new(
                E0606,
                "invalid assignment target at runtime",
                target.span,
            ))),
        }
    }

    // ------------------------------------------------------------ expressions

    fn eval(&mut self, expr: &Expr) -> EvalResult {
        self.tick(expr.span)?;
        match &expr.kind {
            ExprKind::Int(v) => Ok(Value::Int(*v)),
            ExprKind::Float(v) => Ok(Value::Float(*v)),
            ExprKind::Bool(v) => Ok(Value::Bool(*v)),
            ExprKind::Str(v) => {
                self.charge(16 + v.len() as u64, expr.span)?;
                Ok(Value::str(v.clone()))
            }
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
                let value = Value::str(out);
                self.charge_for(&value, expr.span)?;
                Ok(value)
            }
            ExprKind::Lambda(decl) => {
                // Capture the lambda's free variables that
                // resolve to currently visible locals, by
                // value (innermost binding wins); globals
                // resolve by name at call time and are not
                // captured. The free-variable set is shared
                // with the VM/native compilers so capture
                // sets, charges, and equality agree on all
                // engines.
                let free = crate::ast::lambda_free_vars(decl);
                let mut captures: BTreeMap<String, Value> = BTreeMap::new();
                for name in &free {
                    for frame in self.env.iter().rev() {
                        if let Some(value) = frame.get(name) {
                            captures.insert(name.clone(), value.clone());
                            break;
                        }
                    }
                }
                self.charge(closure_charge(&captures), expr.span)?;
                Ok(Value::Fn {
                    decl: Rc::new((**decl).clone()),
                    captures: Rc::new(captures),
                    vm_index: 0,
                })
            }
            ExprKind::Path(path) => self.eval_path(path, expr.span),
            ExprKind::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.eval(item)?);
                }
                self.charge(16 + 8 * values.len() as u64, expr.span)?;
                Ok(Value::list(values))
            }
            ExprKind::MapLit(entries) => {
                let mut map = BTreeMap::new();
                for (key_expr, value_expr) in entries {
                    let key_value = self.eval(key_expr)?;
                    self.charge_key(&key_value, key_expr.span)?;
                    let key = map_key(&key_value, key_expr.span)?;
                    let value = self.eval(value_expr)?;
                    map.insert(key, value);
                }
                self.charge(16 + 32 * entries.len() as u64, expr.span)?;
                Ok(Value::Map(Rc::new(RefCell::new(map))))
            }
            ExprKind::Field(base, field, field_span) => {
                let base_value = self.eval(base)?;
                match &base_value {
                    Value::Record(fields) => {
                        let guard = fields.borrow();
                        match guard.get(field) {
                            Some(value) => Ok(value.clone()),
                            None => Err(Control::Trap(Trap::new(
                                E0612,
                                format!("record has no field `{field}`"),
                                *field_span,
                            ))),
                        }
                    }
                    other => Err(Control::Trap(Trap::new(
                        E0611,
                        format!("type `{}` has no field `{field}`", other.type_name()),
                        *field_span,
                    ))),
                }
            }
            ExprKind::Index(base, index) => {
                let base_value = self.eval(base)?;
                let index_value = self.eval(index)?;
                match &base_value {
                    Value::List(items) => {
                        let position = match index_value {
                            Value::Int(v) => v,
                            _ => {
                                return Err(Control::Trap(Trap::new(
                                    E0611,
                                    "list index must be Int",
                                    index.span,
                                )));
                            }
                        };
                        let guard = items.borrow();
                        if position < 0 || position as usize >= guard.len() {
                            return Err(Control::Trap(Trap::new(
                                E0603,
                                format!(
                                    "list index {position} out of bounds (length {})",
                                    guard.len()
                                ),
                                expr.span,
                            )));
                        }
                        Ok(guard[position as usize].clone())
                    }
                    Value::Map(map) => {
                        self.charge_key(&index_value, index.span)?;
                        let key = map_key(&index_value, index.span)?;
                        let guard = map.borrow();
                        match guard.get(&key) {
                            Some(value) => Ok(value.clone()),
                            None => Err(Control::Trap(
                                Trap::new(
                                    E0604,
                                    format!("map has no key {}", key.render()),
                                    expr.span,
                                )
                                .help("Use `get(map, key)` when a missing key is expected."),
                            )),
                        }
                    }
                    other => Err(Control::Trap(Trap::new(
                        E0611,
                        format!("cannot index a {}", other.type_name()),
                        base.span,
                    ))),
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
                        .ok_or_else(|| Control::Trap(overflow_trap(expr.span))),
                    (UnOp::Neg, Value::Float(v)) => Ok(Value::Float(-v)),
                    (_, other) => Err(Control::Trap(Trap::new(
                        E0611,
                        format!("operator cannot be applied to {}", other.type_name()),
                        expr.span,
                    ))),
                }
            }
            ExprKind::Binary(op, lhs, rhs) => self.eval_binary(*op, lhs, rhs, expr.span),
            ExprKind::If(cond, then_block, else_block) => {
                let condition = self.eval(cond)?;
                if matches!(condition, Value::Bool(true)) {
                    self.exec_block(then_block, true)
                } else if let Some(block) = else_block {
                    self.exec_block(block, true)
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
                Err(Control::Trap(Trap::new(
                    E0610,
                    "no match arm matched at runtime (checker should have caught this)",
                    expr.span,
                )))
            }
            ExprKind::Block(block) => self.exec_block(block, true),
            ExprKind::Try(inner) => {
                let value = self.eval(inner)?;
                match &value {
                    Value::Result(true, payload) => Ok((**payload).clone()),
                    Value::Result(false, _) => Err(Control::Return(value.clone())),
                    Value::Option(Some(payload)) => Ok((**payload).clone()),
                    Value::Option(None) => Err(Control::Return(value.clone())),
                    _ => Err(Control::Trap(Trap::new(
                        E0609,
                        "`?` applied to a non-Result/Option value",
                        expr.span,
                    ))),
                }
            }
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
                        E0611,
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
                    .ok_or_else(|| Control::Trap(overflow_trap(span))),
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
                _ => Err(Control::Trap(binop_type_trap(op, &left, &right, span))),
            },
            BinOp::Sub => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_sub(*b)
                    .map(Value::Int)
                    .ok_or_else(|| Control::Trap(overflow_trap(span))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a - b)),
                _ => Err(Control::Trap(binop_type_trap(op, &left, &right, span))),
            },
            BinOp::Mul => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => a
                    .checked_mul(*b)
                    .map(Value::Int)
                    .ok_or_else(|| Control::Trap(overflow_trap(span))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a * b)),
                _ => Err(Control::Trap(binop_type_trap(op, &left, &right, span))),
            },
            BinOp::Div => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => {
                    if *b == 0 {
                        return Err(Control::Trap(div_zero_trap(span)));
                    }
                    a.checked_div(*b)
                        .map(Value::Int)
                        .ok_or_else(|| Control::Trap(overflow_trap(span)))
                }
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a / b)),
                _ => Err(Control::Trap(binop_type_trap(op, &left, &right, span))),
            },
            BinOp::Rem => match (&left, &right) {
                (Value::Int(a), Value::Int(b)) => {
                    if *b == 0 {
                        return Err(Control::Trap(div_zero_trap(span)));
                    }
                    a.checked_rem(*b)
                        .map(Value::Int)
                        .ok_or_else(|| Control::Trap(overflow_trap(span)))
                }
                _ => Err(Control::Trap(binop_type_trap(op, &left, &right, span))),
            },
            BinOp::And | BinOp::Or => unreachable!("handled above"),
        }
    }

    fn eval_path(&mut self, path: &[String], span: Span) -> EvalResult {
        if path.is_empty() {
            return Ok(Value::Nil);
        }
        match classify_path(path) {
            PathClass::Single(name) => {
                if let Some(value) = self.lookup(name) {
                    return Ok(value);
                }
                if BuiltinCtor::from_single(name) == Some(BuiltinCtor::None) {
                    return Ok(Value::Option(None));
                }
                Err(Control::Trap(Trap::new(
                    E0612,
                    format!("unknown name `{name}` at runtime"),
                    span,
                )))
            }
            class => {
                // Dotted: variable field chain first, then namespaces.
                let root: &str = match class {
                    PathClass::Pair(namespace, _) => namespace,
                    PathClass::Chain(segments) => &segments[0],
                    PathClass::Single(_) => unreachable!("handled above"),
                };
                if let Some(mut value) = self.lookup(root) {
                    for field in &path[1..] {
                        value = match &value {
                            Value::Record(fields) => {
                                let guard = fields.borrow();
                                match guard.get(field) {
                                    Some(inner) => inner.clone(),
                                    None => {
                                        return Err(Control::Trap(Trap::new(
                                            E0612,
                                            format!("record has no field `{field}`"),
                                            span,
                                        )));
                                    }
                                }
                            }
                            other => {
                                return Err(Control::Trap(Trap::new(
                                    E0611,
                                    format!("type `{}` has no field `{field}`", other.type_name()),
                                    span,
                                )));
                            }
                        };
                    }
                    return Ok(value);
                }
                if let PathClass::Pair(namespace, member) = class {
                    if BuiltinCtor::from_qualified(namespace, member) == Some(BuiltinCtor::None) {
                        return Ok(Value::Option(None));
                    }
                    if self.checked.enums.contains_key(namespace) {
                        return Ok(Value::Enum {
                            enum_name: Rc::from(namespace),
                            variant: Rc::from(member),
                            payload: Rc::new(Vec::new()),
                        });
                    }
                }
                Err(Control::Trap(Trap::new(
                    E0612,
                    format!("unknown path `{}` at runtime", path.join(".")),
                    span,
                )))
            }
        }
    }

    fn eval_call(&mut self, callee: &Expr, args: &[Arg], span: Span) -> EvalResult {
        let ExprKind::Path(path) = &callee.kind else {
            // Non-path callees are closure calls (the checker
            // admits only `fn`-typed callees here).
            let callee_value = self.eval(callee)?;
            return match &callee_value {
                Value::Fn { decl, captures, .. } => {
                    let decl = Rc::clone(decl);
                    let captures = Rc::clone(captures);
                    let mut values = Vec::with_capacity(args.len());
                    for arg in args {
                        values.push(self.eval(&arg.value)?);
                    }
                    self.call_closure(&decl, &captures, values, span)
                }
                _ => Err(Control::Trap(Trap::new(
                    E0606,
                    "expression is not callable at runtime",
                    callee.span,
                ))),
            };
        };
        if matches!(classify_path(path), PathClass::Single(_)) {
            let name = path[0].clone();
            if let Some(builtin) = Builtin::lookup(&name) {
                return self.eval_builtin(builtin, args, span);
            }
            if self.functions.contains_key(&name) {
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(self.eval(&arg.value)?);
                }
                return self.call_function(&name, values, span);
            }
            match BuiltinCtor::from_single(&name) {
                Some(BuiltinCtor::Some) => {
                    let value = self.eval_single(args, span)?;
                    self.charge(16, span)?;
                    return Ok(Value::Option(Some(Box::new(value))));
                }
                Some(BuiltinCtor::Ok) => {
                    let value = self.eval_single(args, span)?;
                    self.charge(16, span)?;
                    return Ok(Value::Result(true, Box::new(value)));
                }
                Some(BuiltinCtor::Err) => {
                    let value = self.eval_single(args, span)?;
                    self.charge(16, span)?;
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
                self.charge(16 + 32 * fields.len() as u64, span)?;
                return Ok(Value::Record(Rc::new(RefCell::new(fields))));
            }
            // A local/global of `fn` type called by name.
            if let Ok(value) = self.eval_path(path, span)
                && let Value::Fn { decl, captures, .. } = &value
            {
                let decl = Rc::clone(decl);
                let captures = Rc::clone(captures);
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(self.eval(&arg.value)?);
                }
                return self.call_closure(&decl, &captures, values, span);
            }
            return Err(Control::Trap(Trap::new(
                E0612,
                format!("unknown function `{name}` at runtime"),
                span,
            )));
        }
        if let PathClass::Pair(namespace, member) = classify_path(path) {
            match BuiltinCtor::from_qualified(namespace, member) {
                Some(BuiltinCtor::None) => return Ok(Value::Option(None)),
                Some(BuiltinCtor::Some) => {
                    let value = self.eval_single(args, span)?;
                    self.charge(16, span)?;
                    return Ok(Value::Option(Some(Box::new(value))));
                }
                Some(BuiltinCtor::Ok) => {
                    let value = self.eval_single(args, span)?;
                    self.charge(16, span)?;
                    return Ok(Value::Result(true, Box::new(value)));
                }
                Some(BuiltinCtor::Err) => {
                    let value = self.eval_single(args, span)?;
                    self.charge(16, span)?;
                    return Ok(Value::Result(false, Box::new(value)));
                }
                None => {}
            }
            if self.checked.enums.contains_key(namespace) {
                let mut payload = Vec::with_capacity(args.len());
                for arg in args {
                    payload.push(self.eval(&arg.value)?);
                }
                self.charge(
                    16 + namespace.len() as u64 + member.len() as u64 + 8 * payload.len() as u64,
                    span,
                )?;
                return Ok(Value::Enum {
                    enum_name: Rc::from(namespace),
                    variant: Rc::from(member),
                    payload: Rc::new(payload),
                });
            }
        }
        Err(Control::Trap(Trap::new(
            E0612,
            format!("unknown callable `{}` at runtime", path.join(".")),
            span,
        )))
    }

    fn eval_single(&mut self, args: &[Arg], span: Span) -> EvalResult {
        match args.first() {
            Some(arg) => self.eval(&arg.value),
            None => Err(Control::Trap(Trap::new(
                E0606,
                "constructor requires an argument",
                span,
            ))),
        }
    }

    fn call_function(&mut self, name: &str, arg_values: Vec<Value>, span: Span) -> EvalResult {
        let decl = *self
            .functions
            .get(name)
            .ok_or_else(|| Trap::new(E0612, format!("unknown function `{name}`"), span))?;
        if self.depth >= self.policy.max_depth {
            return Err(Control::Trap(Trap::new(
                E0702,
                format!("maximum call depth ({}) exceeded", self.policy.max_depth),
                span,
            )));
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
                    return Err(Control::Trap(Trap::new(
                        E0501,
                        format!("`requires` of `{}` evaluated to false", decl.name),
                        condition.span,
                    )));
                }
                Err(trap) => {
                    self.pop_scope();
                    return Err(trap);
                }
            }
        }
        // Body. `return` statements and `?` propagations arrive on
        // the Control channel; postconditions still run for both.
        let body_result = self.exec_block(&decl.body, false);
        let value = match body_result {
            Ok(value) => value,
            Err(Control::Return(value)) => value,
            Err(Control::Break) | Err(Control::Continue) => {
                self.pop_scope();
                return Err(Control::Trap(Trap::new(
                    E0608,
                    "loop control escaped its function",
                    span,
                )));
            }
            Err(control) => {
                self.pop_scope();
                return Err(control);
            }
        };
        // Postconditions see `result`.
        if !decl.ensures.is_empty() {
            self.bind("result", value.clone());
            for condition in &decl.ensures {
                match self.eval(condition) {
                    Ok(Value::Bool(true)) => {}
                    Ok(_) => {
                        self.pop_scope();
                        return Err(Control::Trap(Trap::new(
                            E0502,
                            format!("`ensures` of `{}` evaluated to false", decl.name),
                            condition.span,
                        )));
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

    /// Call a closure value: depth accounting mirrors named
    /// calls (E0702 past `max_depth`).
    fn call_closure(
        &mut self,
        decl: &LambdaDecl,
        captures: &BTreeMap<String, Value>,
        arg_values: Vec<Value>,
        span: Span,
    ) -> EvalResult {
        if self.depth >= self.policy.max_depth {
            return Err(Control::Trap(Trap::new(
                E0702,
                format!("maximum call depth ({}) exceeded", self.policy.max_depth),
                span,
            )));
        }
        self.depth += 1;
        let result = self.call_closure_inner(decl, captures, arg_values, span);
        self.depth -= 1;
        result
    }

    /// Closure body execution mirrors `call_function_inner`
    /// minus contracts (lambdas have none): captures frame
    /// below the parameter frame, `return`/`?` escapes are
    /// consumed at this boundary, loop-control escapes trap
    /// E0608.
    fn call_closure_inner(
        &mut self,
        decl: &LambdaDecl,
        captures: &BTreeMap<String, Value>,
        arg_values: Vec<Value>,
        span: Span,
    ) -> EvalResult {
        self.push_scope();
        for (name, value) in captures {
            self.bind(name, value.clone());
        }
        self.push_scope();
        for (param, value) in decl.params.iter().zip(arg_values) {
            self.bind(&param.name, value);
        }
        let body_result = self.exec_block(&decl.body, false);
        let value = match body_result {
            Ok(value) => value,
            Err(Control::Return(value)) => value,
            Err(Control::Break) | Err(Control::Continue) => {
                self.pop_scope();
                self.pop_scope();
                return Err(Control::Trap(Trap::new(
                    E0608,
                    "loop control escaped its function",
                    span,
                )));
            }
            Err(control) => {
                self.pop_scope();
                self.pop_scope();
                return Err(control);
            }
        };
        self.pop_scope();
        self.pop_scope();
        Ok(value)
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
                    Value::Option(Some(inner))
                        if BuiltinCtor::from_single(last) == Some(BuiltinCtor::Some) =>
                    {
                        args.len() == 1 && self.match_pattern(&args[0], inner)
                    }
                    Value::Option(None) => {
                        BuiltinCtor::from_single(last) == Some(BuiltinCtor::None) && args.is_empty()
                    }
                    Value::Result(true, inner)
                        if BuiltinCtor::from_single(last) == Some(BuiltinCtor::Ok) =>
                    {
                        args.len() == 1 && self.match_pattern(&args[0], inner)
                    }
                    Value::Result(false, inner)
                        if BuiltinCtor::from_single(last) == Some(BuiltinCtor::Err) =>
                    {
                        args.len() == 1 && self.match_pattern(&args[0], inner)
                    }
                    Value::Enum {
                        variant, payload, ..
                    } => {
                        if &**variant != last || payload.len() != args.len() {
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

    // --------------------------------------------------------------- builtins

    /// Builtins charge their result under the allocation model
    /// (fresh strings/containers count at their charged size;
    /// `push` additionally charges its new slot). Results are
    /// charged after execution: a trap here discards the run, so
    /// the mutation-then-trap order is unobservable.
    fn eval_builtin(&mut self, builtin: Builtin, args: &[Arg], span: Span) -> EvalResult {
        // Effect gate before argument evaluation (denied builtins
        // must not evaluate their arguments — pinned by
        // denied_builtin_traps_before_evaluating_its_arguments).
        // execute_builtin re-checks through the host trait for
        // engines whose callers evaluate args differently.
        if let Some(effect) = builtin.effect() {
            self.require_effect(effect, span)?;
        }
        let mut values: Vec<Value> = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.eval(&arg.value)?);
        }
        // Sentinel slot: out-of-range reads in execute_builtin
        // clamp to this Nil (static promotion no longer applies
        // now that Value implements Drop).
        values.push(Value::Nil);
        let mut arg_spans: Vec<Span> = args.iter().map(|arg| arg.value.span).collect();
        arg_spans.push(span);
        let result = execute_builtin(self, builtin, &values, &arg_spans, span)?;
        self.charge_for(&result, span)?;
        if builtin == Builtin::Push {
            self.charge(8, span)?;
        }
        Ok(result)
    }
}

pub(crate) fn pop_value(items: &Rc<RefCell<Vec<Value>>>) -> Value {
    match items.borrow_mut().pop() {
        Some(value) => Value::Option(Some(Box::new(value))),
        None => Value::Option(None),
    }
}

fn value_type_label(value: &Value) -> String {
    match value {
        Value::Enum { enum_name, .. } => enum_name.to_string(),
        Value::List(items) => match items.borrow().first() {
            Some(first) => format!("List<{}>", value_type_label(first)),
            None => "List".to_string(),
        },
        _ => value.type_name().to_string(),
    }
}

fn str_predicate(
    name: &str,
    haystack: &Value,
    needle: &Value,
    span: Span,
    predicate: fn(&str, &str) -> bool,
) -> EvalResult {
    match (haystack, needle) {
        (Value::Str(text), Value::Str(part)) => Ok(Value::Bool(predicate(text, part))),
        (other, _) => Err(Control::Trap(builtin_type_trap(name, other, span))),
    }
}

pub(crate) fn compare_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Str(x), Value::Str(y)) => Some((**x).cmp(y)),
        _ => None,
    }
}

pub(crate) fn map_key(value: &Value, span: Span) -> Result<MapKey, Trap> {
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

pub(crate) fn overflow_trap(span: Span) -> Trap {
    Trap::new(E0601, "integer overflow", span)
        .help("Magilingua never wraps silently; restructure the computation or use Float.")
}

pub(crate) fn div_zero_trap(span: Span) -> Trap {
    Trap::new(E0602, "division by zero", span)
}

pub(crate) fn binop_type_trap(op: BinOp, left: &Value, right: &Value, span: Span) -> Trap {
    Trap::new(
        E0611,
        format!(
            "operator `{}` cannot combine `{}` and `{}`",
            op.symbol(),
            left.type_name(),
            right.type_name()
        ),
        span,
    )
}

pub(crate) fn builtin_type_trap(name: &str, value: &Value, span: Span) -> Trap {
    Trap::new(
        E0611,
        format!("`{name}` cannot be applied to a {}", value.type_name()),
        span,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eq(a: &Value, b: &Value) -> bool {
        values_equal(a, b, Span::point(0)).expect("shallow equality must not trap")
    }

    #[test]
    fn format_float_cases() {
        assert_eq!(format_float(1.0), "1.0");
        assert_eq!(format_float(0.0), "0.0");
        assert_eq!(format_float(-2.5), "-2.5");
        assert_eq!(format_float(f64::INFINITY), "0.0");
        assert_eq!(format_float(f64::NAN), "0.0");
        assert_eq!(format_float(1e17), "100000000000000000.0");
        assert_eq!(format_float(1e16), "10000000000000000.0");
    }

    #[test]
    fn values_equal_scalars_and_containers() {
        assert!(eq(&Value::Int(3), &Value::Int(3)));
        assert!(!eq(&Value::Int(3), &Value::Int(4)));
        assert!(!eq(&Value::Int(3), &Value::str("3")));
        assert!(eq(&Value::Nil, &Value::Nil));
        let lhs = Value::list(vec![Value::Int(1), Value::str("a")]);
        let rhs = Value::list(vec![Value::Int(1), Value::str("a")]);
        assert!(eq(&lhs, &rhs));
        let shorter = Value::list(vec![Value::Int(1)]);
        assert!(!eq(&lhs, &shorter));
        let map_a = Value::Map(Rc::new(RefCell::new(BTreeMap::from([
            (MapKey::Str("a".to_string()), Value::Int(1)),
            (MapKey::Int(2), Value::Bool(true)),
        ]))));
        let map_b = Value::Map(Rc::new(RefCell::new(BTreeMap::from([
            (MapKey::Int(2), Value::Bool(true)),
            (MapKey::Str("a".to_string()), Value::Int(1)),
        ]))));
        assert!(eq(&map_a, &map_b));
        let rec_a = Value::Record(Rc::new(RefCell::new(BTreeMap::from([(
            "x".to_string(),
            Value::Int(1),
        )]))));
        let rec_b = Value::Record(Rc::new(RefCell::new(BTreeMap::from([(
            "x".to_string(),
            Value::Int(2),
        )]))));
        assert!(!eq(&rec_a, &rec_b));
        assert!(eq(
            &Value::Option(Some(Box::new(Value::Int(1)))),
            &Value::Option(Some(Box::new(Value::Int(1))))
        ));
        assert!(!eq(
            &Value::Option(Some(Box::new(Value::Int(1)))),
            &Value::Option(None)
        ));
        assert!(eq(
            &Value::Result(false, Box::new(Value::str("e"))),
            &Value::Result(false, Box::new(Value::str("e")))
        ));
        assert!(!eq(
            &Value::Result(true, Box::new(Value::Int(1))),
            &Value::Result(false, Box::new(Value::Int(1)))
        ));
        let enum_a = Value::Enum {
            enum_name: Rc::from("T"),
            variant: Rc::from("Node"),
            payload: Rc::new(vec![Value::Int(1)]),
        };
        let enum_b = Value::Enum {
            enum_name: Rc::from("T"),
            variant: Rc::from("Leaf"),
            payload: Rc::new(vec![Value::Int(1)]),
        };
        assert!(!eq(&enum_a, &enum_b));
    }

    #[test]
    fn values_equal_shared_list_is_true_without_recursion() {
        let shared = Value::list(vec![Value::Int(1)]);
        let a = Value::list(vec![shared.clone()]);
        let b = Value::list(vec![shared]);
        assert!(eq(&a, &b));
    }

    #[test]
    fn values_equal_depth_overflow_traps_e0607() {
        let mut a = Value::Int(0);
        let mut b = Value::Int(0);
        for _ in 0..600 {
            a = Value::list(vec![a]);
            b = Value::list(vec![b]);
        }
        match values_equal(&a, &b, Span::point(0)) {
            Err(Control::Trap(trap)) => assert_eq!(trap.code, crate::diag::E0607),
            other => panic!("expected E0607 trap, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    #[test]
    fn cyclic_list_renders_with_elision_not_recursion() {
        let cyclic = Value::list(vec![Value::Int(1)]);
        if let Value::List(items) = &cyclic {
            items.borrow_mut().push(cyclic.clone());
        }
        assert_eq!(cyclic.display(), "[1, …]");
        assert_eq!(cyclic.debug(), cyclic.display());
    }

    #[test]
    fn deep_values_elide_at_the_equality_depth_bound() {
        let mut deep = Value::Int(0);
        for _ in 0..600 {
            deep = Value::list(vec![deep]);
        }
        let text = deep.display();
        assert!(text.contains('…'), "600-deep render must elide: {text:.80}");
        assert!(
            !text.contains('0'),
            "leaf past the bound must be elided: {text:.80}"
        );
    }

    #[test]
    fn shared_dag_rendering_stops_at_node_budget() {
        // Doubling through shared Rc lists: naive rendering would
        // expand 2^20 leaves; the node budget elides past 10,000
        // nodes so output stays bounded.
        let mut dag = Value::list(vec![Value::Int(1)]);
        for _ in 0..20 {
            dag = Value::list(vec![dag.clone(), dag.clone()]);
        }
        let text = dag.display();
        assert!(
            text.contains('…'),
            "DAG render must elide at the node budget"
        );
        assert!(
            text.len() < 100_000,
            "render must stay bounded, got {} bytes",
            text.len()
        );
    }

    #[test]
    fn shallow_rendering_unchanged() {
        let value = Value::list(vec![Value::str("a"), Value::Int(1)]);
        assert_eq!(value.display(), "[\"a\", 1]");
        assert_eq!(Value::str("a").display(), "a");
        assert_eq!(Value::str("a").debug(), "\"a\"");
        assert_eq!(
            Value::Option(Some(Box::new(Value::str("x")))).display(),
            "Option.Some(\"x\")"
        );
    }
}

#[cfg(test)]
mod alloc_tests {
    use super::*;

    #[test]
    fn charged_size_counts_shared_enum_payload_once() {
        // Enum clones are Rc bumps (payload + names), so charging
        // a container holding the same enum twice counts the
        // payload once: enum = 16 + 1 + 1 + (16 + 16) = 50;
        // outer list = 32 + 50 + (16 + 1 + 1) = 100.
        let payload = Rc::new(vec![Value::Int(1), Value::Int(2)]);
        let e = Value::Enum {
            enum_name: Rc::from("T"),
            variant: Rc::from("V"),
            payload,
        };
        let outer = Value::list(vec![e.clone(), e]);
        assert_eq!(charged_size(&outer, &mut HashSet::new()), 100);
        // And equality shortcut: same payload Rc compares equal
        // without walking it.
        let same = Value::list(vec![outer.clone()]);
        let _ = same;
    }

    #[test]
    fn charged_size_counts_shared_containers_once() {
        let shared = Value::list(vec![Value::Int(1)]);
        // shared alone: 16 overhead + 8 slot + 16 (Int) = 40.
        assert_eq!(charged_size(&shared, &mut HashSet::new()), 40);
        // Outer charges its own 16 + 2 slots, then the shared list
        // once; the second reference is already-seen and free.
        let outer = Value::list(vec![shared.clone(), shared]);
        assert_eq!(charged_size(&outer, &mut HashSet::new()), 72);
        assert_eq!(charged_size(&Value::str("abcd"), &mut HashSet::new()), 20);
        assert_eq!(charged_size(&Value::Nil, &mut HashSet::new()), 16);
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    #[test]
    fn teardown_deep_rc_chain_does_not_recurse() {
        let mut deep = Value::Int(0);
        for _ in 0..100_000 {
            deep = Value::list(vec![deep]);
        }
        teardown_owned_values(vec![deep]);
    }

    #[test]
    fn teardown_cyclic_value_terminates() {
        let cyclic = Value::list(vec![Value::Int(1)]);
        if let Value::List(items) = &cyclic {
            items.borrow_mut().push(cyclic.clone());
        }
        teardown_owned_values(vec![cyclic]);
    }
}

#[cfg(test)]
mod granular_code_tests {
    use super::*;

    fn empty_checked() -> Checked {
        Checked {
            enums: BTreeMap::new(),
            aliases: BTreeMap::new(),
            functions: BTreeMap::new(),
            globals: BTreeMap::new(),
            tests: Vec::new(),
            docs: BTreeMap::new(),
            effects: BTreeMap::new(),
            startup_effects: BTreeSet::new(),
            main_effects: BTreeSet::new(),
        }
    }

    fn trap_code_for(stmt: Stmt) -> String {
        let program = Program {
            items: vec![Item::Fn(FnDecl {
                name: "main".to_string(),
                name_span: Span::point(0),
                params: Vec::new(),
                ret: None,
                effects: None,
                effect_spans: Vec::new(),
                requires: Vec::new(),
                ensures: Vec::new(),
                body: Block {
                    stmts: vec![stmt],
                    tail: None,
                    span: Span::point(0),
                },
                span: Span::point(0),
            })],
            comments: Vec::new(),
        };
        let checked = empty_checked();
        run_main(&program, &checked, Policy::default())
            .trap
            .expect("statement must trap")
            .code
    }

    fn expr_stmt(expr: Expr) -> Stmt {
        Stmt::Expr(expr)
    }

    #[test]
    fn loop_control_escape_traps_e0608() {
        assert_eq!(
            trap_code_for(Stmt::Break(Span::point(0))),
            crate::diag::E0608
        );
        assert_eq!(
            trap_code_for(Stmt::Continue(Span::point(0))),
            crate::diag::E0608
        );
    }

    #[test]
    fn try_on_non_result_traps_e0609() {
        let expr = Expr::new(
            ExprKind::Try(Box::new(Expr::new(ExprKind::Int(1), Span::point(0)))),
            Span::point(0),
        );
        assert_eq!(trap_code_for(expr_stmt(expr)), crate::diag::E0609);
    }

    #[test]
    fn unmatched_match_traps_e0610() {
        let arm = MatchArm {
            pattern: Pattern::Int(2, Span::point(0)),
            guard: None,
            body: Box::new(Expr::new(ExprKind::Int(3), Span::point(0))),
            span: Span::point(0),
        };
        let expr = Expr::new(
            ExprKind::Match(
                Box::new(Expr::new(ExprKind::Int(1), Span::point(0))),
                vec![arm],
            ),
            Span::point(0),
        );
        assert_eq!(trap_code_for(expr_stmt(expr)), crate::diag::E0610);
    }

    #[test]
    fn wrong_operand_type_traps_e0611() {
        let expr = Expr::new(
            ExprKind::Binary(
                BinOp::Add,
                Box::new(Expr::new(ExprKind::Int(1), Span::point(0))),
                Box::new(Expr::new(ExprKind::Str("a".to_string()), Span::point(0))),
            ),
            Span::point(0),
        );
        assert_eq!(trap_code_for(expr_stmt(expr)), crate::diag::E0611);
    }

    #[test]
    fn unknown_name_traps_e0612() {
        let expr = Expr::new(ExprKind::Path(vec!["missing".to_string()]), Span::point(0));
        assert_eq!(trap_code_for(expr_stmt(expr)), crate::diag::E0612);
    }

    #[test]
    fn non_callable_still_traps_e0606() {
        let expr = Expr::new(
            ExprKind::Call(
                Box::new(Expr::new(ExprKind::Int(1), Span::point(0))),
                Vec::new(),
            ),
            Span::point(0),
        );
        assert_eq!(trap_code_for(expr_stmt(expr)), crate::diag::E0606);
    }
}

#[cfg(test)]
mod host_effects_tests {
    use super::*;

    /// In-memory recording host: proves the seam without the
    /// real filesystem (the policy fs_root points nowhere).
    #[derive(Debug, Default)]
    struct MemFs {
        files: RefCell<BTreeMap<String, String>>,
        log: RefCell<Vec<String>>,
    }

    impl HostEffects for MemFs {
        fn read_file(&self, path: &str) -> Result<String, String> {
            self.log.borrow_mut().push(format!("read {path}"));
            self.files
                .borrow()
                .get(path)
                .cloned()
                .ok_or_else(|| format!("no such file: {path}"))
        }

        fn write_file(&self, path: &str, contents: &str) -> Result<(), String> {
            self.log.borrow_mut().push(format!("write {path}"));
            self.files
                .borrow_mut()
                .insert(path.to_string(), contents.to_string());
            Ok(())
        }
    }

    fn run_with<H: HostEffects + 'static>(
        src: &str,
        allowed: &[Effect],
        host: Option<Rc<H>>,
        engine: Engine,
    ) -> RunResult {
        let loaded = crate::load("host-effects-test.magilingua", src);
        assert!(
            !loaded.has_errors(),
            "program must check: {}",
            crate::render_diagnostics(&loaded)
        );
        let (program, checked) = loaded.ready().expect("checked program");
        let host_dyn: Option<Rc<dyn HostEffects>> = host.map(|h| h as Rc<dyn HostEffects>);
        let policy = Policy {
            engine,
            allowed_effects: allowed.iter().copied().collect(),
            fs_root: PathBuf::from("/nonexistent-magilingua-host-test-root"),
            host_effects: host_dyn,
            ..Policy::default()
        };
        run_main(program, checked, policy)
    }

    const ROUND_TRIP: &str = concat!(
        "fn main() {\n",
        "    match write_file(\"a.txt\", \"hello\") {\n",
        "        Result.Ok(_) => print(\"written\"),\n",
        "        Result.Err(e) => print(f\"werr {e}\"),\n",
        "    }\n",
        "    match read_file(\"a.txt\") {\n",
        "        Result.Ok(t) => print(t),\n",
        "        Result.Err(e) => print(f\"rerr {e}\"),\n",
        "    }\n",
        "    match read_file(\"missing.txt\") {\n",
        "        Result.Ok(_) => print(\"unexpected\"),\n",
        "        Result.Err(e) => print(f\"err {e}\"),\n",
        "    }\n",
        "}\n",
    );

    #[test]
    fn host_effects_round_trip_both_engines() {
        for engine in [Engine::Tree, Engine::Vm] {
            let host = Rc::new(MemFs::default());
            let result = run_with(
                ROUND_TRIP,
                &[Effect::Io, Effect::Fs],
                Some(host.clone()),
                engine,
            );
            assert!(
                result.trap.is_none(),
                "{engine:?} trapped: {:?}",
                result.trap
            );
            assert_eq!(
                result.output, "written\nhello\nerr no such file: missing.txt\n",
                "{engine:?}"
            );
            assert_eq!(
                *host.log.borrow(),
                ["write a.txt", "read a.txt", "read missing.txt"],
                "{engine:?}"
            );
            assert_eq!(
                host.files.borrow().get("a.txt").map(String::as_str),
                Some("hello"),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn denied_fs_never_reaches_host() {
        // The capability gate still fires before the host seam:
        // without the `fs` effect the host is never consulted.
        for engine in [Engine::Tree, Engine::Vm] {
            let host = Rc::new(MemFs::default());
            let result = run_with(ROUND_TRIP, &[Effect::Io], Some(host.clone()), engine);
            let trap = result.trap.expect("fs denial must trap");
            assert_eq!(trap.code, crate::diag::E0401, "{engine:?}");
            assert_eq!(result.output, "", "{engine:?}");
            assert!(
                host.log.borrow().is_empty(),
                "{engine:?}: host consulted despite denial"
            );
            assert!(host.files.borrow().is_empty(), "{engine:?}");
        }
    }

    #[test]
    fn native_engine_rejects_host_effects() {
        // The generated binary performs its own sandboxed fs and
        // cannot consult a library host: fail closed E0705
        // rather than silently bypassing the seam. The host is
        // never consulted.
        let host = Rc::new(MemFs::default());
        let result = run_with(
            ROUND_TRIP,
            &[Effect::Io, Effect::Fs],
            Some(host.clone()),
            Engine::Native,
        );
        let trap = result.trap.expect("native+host must fail closed");
        assert_eq!(trap.code, crate::diag::E0705);
        assert!(
            trap.message.contains("host effects"),
            "unexpected message: {}",
            trap.message
        );
        assert_eq!(result.output, "");
        assert!(
            host.log.borrow().is_empty(),
            "host consulted on native engine"
        );
        assert!(host.files.borrow().is_empty());

        // BootOnly (no `main`) never runs user code, so the
        // missing-main diagnostic keeps priority over the guard.
        let host = Rc::new(MemFs::default());
        let result = run_with(
            "fn not_main() { }\n",
            &[Effect::Io, Effect::Fs],
            Some(host.clone()),
            Engine::Native,
        );
        let trap = result.trap.expect("missing main must trap");
        assert_eq!(trap.code, crate::diag::E0308);
        assert!(host.log.borrow().is_empty());
    }

    /// Scripted time/rand host: a fixed clock and a queue of
    /// entropy words, every consultation logged. Its filesystem
    /// methods are inert (these tests never call them).
    #[derive(Debug)]
    struct FakeTimeRand {
        clock: i64,
        words: RefCell<std::collections::VecDeque<u64>>,
        log: RefCell<Vec<String>>,
    }

    impl FakeTimeRand {
        fn new(clock: i64, words: &[u64]) -> Self {
            FakeTimeRand {
                clock,
                words: RefCell::new(words.iter().copied().collect()),
                log: RefCell::new(Vec::new()),
            }
        }
    }

    impl HostEffects for FakeTimeRand {
        fn read_file(&self, _path: &str) -> Result<String, String> {
            Err("fake host has no filesystem".to_string())
        }

        fn write_file(&self, _path: &str, _contents: &str) -> Result<(), String> {
            Err("fake host has no filesystem".to_string())
        }

        fn clock_ms(&self) -> Option<i64> {
            self.log.borrow_mut().push("clock".to_string());
            Some(self.clock)
        }

        fn next_u64(&self) -> Option<u64> {
            self.log.borrow_mut().push("rand".to_string());
            self.words.borrow_mut().pop_front()
        }
    }

    const TIME_RAND_PROGRAM: &str = concat!(
        "fn main() {\n",
        "    print(str(clock_ms()))\n",
        "    print(str(rand_int(0, 100)))\n",
        "    print(str(rand_int(0, 100)))\n",
        "    print(str(clock_ms()))\n",
        "}\n",
    );

    #[test]
    fn host_clock_and_rand_both_engines() {
        // Scripted words 7 and 142 map through rand_int(0, 100)
        // to 7 and 42; the fixed clock answers both reads.
        for engine in [Engine::Tree, Engine::Vm] {
            let host = Rc::new(FakeTimeRand::new(42_424_242, &[7, 142]));
            let result = run_with(
                TIME_RAND_PROGRAM,
                &[Effect::Io, Effect::Time, Effect::Rand],
                Some(host.clone()),
                engine,
            );
            assert!(
                result.trap.is_none(),
                "{engine:?} trapped: {:?}",
                result.trap
            );
            assert_eq!(result.output, "42424242\n7\n42\n42424242\n", "{engine:?}");
            assert_eq!(
                *host.log.borrow(),
                ["clock", "rand", "rand", "clock"],
                "{engine:?}"
            );
        }
    }

    #[test]
    fn denied_time_and_rand_never_reach_host() {
        for engine in [Engine::Tree, Engine::Vm] {
            // No `time` grant: the first clock read traps before
            // the host is consulted.
            let host = Rc::new(FakeTimeRand::new(42_424_242, &[7]));
            let result = run_with(
                TIME_RAND_PROGRAM,
                &[Effect::Io, Effect::Rand],
                Some(host.clone()),
                engine,
            );
            let trap = result.trap.expect("time denial must trap");
            assert_eq!(trap.code, crate::diag::E0401, "{engine:?}");
            assert_eq!(result.output, "", "{engine:?}");
            assert!(
                host.log.borrow().is_empty(),
                "{engine:?}: host consulted despite time denial"
            );

            // `time` granted, `rand` denied: the clock read
            // succeeds, the first rand draw traps, and the host's
            // entropy stream is never consulted.
            let host = Rc::new(FakeTimeRand::new(42_424_242, &[7]));
            let result = run_with(
                TIME_RAND_PROGRAM,
                &[Effect::Io, Effect::Time],
                Some(host.clone()),
                engine,
            );
            let trap = result.trap.expect("rand denial must trap");
            assert_eq!(trap.code, crate::diag::E0401, "{engine:?}");
            assert_eq!(result.output, "42424242\n", "{engine:?}");
            assert_eq!(
                *host.log.borrow(),
                ["clock"],
                "{engine:?}: host rand consulted despite denial"
            );
        }
    }

    #[test]
    fn abstaining_host_keeps_seeded_core_stream() {
        // MemFs uses the default (abstaining) time/rand methods:
        // rand draws must reproduce the host-less seeded stream
        // exactly, and the clock falls back to system time.
        let program = concat!(
            "fn main() {\n",
            "    print(str(rand_int(0, 1000000)))\n",
            "    print(str(rand_int(0, 1000000)))\n",
            "    print(str(clock_ms() >= 1577836800000))\n",
            "}\n",
        );
        for engine in [Engine::Tree, Engine::Vm] {
            let bare_host: Option<Rc<MemFs>> = None;
            let bare = run_with(
                program,
                &[Effect::Io, Effect::Time, Effect::Rand],
                bare_host,
                engine,
            );
            let host = Rc::new(MemFs::default());
            let hosted = run_with(
                program,
                &[Effect::Io, Effect::Time, Effect::Rand],
                Some(host),
                engine,
            );
            assert!(
                bare.trap.is_none() && hosted.trap.is_none(),
                "{engine:?} trapped: {:?} / {:?}",
                bare.trap,
                hosted.trap
            );
            assert_eq!(hosted.output, bare.output, "{engine:?}");
            assert!(
                hosted.output.ends_with("true\n"),
                "{engine:?}: core clock fallback must return system time: {:?}",
                hosted.output
            );
        }
    }

    #[test]
    fn native_rejects_time_rand_host_without_consulting() {
        // The native guard triggers on host presence, not on fs
        // use: a time/rand-only host still fails closed E0705
        // and is never consulted.
        let host = Rc::new(FakeTimeRand::new(42_424_242, &[7]));
        let result = run_with(
            TIME_RAND_PROGRAM,
            &[Effect::Io, Effect::Time, Effect::Rand],
            Some(host.clone()),
            Engine::Native,
        );
        let trap = result.trap.expect("native+host must fail closed");
        assert_eq!(trap.code, crate::diag::E0705);
        assert_eq!(result.output, "");
        assert!(
            host.log.borrow().is_empty(),
            "host consulted on native engine"
        );
    }
}
