//! Table exclusion patterns shared by `backup`, `restore`, `datasync` and
//! the TUI.
//!
//! A pattern is either
//! * a case-insensitive **glob** where `*` matches any run of characters
//!   (`dbo.Log*`, `*_bk_*`, `dbo.*`), or
//! * a case-insensitive **regex** introduced by the `re:` prefix
//!   (`re:^dbo\.(Log|Audit)`, `re:_bk_\d{8}$`). The regex is *searched*
//!   (not implicitly anchored), so use `^`/`$` to anchor it.
//!
//! Both forms are tested against the qualified `schema.name` and against
//! the bare table name; a table is excluded when any pattern matches.

use regex::{Regex, RegexBuilder};

use crate::error::ToolError;

/// Prefix that marks a pattern as a regular expression.
pub const REGEX_PREFIX: &str = "re:";

#[derive(Debug, Clone)]
enum Matcher {
    /// Lower-cased glob pattern.
    Glob(String),
    Regex(Regex),
}

/// Compiled set of exclusion patterns (empty set excludes nothing).
#[derive(Debug, Clone, Default)]
pub struct TableFilter {
    matchers: Vec<Matcher>,
}

impl TableFilter {
    /// Compile `patterns`; an invalid regex is a [`ToolError::Validation`].
    pub fn new(patterns: &[String]) -> Result<Self, ToolError> {
        let mut matchers = Vec::with_capacity(patterns.len());
        for raw in patterns {
            let pattern = raw.trim();
            if pattern.is_empty() {
                continue;
            }
            if let Some(re) = pattern.strip_prefix(REGEX_PREFIX) {
                let compiled = RegexBuilder::new(re)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| {
                        ToolError::Validation(format!("invalid exclude-table regex '{re}': {e}"))
                    })?;
                matchers.push(Matcher::Regex(compiled));
            } else {
                matchers.push(Matcher::Glob(pattern.to_ascii_lowercase()));
            }
        }
        Ok(Self { matchers })
    }

    /// True when no pattern is configured.
    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }

    /// True when `schema.name` or the bare `name` matches any pattern.
    pub fn is_excluded(&self, schema: &str, name: &str) -> bool {
        if self.matchers.is_empty() {
            return false;
        }
        let full = format!("{schema}.{name}");
        self.matchers.iter().any(|m| match m {
            Matcher::Glob(g) => {
                glob_match(g, &full.to_ascii_lowercase())
                    || glob_match(g, &name.to_ascii_lowercase())
            }
            Matcher::Regex(r) => r.is_match(&full) || r.is_match(name),
        })
    }

    /// Like [`Self::is_excluded`] for a `schema.name` string (split at the
    /// first dot; a name without a dot is treated as a bare name).
    pub fn is_excluded_qualified(&self, qualified: &str) -> bool {
        match qualified.split_once('.') {
            Some((schema, name)) => self.is_excluded(schema, name),
            None => self.is_excluded("", qualified),
        }
    }
}

/// Split user input into patterns on commas. Commas inside `()`, `[]` or
/// `{}` do not split, so regexes such as `re:_\d{2,4}$` survive intact.
pub fn split_patterns(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    for ch in input.chars() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                push_pattern(&mut out, &mut cur);
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    push_pattern(&mut out, &mut cur);
    out
}

/// [`split_patterns`] over several repeated option values.
pub fn split_all(inputs: &[String]) -> Vec<String> {
    inputs.iter().flat_map(|s| split_patterns(s)).collect()
}

fn push_pattern(out: &mut Vec<String>, cur: &mut String) {
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    cur.clear();
}

/// Match `text` against `pattern` where `*` matches any (possibly empty) run.
fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if text.len() < first.len() + last.len() || !text.starts_with(first) || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: &[&str]) -> TableFilter {
        TableFilter::new(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn exact_bare_and_qualified() {
        assert!(f(&["Log"]).is_excluded("dbo", "log"));
        assert!(f(&["dbo.Log"]).is_excluded("dbo", "Log"));
        assert!(!f(&["dbo.Log"]).is_excluded("hr", "Log"));
        assert!(!f(&["Log"]).is_excluded("dbo", "LogX"));
    }

    #[test]
    fn wildcards() {
        assert!(f(&["dbo.*"]).is_excluded("dbo", "Anything"));
        assert!(!f(&["dbo.*"]).is_excluded("hr", "Anything"));
        assert!(f(&["Log*"]).is_excluded("dbo", "LogEntries"));
        assert!(f(&["*_bk_*"]).is_excluded("dbo", "T_bk_2026"));
        assert!(f(&["a*b*c"]).is_excluded("x", "aXbYc"));
        assert!(!f(&["a*b*c"]).is_excluded("x", "aXcYb"));
        assert!(!f(&[]).is_excluded("dbo", "T"));
    }

    #[test]
    fn regex_is_case_insensitive_and_searched() {
        let flt = f(&[r"re:^dbo\.(Log|Audit)"]);
        assert!(flt.is_excluded("dbo", "logEntries"));
        assert!(flt.is_excluded("DBO", "AuditTrail"));
        assert!(!flt.is_excluded("hr", "Log"));
        assert!(f(&[r"re:_bk_\d{8}$"]).is_excluded("dbo", "T_bk_20261217"));
        assert!(!f(&[r"re:_bk_\d{8}$"]).is_excluded("dbo", "T_bk_2026"));
        // Bare-name match: anchored at the start of the bare name.
        assert!(f(&["re:^Temp"]).is_excluded("dbo", "TempX"));
    }

    #[test]
    fn invalid_regex_is_a_validation_error() {
        let err = TableFilter::new(&["re:(".to_string()]).unwrap_err();
        assert!(matches!(err, ToolError::Validation(_)));
    }

    #[test]
    fn qualified_string_form() {
        let flt = f(&["dbo.Log*", "re:^hr\\.tmp"]);
        assert!(flt.is_excluded_qualified("dbo.LogX"));
        assert!(flt.is_excluded_qualified("hr.tmpA"));
        assert!(!flt.is_excluded_qualified("dbo.Other"));
    }

    #[test]
    fn split_keeps_commas_inside_brackets() {
        assert_eq!(
            split_patterns(r"dbo.Log*, re:_\d{2,4}$ ,x"),
            vec!["dbo.Log*", r"re:_\d{2,4}$", "x"]
        );
        assert!(split_patterns(" , ").is_empty());
    }
}
