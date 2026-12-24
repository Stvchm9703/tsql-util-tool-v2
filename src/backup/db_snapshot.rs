//! `backup --db-snapshot`: the SQL Server database snapshot that makes a
//! backup one point in time.
//!
//! A snapshot is created with `CREATE DATABASE ... AS SNAPSHOT OF`: a new
//! database name whose files are sparse copies-on-write of the source
//! database's data files, and every read through the snapshot sees the
//! source exactly as it was at the moment of creation. The backup opens
//! its worker sessions on the snapshot database (see
//! `crate::usecases::live`), so every table and every range of the run is
//! read from that one moment.
//!
//! A snapshot's sparse files hold the source database's original pages
//! until the snapshot is dropped, so the snapshot created for a backup
//! MUST be dropped again on success AND on every failure path;
//! [`SnapshotGuard`] is that cleanup. Creating one needs the
//! `CREATE DATABASE` permission on the server; a missing permission
//! fails the backup before any backup file is written.

use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Timelike};

use super::quote_ident;
use crate::db::{DbSession, DbValue, SqlServerConfig, connect_sqlserver};
use crate::error::ToolError;

/// The snapshot name for database `db`: `{db}_bkp_{yyyymmddHHMMSS}` in
/// UTC — unique per source database and second, and recognizable as this
/// tool's snapshot.
pub fn snapshot_name(db: &str) -> String {
    format!("{db}_bkp_{}", utc_stamp())
}

/// UTC `yyyymmddHHMMSS` of the current moment. `chrono` is built without
/// the clock feature, so the Unix seconds are converted through
/// `DateTime::from_timestamp` instead of asking for a wall clock.
fn utc_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dt = DateTime::from_timestamp(secs as i64, 0)
        .expect("unix seconds are within the datetime range");
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

