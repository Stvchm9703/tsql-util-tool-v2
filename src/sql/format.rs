//! Dialect-bound output formatter with raw fallback.
//!
//! `format_sql_or_original` is the single function used by every SQL output
//! path (backup SQL export, generated templates). It formats T-SQL for SQL
//! Server engines and, if formatting fails for ANY reason, returns the ENTIRE
//! original text unchanged plus a warning. It never emits partially formatted
//! text.
//!
//! # Compatibility check (required by the task spec)
//!
//! Candidate: `sqruff-lib` 0.44.0 (dialect `tsql`, enabled by the crate's
//! default features). Corpus evaluated: a `CREATE PROCEDURE` with `SET`
//! options, a view, a function, comments, and `GO` lines — see
//! `tests/format_output.rs` and the corpus check performed while choosing this
//! crate. Result: `sqruff-lib` 0.44.0 parses and fixes the corpus without
//! parse/templating errors; chosen as the formatter. Malformed SQL makes the
//! linter report parse errors, which triggers the byte-identical raw fallback.
//!
//! # Fallback rules
//!
//! On formatter failure, parse error, or if the formatted result changes the
//! number/position of `GO` batch boundaries, the function returns
//! `FormattedSql { sql: raw.to_string(), warning: Some(..) }` byte-identical
//! to the input, including CRLF.
//!
//! The `engine` argument selects the dialect: only `Engine::SqlServer` is
//! supported (tsql). There is no generic/ANSI fallback.

use hashbrown::HashMap;

use sqruff_lib::core::config::{FluffConfig, Value};
use sqruff_lib::core::linter::core::Linter;

use crate::description::Engine;
use crate::error::ToolError;

/// Result of formatting: the (possibly unchanged) SQL text plus an optional
/// warning present whenever the original text was kept unformatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedSql {
    pub sql: String,
    pub warning: Option<String>,
}

/// Format `raw` T-SQL for `engine`, or return the original text unchanged
/// with a warning if formatting fails for any reason.
///
/// Only `Engine::SqlServer` (tsql) is supported; engine/dialect mismatches are
/// configuration errors caught earlier by `Engine::from_config_pair`.
pub fn format_sql_or_original(raw: &str, engine: &Engine) -> Result<FormattedSql, ToolError> {
    match engine {
        Engine::SqlServer { .. } => format_tsql_big_stack(raw),
    }
}

/// Stack for the formatter thread. The sqruff parser/fixer recurses per
/// nesting level of a statement, so large procedures overflow the 1 MB
/// Windows main-thread stack (or a 2 MB tokio worker). Address space is only
/// reserved, not committed, so a generous size is cheap.
const FORMAT_STACK_BYTES: usize = 256 * 1024 * 1024;

/// Run [`format_tsql`] on a dedicated large-stack thread. A thread that
/// cannot be spawned or that panics yields the raw fallback.
fn format_tsql_big_stack(raw: &str) -> Result<FormattedSql, ToolError> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("sql-format".into())
            .stack_size(FORMAT_STACK_BYTES)
            .spawn_scoped(scope, || format_tsql(raw));
        match handle.map(|h| h.join()) {
            Ok(Ok(result)) => result,
            _ => Ok(raw_fallback(raw)),
        }
    })
}

fn format_tsql(raw: &str) -> Result<FormattedSql, ToolError> {
    match try_sqruff(raw) {
        Some(formatted) if go_batch_boundaries(&formatted) == go_batch_boundaries(raw) => {
            Ok(FormattedSql {
                sql: formatted,
                warning: None,
            })
        }
        _ => Ok(raw_fallback(raw)),
    }
}

/// Entire original text unchanged plus a warning. Never partially formatted.
fn raw_fallback(raw: &str) -> FormattedSql {
    FormattedSql {
        sql: raw.to_string(),
        warning: Some(
            "T-SQL formatting failed (formatter error, parse error, or GO batch boundary \
             change); original text kept unchanged."
                .to_string(),
        ),
    }
}

/// Run `sqruff-lib` with the tsql dialect in fix mode. Returns `None` on any
/// failure (configuration, templating, parse error, or unhandled panic guard).
fn try_sqruff(raw: &str) -> Option<String> {
    let mut core = HashMap::new();
    core.insert("dialect".to_string(), Value::String("tsql".into()));
    let mut configs = HashMap::new();
    configs.insert("core".to_string(), Value::Map(core));

    let config = FluffConfig::new(configs, None, None);
    let mut linter = Linter::new(config, None, None, true).ok()?;
    let linted = linter.lint_string_wrapped(raw, true).ok()?;
    if linted.has_parse_or_templating_errors() {
        return None;
    }
    Some(linted.fix_string())
}

/// Line indices (0-based) of `GO` batch separators: whole lines whose trimmed
/// content equals `GO` ignoring case. This is the same notion of batch
/// boundary `split_go_batches` uses (T1-P2A); the formatted result must keep
/// the exact same boundaries or the original is returned instead.
fn go_batch_boundaries(sql: &str) -> Vec<usize> {
    sql.lines()
        .enumerate()
        .filter(|(_, line)| line.trim().eq_ignore_ascii_case("GO"))
        .map(|(idx, _)| idx)
        .collect()
}
