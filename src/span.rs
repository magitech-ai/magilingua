//! Source locations and snippets.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Span { start, end }
    }

    pub fn point(at: usize) -> Self {
        Span { start: at, end: at }
    }

    pub fn merge(self, other: Span) -> Span {
        Span {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    pub fn contains(&self, offset: usize) -> bool {
        self.start <= offset && offset < self.end
    }
}

pub struct Source {
    pub name: String,
    pub text: String,
    line_starts: Vec<usize>,
}

impl Source {
    pub fn new(name: impl Into<String>, text: impl Into<String>) -> Self {
        let text = text.into();
        let mut line_starts = vec![0];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Source {
            name: name.into(),
            text,
            line_starts,
        }
    }

    /// 1-based line and character column.
    pub fn line_col(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.text.len());
        let line_idx = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let col = self.text[line_start..offset].chars().count() + 1;
        (line_idx + 1, col)
    }

    pub fn line_text(&self, line: usize) -> &str {
        if line == 0 || line > self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[line - 1];
        let end = self
            .line_starts
            .get(line)
            .copied()
            .unwrap_or(self.text.len());
        self.text[start..end].trim_end_matches(['\n', '\r'])
    }

    /// A one-line snippet with a caret underline, for human diagnostics.
    pub fn snippet(&self, span: Span) -> (usize, usize, String, String) {
        let (line, col) = self.line_col(span.start);
        let text = self.line_text(line).to_string();
        let char_len = self.text[span.start.min(self.text.len())..span.end.min(self.text.len())]
            .chars()
            .count()
            .max(1);
        let mut caret = String::new();
        for (i, ch) in text.chars().enumerate() {
            if i + 1 < col {
                caret.push(if ch == '\t' { '\t' } else { ' ' });
            } else {
                break;
            }
        }
        caret.push('^');
        for _ in 1..char_len {
            caret.push('~');
        }
        (line, col, text, caret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_counts_chars_not_bytes() {
        let src = Source::new("t", "ab\ncd\néf\ngh");
        // Byte offsets: a0 b1 \n2 c3 d4 \n5 é6..8 f8 \n9 g10
        assert_eq!(src.line_col(0), (1, 1));
        assert_eq!(src.line_col(3), (2, 1));
        assert_eq!(src.line_col(6), (3, 1));
        assert_eq!(src.line_col(8), (3, 2));
        assert_eq!(src.line_col(10), (4, 1));
    }

    #[test]
    fn line_text_and_snippet() {
        let src = Source::new("t", "ab\ncd\néf");
        assert_eq!(src.line_text(2), "cd");
        assert_eq!(src.line_text(3), "éf");
        let (line, col, text, caret) = src.snippet(Span::new(3, 5));
        assert_eq!((line, col), (2, 1));
        assert_eq!(text, "cd");
        assert_eq!(caret, "^~");
    }
}