/// The `CREATE DATABASE ... AS SNAPSHOT OF` statement that creates the
/// snapshot `name` of database `db`: one `(NAME = ..., FILENAME = ...)`
/// clause per data file, `files` being the source's `(logical name,
/// physical path)` pairs from `sys.database_files`. Database, snapshot
/// and logical file names are bracket-escaped (`]` becomes `]]`); each
/// snapshot file path — the source file's physical path plus
/// `.{snapshot name}.ss` — is quote-escaped (`'` becomes `''`) inside its
/// `N'...'` literal.
pub fn create_sql(db: &str, name: &str, files: &[(String, String)]) -> String {
    let clauses = files
        .iter()
        .map(|(logical, physical)| {
            // The snapshot's own file path: the source file's physical
            // path plus the snapshot name and the `.ss` suffix, so two
            // snapshots of the same source never share a file.
            let path = format!("{physical}.{name}.ss");
            format!(
                "(NAME = {}, FILENAME = N'{}')",
                quote_ident(logical),
                quote_literal(&path)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE DATABASE {} ON {clauses} AS SNAPSHOT OF {}",
        quote_ident(name),
        quote_ident(db)
    )
}

/// The `DROP DATABASE` statement that removes the snapshot `name` (the
/// name is bracket-escaped).
pub fn drop_sql(name: &str) -> String {
    format!("DROP DATABASE {}", quote_ident(name))
}

/// Quote-escape one `N'...'` string literal: `'` becomes `''`.
fn quote_literal(value: &str) -> String {
    value.replace('\'', "''")
}

/// The data files of the session's current database as `(logical name,
/// physical path)` pairs, from `sys.database_files` (`type = 0`: a
/// snapshot copies data files only, never the log). One row per file, in
/// catalog order.
async fn data_files<S: DbSession>(session: &mut S) -> Result<Vec<(String, String)>, ToolError> {
    const SQL: &str = "SELECT name, physical_name FROM sys.database_files WHERE type = 0";
    let rows = session.query(SQL, &[]).await?;
    rows.iter()
        .map(|row| match (row.get("name"), row.get("physical_name")) {
            (Some(DbValue::Text(name)), Some(DbValue::Text(path))) => {
                Ok((name.clone(), path.clone()))
            }
            _ => Err(ToolError::Db(
                "sys.database_files did not return the data file names and paths".into(),
            )),
        })
        .collect()
}

/// Create a database snapshot of `db` on `session` — which must be
/// connected to `db` itself, because `sys.database_files` describes the
/// session's own database — and return the snapshot's name (see
/// [`snapshot_name`]).
///
/// The statement runs as one batch; without the `CREATE DATABASE`
/// permission the server rejects it and this returns an error, which
/// aborts the backup before any backup file is written.
pub async fn create_snapshot<S: DbSession>(session: &mut S, db: &str) -> Result<String, ToolError> {
    let name = snapshot_name(db);
    let files = data_files(session).await?;
    if files.is_empty() {
        return Err(ToolError::Db(format!(
            "{db} reports no data files in sys.database_files"
        )));
    }
    session
        .execute_batch(&create_sql(db, &name, &files))
        .await?;
    Ok(name)
}

/// A created database snapshot that must be dropped again: its sparse
/// files hold the source database's original pages until the snapshot is
/// dropped, so a leaked snapshot is a bug, not just a leftover.
///
/// [`SnapshotGuard::finish`] opens a fresh session on the source
/// database's connection settings and runs the `DROP DATABASE`; the
/// backup calls it on success AND on every failure path, after closing
/// the worker sessions (a database cannot be dropped while a session is
/// still connected to it). A drop failure only warns on stderr — the
/// snapshot name and the exact `DROP DATABASE` statement, never
/// credentials — and never changes the backup's outcome. If the run
/// panics before `finish`, `Drop` prints the same statement so the
/// operator can remove the snapshot by hand.
pub struct SnapshotGuard {
    /// Connection settings for the drop session's fresh connection (into
    /// the source database; the worker sessions on the snapshot are
    /// closed before the drop runs).
    cfg: SqlServerConfig,
    /// The snapshot's database name.
    name: String,
    /// Set by `finish` (even when the drop failed) so `Drop` stays
    /// silent on the ordinary exit paths.
    finished: bool,
}

impl SnapshotGuard {
    /// Guard the snapshot `name` of the database behind `cfg`.
    pub fn new(cfg: SqlServerConfig, name: String) -> Self {
        SnapshotGuard {
            cfg,
            name,
            finished: false,
        }
    }

    /// Drop the guarded snapshot through a fresh session. Never fails:
    /// a failed drop is reported on stderr together with the statement
    /// to run by hand, and left for the operator.
    pub async fn finish(mut self) {
        self.finished = true;
        if let Err(e) = self.drop_snapshot().await {
            eprintln!(
                "warning: the database snapshot {} was not dropped: {e}",
                self.name
            );
            eprintln!("drop it manually with: {}", drop_sql(&self.name));
        }
    }

    /// Open the drop session and run the `DROP DATABASE` statement.
    async fn drop_snapshot(&mut self) -> Result<(), ToolError> {
        let mut session = connect_sqlserver(&self.cfg).await?;
        session.execute_batch(&drop_sql(&self.name)).await
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        if !self.finished {
            // A panic between creating the guard and finishing it: the
            // snapshot still exists. Async work cannot run from `Drop`,
            // so leave the operator the exact statement to run.
            eprintln!(
                "warning: the database snapshot {} may still exist; \
                 drop it manually with: {}",
                self.name,
                drop_sql(&self.name)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The plan's pinned fixture: a database and snapshot name with `]`
    /// (bracket-escaped), a physical path with `'` (quote-escaped) and
    /// the `.{snapshot name}.ss` suffix on every data file.
    #[test]
    fn snapshot_sql_covers_every_data_file_and_escapes_names() {
        assert_eq!(
            create_sql("a]b", "a]b_bkp_1", &[("data".into(), r"D:\x'y.mdf".into())]),
            r"CREATE DATABASE [a]]b_bkp_1] ON (NAME = [data], FILENAME = N'D:\x''y.mdf.a]b_bkp_1.ss') AS SNAPSHOT OF [a]]b]"
        );
    }

    /// One ON clause per data file, in the given order.
    #[test]
    fn snapshot_sql_lists_one_clause_per_data_file() {
        assert_eq!(
            create_sql(
                "db",
                "db_bkp_1",
                &[
                    ("data".into(), r"C:\d\data.mdf".into()),
                    ("data2".into(), r"C:\d\data2.ndf".into())
                ]
            ),
            r"CREATE DATABASE [db_bkp_1] ON (NAME = [data], FILENAME = N'C:\d\data.mdf.db_bkp_1.ss'), (NAME = [data2], FILENAME = N'C:\d\data2.ndf.db_bkp_1.ss') AS SNAPSHOT OF [db]"
        );
    }

    /// The drop statement bracket-escapes the snapshot name.
    #[test]
    fn drop_sql_quotes_the_snapshot_name() {
        assert_eq!(drop_sql("a]b_bkp_1"), "DROP DATABASE [a]]b_bkp_1]");
    }

    /// The snapshot name is `{db}_bkp_` plus fourteen UTC timestamp
    /// digits.
    #[test]
    fn snapshot_name_is_db_bkp_plus_utc_stamp() {
        let name = snapshot_name("source");
        let prefix = "source_bkp_";
        assert!(name.starts_with(prefix), "{name}");
        assert_eq!(name.len(), prefix.len() + 14);
        assert!(name[prefix.len()..].bytes().all(|b| b.is_ascii_digit()));
    }
}
