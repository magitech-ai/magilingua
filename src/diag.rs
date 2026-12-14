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
}

impl Diagnostic {
    pub fn error(code: impl Into<String>, message: impl Into<String>, span: Span) -> Self {
        Diagnostic {
            code: code.into(),
            severity: Severity::Error,
            message: message.into(),
            span: Some(span),
            help: None,
        }
    }

    pub fn warning(code: impl Into<String>, message: impl Into<String>, span: Span) -> Self {
        Diagnostic {
            code: code.into(),
            severity: Severity::Warning,
            message: message.into(),
            span: Some(span),
            help: None,
        }
    }

    pub fn no_span_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Diagnostic {
            code: code.into(),
            severity: Severity::Error,
            message: message.into(),
            span: None,
            help: None,
        }
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    /// Render against an explicit source+span (multi-file loads
    /// resolve the segment owning `self.span` and pass the
    /// file-local span).
    pub fn render_human_at(&self, src: &Source, span: Span) -> String {
        let mut out = String::new();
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
        if let Some(help) = &self.help {
            out.push_str(&format!("   = help: {help}\n"));
        }
        out
    }

    pub fn render_human(&self, source: Option<&Source>) -> String {
        match (source, self.span) {
            (Some(src), Some(span)) => self.render_human_at(src, span),
            _ => {
                let mut out = format!(
                    "{}[{}]: {}\n",
                    self.severity.as_str(),
                    self.code,
                    self.message
                );
                if let Some(help) = &self.help {
                    out.push_str(&format!("   = help: {help}\n"));
                }
                out
            }
        }
    }

    /// JSON against an explicit source+span (multi-file loads):
    /// like [`Diagnostic::to_json`] but the span offsets are
    /// file-local and the owning file is named in a `file` field.
    pub fn to_json_at(&self, source: &Source, span: Span) -> Json {
        let (line, col) = source.line_col(span.start);
        Json::obj(vec![
            ("code", Json::str(&self.code)),
            ("severity", Json::str(self.severity.as_str())),
            ("message", Json::str(&self.message)),
            ("file", Json::str(&source.name)),
            (
                "span",
                Json::obj(vec![
                    ("start", Json::int(span.start as i64)),
                    ("end", Json::int(span.end as i64)),
                    ("line", Json::int(line as i64)),
                    ("col", Json::int(col as i64)),
                ]),
            ),
            (
                "help",
                self.help.as_deref().map(Json::str).unwrap_or(Json::Null),
            ),
        ])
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
        ])
    }
}

pub fn diagnostics_json(diags: &[Diagnostic], source: Option<&Source>) -> Json {
    Json::arr(diags.iter().map(|d| d.to_json(source)).collect())
}

/// Diagnostic codes are defined exactly once, here: one constant per
/// code and one [`CODE_TABLE`] entry pairing it with its explanation.
/// Emission sites must reference the constants, never string literals,
/// so the emitted set and the explained set cannot drift apart
/// (enforced by the unit tests below and `tests/diag_catalogue.rs`).
pub const E0101: &str = "E0101";
pub const E0102: &str = "E0102";
pub const E0103: &str = "E0103";
pub const E0104: &str = "E0104";
pub const E0105: &str = "E0105";
pub const E0201: &str = "E0201";
pub const E0202: &str = "E0202";
pub const E0203: &str = "E0203";
pub const E0204: &str = "E0204";
pub const E0205: &str = "E0205";
pub const E0206: &str = "E0206";
pub const E0207: &str = "E0207";
pub const E0208: &str = "E0208";
pub const E0301: &str = "E0301";
pub const E0302: &str = "E0302";
pub const E0303: &str = "E0303";
pub const E0304: &str = "E0304";
pub const E0305: &str = "E0305";
pub const E0306: &str = "E0306";
pub const E0307: &str = "E0307";
pub const E0308: &str = "E0308";
pub const E0309: &str = "E0309";
pub const E0310: &str = "E0310";
pub const E0311: &str = "E0311";
pub const E0312: &str = "E0312";
pub const E0313: &str = "E0313";
pub const E0314: &str = "E0314";
pub const E0315: &str = "E0315";
pub const E0316: &str = "E0316";
pub const E0317: &str = "E0317";
pub const E0318: &str = "E0318";
pub const E0319: &str = "E0319";
pub const E0401: &str = "E0401";
pub const E0402: &str = "E0402";
pub const E0403: &str = "E0403";
pub const E0404: &str = "E0404";
pub const E0501: &str = "E0501";
pub const E0502: &str = "E0502";
pub const E0503: &str = "E0503";
pub const E0601: &str = "E0601";
pub const E0602: &str = "E0602";
pub const E0603: &str = "E0603";
pub const E0604: &str = "E0604";
pub const E0605: &str = "E0605";
pub const E0606: &str = "E0606";
pub const E0607: &str = "E0607";
pub const E0608: &str = "E0608";
pub const E0609: &str = "E0609";
pub const E0610: &str = "E0610";
pub const E0611: &str = "E0611";
pub const E0612: &str = "E0612";
pub const E0701: &str = "E0701";
pub const E0702: &str = "E0702";
pub const E0703: &str = "E0703";
pub const E0704: &str = "E0704";
pub const E0705: &str = "E0705";
pub const W0001: &str = "W0001";
pub const W0401: &str = "W0401";

