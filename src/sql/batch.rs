//! GO-aware client-side batch splitting for T-SQL scripts.
//!
//! `GO` is a batch separator only when it is alone on its line (case-insensitive,
//! optional surrounding whitespace and a trailing `--` comment). `GO` inside a
//! string literal, a `--` line comment or a `/* */` block comment is not a break.
//! sqlcmd-only syntax (`GO <count>`, `:r`, `:setvar`, ...) is rejected with
//! `ToolError::Unsupported` naming the offending line — never a partial result.

use crate::error::ToolError;

/// One client-side batch produced by splitting a T-SQL script on `GO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlBatch {
    /// Batch text: surrounding whitespace trimmed, body otherwise verbatim.
    pub sql: String,
}

/// Character-level scan state carried across lines.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Normal,
    BlockComment,
    SqlString,
}

/// Split `script` on line-isolated `GO` batch separators.
///
/// Example: `"SELECT 'GO';\nGO\nSELECT 2;"` yields two batches; the `GO` inside
/// the string literal does not split.
pub fn split_go_batches(script: &str) -> Result<Vec<SqlBatch>, ToolError> {
    let script = script.strip_prefix('\u{feff}').unwrap_or(script);
    let mut batches: Vec<SqlBatch> = Vec::new();
    let mut current = String::new();
    let mut state = Scan::Normal;
    let mut line_no = 0usize;

    for line in script.split_inclusive('\n') {
        line_no += 1;
        let trimmed = line.trim();
        if state == Scan::Normal {
            if trimmed.starts_with(':') {
                return Err(ToolError::Unsupported(format!(
                    "line {line_no}: sqlcmd directives are not supported: {}",
                    trimmed.trim_end()
                )));
            }
            if let Some(rest) = go_line(trimmed) {
                if rest.is_empty() || rest.starts_with("--") {
                    if !current.trim().is_empty() {
                        batches.push(SqlBatch {
                            sql: current.trim().to_string(),
                        });
                    }
                    current.clear();
                    continue;
                }
                return Err(ToolError::Unsupported(format!(
                    "line {line_no}: GO with a batch count is not supported: {rest}"
                )));
            }
        }
        current.push_str(line);
        state = scan_line(line, state);
    }

    if !current.trim().is_empty() {
        batches.push(SqlBatch {
            sql: current.trim().to_string(),
        });
    }
    Ok(batches)
}

/// If `line` (already trimmed) is a `GO` separator line, return the remainder
/// after the `GO` keyword (whitespace-trimmed); `None` otherwise.
fn go_line(line: &str) -> Option<&str> {
    let b = line.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || !b[1].is_ascii_alphabetic() {
        return None;
    }
    if !line[..2].eq_ignore_ascii_case("go") {
        return None;
    }
    let rest = &line[2..];
    if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
        return Some(rest.trim());
    }
    if rest.starts_with("--") {
        return Some(rest.trim());
    }
    None
}

/// Advance the scan state over one line (handles `'strings'` with `''`
/// escapes, `--` line comments and `/* */` block comments that may span
/// lines, so state carries across line boundaries).
fn scan_line(line: &str, mut state: Scan) -> Scan {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        match state {
            Scan::Normal => {
                match chars[i] {
                    '\'' => state = Scan::SqlString,
                    '-' if i + 1 < n && chars[i + 1] == '-' => return Scan::Normal,
                    '/' if i + 1 < n && chars[i + 1] == '*' => {
                        state = Scan::BlockComment;
                        i += 1;
                    }
                    _ => {}
                }
                i += 1;
            }
            Scan::SqlString => {
                if chars[i] == '\'' {
                    if i + 1 < n && chars[i + 1] == '\'' {
                        i += 1;
                    } else {
                        state = Scan::Normal;
                    }
                }
                i += 1;
            }
            Scan::BlockComment => {
                if chars[i] == '*' && i + 1 < n && chars[i + 1] == '/' {
                    state = Scan::Normal;
                    i += 1;
                }
                i += 1;
            }
        }
    }
    state
}
