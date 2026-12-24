//! Local, redacted diagnostics for failed migration attempts.
//!
//! When an up/down attempt fails, the runner — after rolling the failed
//! transaction back — persists one structured JSON record per attempt to
//! `{migration_project}/_diagnostics/<run-id>.json`, written atomically
//! (`<name>.json.tmp` then rename). The record is redacted **by
//! construction**: it carries only the attempt summary plus a message
//! scrubbed of known secret patterns (connection strings, password-like
//! assignments) and of quoted literals, the only channel a row value
//! could leak through. Row data is never passed into this module.
//!
//! A second, best-effort step then appends a concise `failed` row to
//! the configured history table in a NEW transaction; if that database
//! write fails it is simply ignored — the local file is the record —
//! and no history success is claimed. Detailed errors never reach the
//! database.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::db::DbSession;
use crate::error::ToolError;
use crate::migration::config::MigrationConfig;
use crate::migration::history::{HistoryEvent, append_history};
use crate::migration::runner::AttemptReport;

/// Project-relative directory holding the redacted attempt records.
/// `migrate init` (T3-P8A) adds it to the project's `.gitignore`.
pub const DIAGNOSTICS_DIR: &str = "_diagnostics";

// Known secret patterns scrubbed from every diagnostic message.
static CONNECTION_STRING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:server|data\s+source|addr(?:ess)?|dsn)\s*=[^;\s]*(?:\s*;\s*[a-z_ ]+=[^;\s]*)*",
    )
    .expect("connection-string pattern compiles")
});
static SECRET_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(password|pwd|passphrase|secret|token|api[_-]?key)\s*[=:]\s*[^;\s'"]+"#)
        .expect("secret-assignment pattern compiles")
});
static QUOTED_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"'(?:[^']|'')*'|[^"]*\""#).expect("quoted-literal pattern compiles")
});
// Error identifiers, kept (they are not secrets).
static SQLSTATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bsqlstate\s*[=:]?\s*([0-9]{5})\b").expect("sqlstate pattern compiles")
});
static NATIVE_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:error|msg|number)\s*[:=]?\s*([0-9]{1,7})\b")
        .expect("native-error pattern compiles")
});

/// Row-effect counts of the recorded attempt (mirror of
/// [`AttemptReport::counts`], serialized as the `counts` object).
#[derive(Serialize)]
struct DiagnosticCounts {
    inserted: i64,
    updated: i64,
    soft_deleted: i64,
}

/// One redacted attempt record: the JSON body of `<run-id>.json`.
#[derive(Serialize)]
struct DiagnosticRecord<'a> {
    run_id: &'a str,
    version: &'a str,
    direction: &'a str,
    phase: &'a str,
    started_at: &'a str,
    finished_at: &'a str,
    error_category: Option<&'a str>,
    sqlstate: Option<&'a str>,
    native_error_number: Option<i64>,
    message: String,
    counts: DiagnosticCounts,
}

/// Write the redacted diagnostic record of one attempt to
/// `{project}/_diagnostics/<run-id>.json`, atomically: the JSON is
/// written to `<name>.json.tmp` first and only then renamed into place.
///
/// The record is redacted by construction — only attempt summary fields
/// enter it — and the free-text message is scrubbed of known secret
/// patterns and quoted literals. No connection strings, passwords or
/// row values are ever stored.
pub fn write_diagnostic(
    project: &Path,
    attempt: &AttemptReport,
    detail: &str,
) -> Result<PathBuf, ToolError> {
    // The run id becomes a file name: reject anything but a plain token.
    if attempt.run_id.is_empty()
        || !attempt
            .run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(ToolError::Validation(
            "diagnostic run id must be a plain [A-Za-z0-9_] token".into(),
        ));
    }
    let record = DiagnosticRecord {
        run_id: attempt.run_id.as_str(),
        version: attempt.version.as_str(),
        direction: attempt.direction.as_str(),
        phase: attempt.phase.as_str(),
        started_at: attempt.started_at.as_str(),
        finished_at: attempt.finished_at.as_str(),
        error_category: attempt.error_category.as_deref(),
        sqlstate: extract_sqlstate(detail),
        native_error_number: extract_native_number(detail),
        message: sanitize_message(detail),
        counts: DiagnosticCounts {
            inserted: attempt.counts.inserted,
            updated: attempt.counts.updated,
            soft_deleted: attempt.counts.soft_deleted,
        },
    };
    let json = serde_json::to_string_pretty(&record)
        .map_err(|e| ToolError::Other(format!("diagnostic serialization failed: {e}")))?;

    let dir = project.join(DIAGNOSTICS_DIR);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", attempt.run_id));
    let tmp = dir.join(format!("{}.json.tmp", attempt.run_id));
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Persist the failure trace after the transaction rollback (which has
/// already happened when this is called): first the local diagnostic
/// file — printed to stderr instead if the file write itself fails —
/// then a best-effort concise `failed` history row (in the configured
/// history table) in a NEW transaction.
///
/// A failed history attempt is ignored (the local file is the record)
/// and history success is never claimed; detailed errors stay local.
pub(crate) async fn record_failure(
    project: &Path,
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
    event: &HistoryEvent,
    attempt: &AttemptReport,
    detail: &str,
) {
    if let Err(error) = write_diagnostic(project, attempt, detail) {
        // The file is the record; if it cannot be written, the redacted
        // diagnostic goes to stderr instead so the trace still exists.
        eprintln!(
            "migration run {} (version {}, direction {}, phase {}) failed: {}",
            attempt.run_id,
            attempt.version,
            attempt.direction,
            attempt.phase,
            sanitize_message(detail)
        );
        eprintln!("writing the local diagnostic file failed: {error}");
    }

    // Best-effort `failed` row in a fresh transaction. Any error here is
    // ignored: the local file above is the record, and the attempt is
    // never reported as history-recorded.
    if session.begin().await.is_ok() {
        let recorded =
            append_history(session, cfg, event).await.is_ok() && session.commit().await.is_ok();
        if !recorded {
            let _ = session.rollback().await;
        }
    }
}

/// Scrub known secret patterns and quoted literals from an error message.
///
/// Connection strings are replaced wholesale, password-like assignments
/// keep their keyword but lose their value, and quoted literals — the
/// only channel a row value could take into a message — become
/// `[redacted]`. Everything else is preserved for diagnosis.
pub(crate) fn sanitize_message(message: &str) -> String {
    let no_connections = CONNECTION_STRING.replace_all(message, "[redacted-connection-string]");
    let no_secrets = SECRET_ASSIGNMENT.replace_all(&no_connections, "${1}=***");
    QUOTED_LITERAL
        .replace_all(&no_secrets, |caps: &regex::Captures| {
            if caps.get(0).expect("whole match").as_str().starts_with('\'') {
                "'[redacted]'"
            } else {
                "\"[redacted]\""
            }
        })
        .into_owned()
}

/// SQLSTATE carried by the message, when there is one.
fn extract_sqlstate(message: &str) -> Option<&str> {
    SQLSTATE
        .captures(message)
        .and_then(|caps| caps.get(1))
        .map(|found| found.as_str())
}

/// Native error number carried by the message, when there is one.
fn extract_native_number(message: &str) -> Option<i64> {
    NATIVE_NUMBER
        .captures(message)
        .and_then(|caps| caps.get(1))
        .and_then(|found| found.as_str().parse().ok())
}