/// Every diagnostic code in the catalogue, in catalogue order.
pub const ALL_CODES: &[&str] = &[
    E0101, E0102, E0103, E0104, E0105, E0201, E0202, E0203, E0204, E0205, E0206, E0207, E0208,
    E0301, E0302, E0303, E0304, E0305, E0306, E0307, E0308, E0309, E0310, E0311, E0312, E0313,
    E0314, E0315, E0316, E0317, E0318, E0319, E0401, E0402, E0403, E0404, E0501, E0502, E0503,
    E0601, E0602, E0603, E0604, E0605, E0606, E0607, E0608, E0609, E0610, E0611, E0612, E0701,
    E0702, E0703, E0704, E0705, W0001, W0401,
];

const CODE_TABLE: &[(&str, &str)] = &[
    (
        E0101,
        "The lexer found a character that is not part of Magilingua syntax.",
    ),
    (
        E0102,
        "A string literal or interpolated string was not closed.",
    ),
    (
        E0103,
        "A string escape sequence is invalid. Valid escapes: \\n \\t \\r \\0 \\\\ \\\" \\{ \\} \\u{...}.",
    ),
    (
        E0104,
        "A numeric literal is malformed or outside the Int range (64-bit signed).",
    ),
    (
        E0105,
        "Magilingua separates statements with newlines, not semicolons.",
    ),
    (
        E0201,
        "The parser found a token it did not expect at this position.",
    ),
    (
        E0202,
        "The parser expected a specific token (a name, type, delimiter, or keyword).",
    ),
    (
        E0203,
        "An expression was expected but the token stream ended or a delimiter appeared.",
    ),
    (
        E0204,
        "A name is declared more than once in the same namespace.",
    ),
    (
        E0205,
        "Only a variable, list element, or map entry can be assigned to.",
    ),
    (
        E0206,
        "A top-level `let` is a constant and cannot be `mut`.",
    ),
    (E0207, "A statement must end at a newline or before `}`."),
    (
        E0208,
        "An expression, type, or pattern is nested too deeply or has an excessively long operator/postfix chain. Split it into named steps (a `let` binding or helper function).",
    ),
    (E0301, "A name is not defined in this scope."),
    (
        E0302,
        "The inferred or written type does not match the expected type.",
    ),
    (
        E0303,
        "A function or constructor was called with the wrong number of arguments.",
    ),
    (
        E0304,
        "The expression being called is not a function or constructor.",
    ),
    (E0305, "A record field or type name does not exist."),
    (
        E0306,
        "A `match` does not cover every possible value. Add the missing case or `_`.",
    ),
    (
        E0307,
        "Mutation requires a `let mut` binding and a mutable place.",
    ),
    (
        E0308,
        "A function body or `return` does not match the declared return type.",
    ),
    (
        E0309,
        "A type name is unknown or a type alias is recursive.",
    ),
    (
        E0310,
        "This operator cannot be applied to these operand types.",
    ),
    (
        E0311,
        "An empty collection needs a type annotation because its element type cannot be inferred.",
    ),
    (
        E0312,
        "Map keys must be Int, Bool, or Str (deterministically ordered, hash-free).",
    ),
    (
        E0313,
        "`break` and `continue` are only valid inside a loop.",
    ),
    (
        E0314,
        "`?` can only be used when the function returns Result or Option, matching the operand.",
    ),
    (
        E0315,
        "A global (top-level `let`) constant called a function or an effectful built-in. Startup constants may use only literals, constructors, and pure built-ins.",
    ),
    (
        E0316,
        "An `import` reached the checker unresolved; imports are expanded by the loader (`load`), not by the checker.",
    ),
    (
        E0317,
        "Import cycle: a file may not import itself, directly or indirectly.",
    ),
    (E0318, "An imported file could not be read."),
    (
        E0319,
        "An import path is absolute or escapes the entry file's directory tree.",
    ),
    (
        E0401,
        "The program uses an effect that the run policy denies.",
    ),
    (
        E0402,
        "Contracts (`requires` / `ensures`) must be pure; they cannot call effectful code.",
    ),
    (
        E0403,
        "The declared `effects(...)` list does not cover the effects the function actually performs.",
    ),
    (
        E0404,
        "An effect name is unknown. Known effects: io, fs, time, rand.",
    ),
    (E0501, "A `requires` precondition was false at runtime."),
    (E0502, "An `ensures` postcondition was false at runtime."),
    (E0503, "An assertion failed."),
    (
        E0601,
        "Integer arithmetic overflowed. Magilingua never silently wraps.",
    ),
    (E0602, "Division or remainder by zero."),
    (
        E0603,
        "List index out of bounds. Magilingua does not support negative indexing.",
    ),
    (
        E0604,
        "A map key was missing during indexing. Use `get` for an Option.",
    ),
    (E0605, "The program called `panic`."),
    (
        E0606,
        "A runtime failure without a narrower code: an internal invariant was violated (checker/runtime disagreement).",
    ),
    (
        E0608,
        "Loop control (`break`/`continue`) or `return` escaped the loop or function that owns it at runtime.",
    ),
    (
        E0609,
        "`?` was applied to a value that is neither `Result` nor `Option` at runtime.",
    ),
    (
        E0610,
        "No `match` arm matched at runtime (exhaustiveness was proven statically).",
    ),
    (
        E0611,
        "An operation was applied to a value of the wrong type at runtime (operand, index, iteration, field access, or comparison).",
    ),
    (
        E0612,
        "A name, function, path, or record field was not found at runtime (the checker should have caught this).",
    ),
    (
        E0607,
        "A value cannot be compared for equality because it is too deeply nested or cyclic.",
    ),
    (E0701, "The program exceeded its deterministic step budget."),
    (E0702, "The program exceeded the maximum call depth."),
    (
        E0703,
        "A filesystem operation was denied by the run policy.",
    ),
    (
        E0704,
        "The program exceeded its allocation budget (cumulative charged bytes for strings and containers). Raise --max-memory or allocate less.",
    ),
    (
        E0705,
        "The native backend cannot compile this program (a construct, type, or builtin outside its subset), or native compilation/execution failed. Use --engine tree or --engine vm.",
    ),
    (
        W0001,
        "A local binding is never used. Prefix it with `_` to silence this warning.",
    ),
    (W0401, "A declared effect is never used by the function."),
];

/// The explanation for a diagnostic code, or `None` if the code is not
/// in the catalogue.
pub fn explain(code: &str) -> Option<&'static str> {
    CODE_TABLE
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, text)| *text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_catalogue_code_explains() {
        for code in ALL_CODES {
            assert!(explain(code).is_some(), "{code} must explain");
        }
    }

    #[test]
    fn catalogue_has_no_duplicates_and_table_matches() {
        let table_codes: BTreeSet<&str> = CODE_TABLE.iter().map(|(c, _)| *c).collect();
        assert_eq!(table_codes.len(), CODE_TABLE.len(), "duplicate table keys");
        let all: BTreeSet<&str> = ALL_CODES.iter().copied().collect();
        assert_eq!(all.len(), ALL_CODES.len(), "duplicate ALL_CODES entries");
        assert_eq!(all, table_codes, "ALL_CODES and CODE_TABLE disagree");
    }
}
