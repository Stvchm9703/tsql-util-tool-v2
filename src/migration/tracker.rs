//! Applied-state tracker: idempotent schema creation compatible with the
//! Python `__migrations` table, plus the applied-row INSERT.

use crate::db::{DbSession, DbValue};
use crate::error::ToolError;

use super::MigrationBundle;
use super::config::MigrationConfig;
use super::file::parse_migration_filename;
use super::repository::legacy_up_checksum;

/// Default tracker table, identical to the Python tool's
/// `dbo.__migrations` (`record_applied` targets it; the table name is
/// validated at config time and never concatenated from data).
const DEFAULT_TRACKING: &str = "dbo.__migrations";

/// Qualified table name; identifiers were validated at config time.
fn qualified(schema: &str, table: &str) -> String {
    format!("{schema}.{table}")
}

/// Ensure the tracker table exists with the exact Python-compatible
/// columns (version, name, applied_at, checksum) plus the new
/// `checksum_kind` column, default `'legacy-up'`, added idempotently so
/// an existing Python-era table is upgraded in place. Also creates the
/// append-only history table (see [`super::history`]). Never updates or
/// deletes data.
pub async fn ensure_tracking_schema(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
) -> Result<(), ToolError> {
    let tracker = qualified(&cfg.tracking_schema, &cfg.tracking_table);

    // 1. Create the tracker table when missing (SQL Server has no
    //    CREATE TABLE IF NOT EXISTS; an OBJECT_ID guard is the
    //    idempotent equivalent).
    session
        .execute(
            &format!(
                "IF OBJECT_ID(N'{tracker}') IS NULL CREATE TABLE {tracker} (\
                 version NVARCHAR(64) NOT NULL, \
                 name NVARCHAR(256) NOT NULL, \
                 applied_at DATETIME2 NOT NULL, \
                 checksum NVARCHAR(128) NOT NULL, \
                 checksum_kind NVARCHAR(32) NOT NULL)"
            ),
            &[],
        )
        .await?;

    // 2. Idempotently add checksum_kind to a pre-existing Python table,
    //    backfilling the legacy default so old rows never read as drifted.
    session
        .execute(
            &format!(
                "IF NOT EXISTS (SELECT 1 FROM sys.columns \
                 WHERE object_id = OBJECT_ID(N'{tracker}') AND name = N'checksum_kind') \
                 ALTER TABLE {tracker} ADD checksum_kind NVARCHAR(32) NOT NULL \
                 CONSTRAINT DF_{table}_checksum_kind DEFAULT N'legacy-up'",
                table = cfg.tracking_table
            ),
            &[],
        )
        .await?;

    // 3. Append-only history table with a unique run id.
    let history = qualified(&cfg.tracking_schema, &cfg.history_table);
    session
        .execute(
            &format!(
                "IF OBJECT_ID(N'{history}') IS NULL CREATE TABLE {history} (\
                 run_id NVARCHAR(64) NOT NULL, \
                 version NVARCHAR(64) NOT NULL, \
                 direction NVARCHAR(8) NOT NULL, \
                 outcome NVARCHAR(16) NOT NULL, \
                 author NVARCHAR(128) NOT NULL, \
                 started_at DATETIME2 NOT NULL, \
                 finished_at DATETIME2 NOT NULL, \
                 checksum_kind NVARCHAR(32) NOT NULL, \
                 checksum NVARCHAR(128) NOT NULL, \
                 inserted BIGINT NOT NULL, \
                 updated BIGINT NOT NULL, \
                 soft_deleted BIGINT NOT NULL)"
            ),
            &[],
        )
        .await?;
    session
        .execute(
            &format!(
                "IF NOT EXISTS (SELECT 1 FROM sys.indexes \
                 WHERE name = N'UX_{table}_run_id' AND object_id = OBJECT_ID(N'{history}')) \
                 CREATE UNIQUE INDEX UX_{table}_run_id ON {history} (run_id)",
                table = cfg.history_table
            ),
            &[],
        )
        .await?;

    Ok(())
}

/// Record one migration as applied: a single INSERT into the tracker
/// table (the only write this module ever issues — no UPDATE, no
/// DELETE). The checksum kind distinguishes Python-era up-section
/// digests (`legacy-up`) from format-2 bundle digests (`bundle-sha256`),
/// so legacy applied files keep their Python-era checksum identity.
pub async fn record_applied(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
) -> Result<(), ToolError> {
    let kind = if bundle.checksum == legacy_up_checksum(bundle) {
        "legacy-up"
    } else {
        "bundle-sha256"
    };
    let (version, slug) = bundle
        .sql_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_migration_filename)
        .ok_or_else(|| {
            ToolError::Validation(format!(
                "not a migration file: {}",
                bundle.sql_path.display()
            ))
        })?;

    session
        .execute(
            &format!(
                "INSERT INTO {DEFAULT_TRACKING} \
                 (version, name, applied_at, checksum, checksum_kind) \
                 VALUES (@P1, @P2, SYSUTCDATETIME(), @P3, @P4)"
            ),
            &[
                DbValue::Text(version),
                DbValue::Text(slug),
                DbValue::Text(bundle.checksum.clone()),
                DbValue::Text(kind.to_string()),
            ],
        )
        .await?;
    Ok(())
}
