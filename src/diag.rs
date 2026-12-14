//! Diagnostics are the compiler's primary interface to an agent: stable codes,
//! exact spans, and a machine-readable form.

use crate::json::Json;
use crate::span::{Source, Span};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub code: String,
    pub severity: Severity,
    pub message: String,
    pub span: Option<Span>,
    pub help: Option<String>,
    pub notes: Vec<String>,
}

impl Diagnostic {
    pub fn error(code: impl Into<String>, message: impl Into<String>, span: Span) -> Self {
        Diagnostic {
            code: code.into(),
            severity: Severity::Error,
            message: message.into(),
            span: Some(span),
            help: None,
            notes: Vec::new(),
        }
    }

    pub fn warning(code: impl Into<String>, message: impl Into<String>, span: Span) -> Self {
        Diagnostic {
            code: code.into(),
            severity: Severity::Warning,
            message: message.into(),
            span: Some(span),
            help: None,
            notes: Vec::new(),
        }
    }

    pub fn no_span_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Diagnostic {
            code: code.into(),
            severity: Severity::Error,
            message: message.into(),
            span: None,
            help: None,
            notes: Vec::new(),
        }
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    pub fn render_human(&self, source: Option<&Source>) -> String {
        let mut out = String::new();
        match (source, self.span) {
            (Some(src), Some(span)) => {
                let (line, col, text, caret) = src.snippet(span);
                out.push_str(&format!(
                    "{}[{}]: {}\n  --> {}:{}:{}\n   |\n{:>3} | {}\n   | {}\n",
                    self.severity.as_str(),
                    self.code,
                    self.message,
                    src.name,
                    line,
                    col,
                    line,
                    text,
                    caret
                ));
            }
            _ => {
                out.push_str(&format!(
                    "{}[{}]: {}\n",
                    self.severity.as_str(),
                    self.code,
                    self.message
                ));
            }
        }
        if let Some(help) = &self.help {
            out.push_str(&format!("   = help: {help}\n"));
        }
        for note in &self.notes {
            out.push_str(&format!("   = note: {note}\n"));
        }
        out
    }

    pub fn to_json(&self, source: Option<&Source>) -> Json {
        let span_json = match self.span {
            Some(span) => {
                let (line, col) = source.map(|s| s.line_col(span.start)).unwrap_or((0, 0));
                Json::obj(vec![
                    ("start", Json::int(span.start as i64)),
                    ("end", Json::int(span.end as i64)),
                    ("line", Json::int(line as i64)),
                    ("col", Json::int(col as i64)),
                ])
            }
            None => Json::Null,
        };
        Json::obj(vec![
            ("code", Json::str(&self.code)),
            ("severity", Json::str(self.severity.as_str())),
            ("message", Json::str(&self.message)),
            ("span", span_json),
            (
                "help",
                self.help.as_deref().map(Json::str).unwrap_or(Json::Null),
            ),
            (
                "notes",
                Json::arr(self.notes.iter().map(Json::str).collect()),
            ),
        ])
    }
}

pub fn diagnostics_json(diags: &[Diagnostic], source: Option<&Source>) -> Json {
    Json::arr(diags.iter().map(|d| d.to_json(source)).collect())
}

/// Stable catalogue. Every user-facing error code must appear here.
pub fn explain(code: &str) -> Option<&'static str> {
    let text = match code {
        "E0001" => "An input/output error occurred while reading or writing a file.",
        "E0101" => "The lexer found a character that is not part of Magilingua syntax.",
        "E0102" => "A string literal or interpolated string was not closed.",
        "E0103" => {
            "A string escape sequence is invalid. Valid escapes: \\n \\t \\r \\0 \\\\ \\\" \\{ \\} \\u{...}."
        }
        "E0104" => "A numeric literal is malformed or outside the Int range (64-bit signed).",
        "E0105" => "Magilingua separates statements with newlines, not semicolons.",
        "E0201" => "The parser found a token it did not expect at this position.",
        "E0202" => "The parser expected a specific token (a name, type, delimiter, or keyword).",
        "E0203" => "An expression was expected but the token stream ended or a delimiter appeared.",
        "E0204" => "A name is declared more than once in the same namespace.",
        "E0205" => "Only a variable, list element, or map entry can be assigned to.",
        "E0206" => "A top-level `let` is a constant and cannot be `mut`.",
        "E0207" => "A statement must end at a newline or before `}`.",
        "E0208" => {
            "An expression, type, or pattern is nested too deeply or has an excessively long operator/postfix chain. Split it into named steps (a `let` binding or helper function)."
        }
        "E0301" => "A name is not defined in this scope.",
        "E0302" => "The inferred or written type does not match the expected type.",
        "E0303" => "A function or constructor was called with the wrong number of arguments.",
        "E0304" => "The expression being called is not a function or constructor.",
        "E0305" => "A record field or type name does not exist.",
        "E0306" => "A `match` does not cover every possible value. Add the missing case or `_`.",
        "E0307" => "Mutation requires a `let mut` binding and a mutable place.",
        "E0308" => "A function body or `return` does not match the declared return type.",
        "E0309" => "A type name is unknown or a type alias is recursive.",
        "E0310" => "This operator cannot be applied to these operand types.",
        "E0311" => {
            "An empty collection needs a type annotation because its element type cannot be inferred."
        }
        "E0312" => "Map keys must be Int, Bool, or Str (deterministically ordered, hash-free).",
        "E0313" => "`break` and `continue` are only valid inside a loop.",
        "E0314" => {
            "`?` can only be used when the function returns Result or Option, matching the operand."
        }
        "E0401" => "The program uses an effect that the run policy denies.",
        "E0402" => {
            "Contracts (`requires` / `ensures`) must be pure; they cannot call effectful code."
        }
        "E0403" => {
            "The declared `effects(...)` list does not cover the effects the function actually performs."
        }
        "E0404" => "An effect name is unknown. Known effects: io, fs, time, rand.",
        "E0501" => "A `requires` precondition was false at runtime.",
        "E0502" => "An `ensures` postcondition was false at runtime.",
        "E0503" => "An assertion failed.",
        "E0601" => "Integer arithmetic overflowed. Magilingua never silently wraps.",
        "E0602" => "Division or remainder by zero.",
        "E0603" => "List index out of bounds. Magilingua does not support negative indexing.",
        "E0604" => "A map key was missing during indexing. Use `get` for an Option.",
        "E0605" => "The program called `panic`.",
        "E0606" => "Internal runtime type mismatch. This is a compiler bug.",
        "E0607" => {
            "A value cannot be compared for equality because it is too deeply nested or cyclic."
        }
        "E0701" => "The program exceeded its deterministic step budget.",
        "E0702" => "The program exceeded the maximum call depth.",
        "E0703" => "A filesystem operation was denied by the run policy.",
        "W0001" => "A local binding is never used. Prefix it with `_` to silence this warning.",
        "W0002" => "This statement is unreachable because the block already returned or diverged.",
        "W0401" => "A declared effect is never used by the function.",
        _ => return None,
    };
    Some(text)
}
