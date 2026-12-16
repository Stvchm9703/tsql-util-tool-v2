//! Append-only migration history: the `__migration_history` table is
//! written with INSERTs only, from this module, for the whole crate.

use crate::db::{DbSession, DbValue};
use crate::error::ToolError;

/// One durable history event. There is deliberately NO error-text field:
/// failure details never enter `__migration_history` (they live in the
/// sanitized local diagnostic file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEvent {
    /// Unique run identifier of one apply/rollback attempt.
    pub run_id: String,
    /// Migration version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// `up` or `down`.
    pub direction: String,
    /// `succeeded`, `failed`, or `logical`; the `logical` label is a
    /// down-only marker that inserted rows were soft-deleted rather than
    /// physically reversed.
    pub outcome: String,
    /// Author identity (config/CLI supplied, never a credential).
    pub author: String,
    /// Attempt start time, text form.
    pub started_at: String,
    /// Attempt finish time, text form.
    pub finished_at: String,
    /// `legacy-up` or `bundle-sha256`.
    pub checksum_kind: String,
    /// Recorded checksum, hex SHA-256.
    pub checksum: String,
    /// Rows inserted by the attempt.
    pub inserted: i64,
    /// Rows updated by the attempt.
    pub updated: i64,
    /// Rows soft-deleted by the attempt (never hard-deleted).
    pub soft_deleted: i64,
}

/// Append one history event: a single INSERT, nothing else. The table is
/// created idempotently by
/// [`super::tracker::ensure_tracking_schema`], which uses the
/// config-validated history table name (default
/// `dbo.__migration_history`, identical to the one below).
pub async fn append_history(
    session: &mut impl DbSession,
    event: &HistoryEvent,
) -> Result<(), ToolError> {
    if !matches!(event.direction.as_str(), "up" | "down") {
        return Err(ToolError::Validation(format!(
            "unknown history direction: {}",
            event.direction
        )));
    }
    if !matches!(event.outcome.as_str(), "succeeded" | "failed" | "logical") {
        return Err(ToolError::Validation(format!(
            "unknown history outcome: {}",
            event.outcome
        )));
    }
    if event.outcome == "logical" && event.direction != "down" {
        return Err(ToolError::Validation(
            "logical outcome is only valid for a down attempt".into(),
        ));
    }
    if event.run_id.trim().is_empty() {
        return Err(ToolError::Validation(
            "history run_id must not be empty".into(),
        ));
    }

    session
        .execute(
            "INSERT INTO dbo.__migration_history \
             (run_id, version, direction, outcome, author, started_at, finished_at, \
              checksum_kind, checksum, inserted, updated, soft_deleted) \
             VALUES (@P1, @P2, @P3, @P4, @P5, @P6, @P7, @P8, @P9, @P10, @P11, @P12)",
            &[
                DbValue::Text(event.run_id.clone()),
                DbValue::Text(event.version.clone()),
                DbValue::Text(event.direction.clone()),
                DbValue::Text(event.outcome.clone()),
                DbValue::Text(event.author.clone()),
                DbValue::Text(event.started_at.clone()),
                DbValue::Text(event.finished_at.clone()),
                DbValue::Text(event.checksum_kind.clone()),
                DbValue::Text(event.checksum.clone()),
                DbValue::I64(event.inserted),
                DbValue::I64(event.updated),
                DbValue::I64(event.soft_deleted),
            ],
        )
        .await?;
    Ok(())
}
