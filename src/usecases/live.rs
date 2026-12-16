//! Live use cases: `backup` and `restore` against a real SQL Server.
//!
//! Both functions are thin orchestration over the live stack from
//! [`crate::db`], [`crate::backup`] and [`crate::restore`]; the CLI adds no
//! business logic on top of them and the (later) TUI will call these same
//! functions.
//!
//! Credentials never come from command-line arguments: the connection is
//! read from the `DATABASE_CONNECTION` environment variable, optionally
//! provided through a project `.env` file (loaded best-effort with
//! `dotenvy`; when `dotenvy` rejects the file — e.g. an unquoted value
//! containing a space, which python-dotenv accepts — `DATABASE_CONNECTION`
//! alone is re-read with lenient python-dotenv-like rules, and a static
//! message that never echoes `.env` content is reported when even that
//! fails). The connection string is
//! parsed by [`SqlServerConfig::from_connection_string`], whose errors
//! never echo any part of it, and the session layer never includes
//! credentials in its error text — so no failure path can leak the
//! password or the connection string.
//!
//! Output contract (mirroring the Python tool where its source could be
//! consulted; see the intentional-differences notes below):
//!
//! * `backup` prints `backup complete: N objects to <output> (K failed)`
//!   followed by one line per backed-up object.
//! * `restore` prints `created X objects, Y failed` followed by one line
//!   per created and per failed object.
//!
//! Intentional differences vs the Python CLI
//! (`C:\repos\tsql-util-tool-source\src\tsql_util\cli.py`, not available on
//! this machine, so the exact Python wording could not be copied):
//!
//! 1. `backup_database` aborts on the first failing object instead of
//!    continuing per object, so the success line always reports `0
//!    failed` and ANY object failure produces a non-zero exit through the
//!    error path (the spec's "exit non-zero if any object failed" holds).
//! 2. `--db-name NAME` overrides the database in the connection string
//!    (the session connects straight into that database); without it the
//!    connection string's `Database`/`Initial Catalog` wins, defaulting to
//!    `master`.
//! 3. Non-strict `restore` also exits non-zero when any object failed
//!    (`--strict` additionally aborts at the first failing object);
//!    a run that reports failures must not look successful to scripts.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::backup::{BackupOptions, backup_database};
use crate::data::SnapshotManifest;
use crate::db::{SqlServerConfig, SqlServerSession, connect_sqlserver};
use crate::description::{DescriptionSet, TypeDescription, read_description};
use crate::error::ToolError;
use crate::restore::{RestoreOptions, RestoreReport, restore_descriptions};

/// Arguments of [`run_backup`], as parsed from the `backup` subcommand.
#[derive(Debug, Clone)]
pub struct BackupArgs {
    /// Directory to write the backup into.
    pub output: PathBuf,
    /// Database to back up; overrides the connection string's database.
    pub db_name: Option<String>,
    /// Dump only tables whose `schema.name` or bare name starts with this
    /// prefix (the description tree still covers every table).
    pub table_prefix: Option<String>,
    /// Description-only backup: no data files and no `manifest.toml`.
    pub skip_data: bool,
    /// Also export formatted `.sql` sidecars under `<output>/sql/`.
    pub emit_sql: bool,
    /// Number of parallel workers (also the number of database sessions
    /// opened for the run).
    pub jobs: usize,
}

/// Back up the live database behind `DATABASE_CONNECTION` (or
/// `opts.db_name`) into `opts.output`.
///
/// Prints `backup complete: N objects to <output> (0 failed)` followed by
/// one line per backed-up object. `N` counts every extracted description
/// object (tables, views, procedures, functions, indexes, types and
/// synonyms); the list adds the validated row count to every table whose
/// data was dumped.
///
/// Any failure — missing or malformed connection settings, bad
/// credentials, an unreadable catalog object, a table that could not be
/// dumped — returns an [`Err`] and no success line is printed, so the
/// caller exits non-zero without any credential in the error text.
pub async fn run_backup(opts: BackupArgs) -> Result<SnapshotManifest, ToolError> {
    // `jobs` sessions are opened before any work; if any of them fails
    // to open the command aborts with no partial backup on disk.
    let (mut sessions, database) = sessions_from_env(opts.db_name.as_deref(), opts.jobs).await?;
    let backup_opts = BackupOptions {
        skip_data: opts.skip_data,
        table_prefix: opts.table_prefix.clone().unwrap_or_default(),
        emit_sql: opts.emit_sql,
        db_name: database,
        jobs: opts.jobs,
    };
    let manifest = backup_database(&mut sessions, &opts.output, &backup_opts).await?;
    print_backup_summary(&opts.output, &manifest)?;
    Ok(manifest)
}

/// Restore the description directory `desc_dir` into the live database
/// behind `DATABASE_CONNECTION`, in dependency order.
///
/// Prints `created X objects, Y failed` followed by one line per created
/// and per failed object. With `strict = true` the very first failing
/// object aborts the run and returns an [`Err`] naming it (no success
/// line is printed, so the caller exits non-zero). With `strict = false`
/// failures are collected in the report; the caller is expected to exit
/// non-zero whenever the report lists any failure.
///
/// Restore is NOT atomic: objects created before a failure stay created
/// (see [`crate::restore`]). `jobs` database sessions are opened before
/// any work (a failure to open any of them aborts with no partial
/// restore); the object phase is sequential on the first session, and the
/// data phase loads tables concurrently, one session per table.
pub async fn run_restore(
    desc_dir: &Path,
    jobs: usize,
    opts: &RestoreOptions,
) -> Result<RestoreReport, ToolError> {
    let (mut sessions, _) = sessions_from_env(None, jobs).await?;
    let report = restore_descriptions(&mut sessions, desc_dir, opts).await?;
    println!(
        "created {} objects, {} failed",
        report.created.len(),
        report.failed.len()
    );
    for name in &report.created {
        println!("  created {name}");
    }
    for (name, err) in &report.failed {
        println!("  failed {name}: {err}");
    }
    if let Some(data) = &report.data {
        let rows: u64 = data.loaded.iter().map(|(_, n)| *n).sum();
        println!(
            "loaded {} tables ({} rows), {} skipped, {} failed",
            data.loaded.len(),
            rows,
            data.skipped.len(),
            data.failed.len()
        );
        for (name, reason) in &data.skipped {
            println!("  skipped {name}: {reason}");
        }
        for (name, err) in &data.failed {
            println!("  failed {name}: {err}");
        }
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

/// True when a non-empty `DATABASE_CONNECTION` is configured, after
/// best-effort `.env` loading. Read-only check; the value itself never
/// leaves this function.
pub(crate) fn connection_configured() -> bool {
    let _ = dotenvy::dotenv();
    env::var("DATABASE_CONNECTION").is_ok_and(|value| !value.trim().is_empty())
}

/// Resolve the SQL Server connection config from `DATABASE_CONNECTION`.
///
/// `.env` is loaded best-effort first (a missing or unreadable `.env` is
/// not an error), so credentials can live in a project `.env` file. A
/// real exported `DATABASE_CONNECTION` (or one set by `.env` lines
/// `dotenvy` loaded before a bad line) always wins. If `dotenvy` rejected
/// the file and the variable is still unset, the nearest `.env` (current
/// directory, then its ancestors — the same lookup `dotenvy` uses) is
/// re-read and only `DATABASE_CONNECTION` is extracted with lenient
/// python-dotenv-like rules ([`dotenv_value_lenient`]). If that also finds
/// nothing, a static validation error explains that `.env` could not be
/// parsed; the `dotenvy` error itself is never printed because its
/// `Display` echoes the raw `.env` line, password included.
///
/// The connection string itself is parsed by
/// [`SqlServerConfig::from_connection_string`], which never echoes any
/// part of it in its errors.
///
/// `db_name`, when given, overrides the connection string's database; a
/// session built from the returned [`SqlServerConfig`] connects straight
/// into that database, whose name is the config's `database` field (for
/// [`BackupOptions::db_name`]).
pub(crate) fn connection_config_from_env(
    db_name: Option<&str>,
) -> Result<SqlServerConfig, ToolError> {
    // Best effort: a missing or unreadable .env simply falls back to the
    // environment; only a *parse* failure is remembered. The error value is
    // deliberately dropped: its Display echoes the raw .env line.
    let env_parse_failed = matches!(dotenvy::dotenv(), Err(dotenvy::Error::LineParse(..)));
    let connection = match env::var("DATABASE_CONNECTION") {
        Ok(value) => value,
        Err(_) if env_parse_failed => {
            let lenient = env::current_dir()
                .ok()
                .and_then(|cwd| {
                    cwd.ancestors()
                        .map(|dir| dir.join(".env"))
                        .find(|path| path.is_file())
                })
                .and_then(|path| fs::read_to_string(path).ok())
                .and_then(|contents| dotenv_value_lenient(&contents, "DATABASE_CONNECTION"));
            match lenient {
                Some(value) => value,
                None => {
                    return Err(ToolError::Validation(
                        "DATABASE_CONNECTION is not set and .env could not be parsed (a value \
                         contains an unquoted space or other unsupported syntax); wrap the value \
                         in double quotes, e.g. \
                         DATABASE_CONNECTION=\"Server=host,1433;User Id=...;Password=...\""
                            .into(),
                    ));
                }
            }
        }
        Err(_) => {
            return Err(ToolError::Validation(
                "DATABASE_CONNECTION is not set (export it or add it to .env)".into(),
            ));
        }
    };
    let mut cfg = SqlServerConfig::from_connection_string(&connection)?;
    if let Some(name) = db_name.filter(|n| !n.is_empty()) {
        cfg.database = name.to_string();
    }
    Ok(cfg)
}

/// Connect to SQL Server using `DATABASE_CONNECTION`; see
/// [`connection_config_from_env`] for the `.env` handling and error
/// contract (no credential can appear in any error text).
///
/// The second return value is the effective database name (for
/// [`BackupOptions::db_name`]).
pub(crate) async fn session_from_env(
    db_name: Option<&str>,
) -> Result<(SqlServerSession, String), ToolError> {
    let cfg = connection_config_from_env(db_name)?;
    let database = cfg.database.clone();
    let session = connect_sqlserver(&cfg).await?;
    Ok((session, database))
}

/// Open `count` sessions from the env-resolved connection config (the
/// same resolution and error contract as [`session_from_env`]).
///
/// All sessions are opened before any work starts, so a failure to open
/// any of them aborts the command with no partial work; credentials
/// never appear in the error text.
pub(crate) async fn sessions_from_env(
    db_name: Option<&str>,
    count: usize,
) -> Result<(Vec<SqlServerSession>, String), ToolError> {
    let cfg = connection_config_from_env(db_name)?;
    let database = cfg.database.clone();
    let mut sessions = Vec::with_capacity(count);
    for _ in 0..count {
        sessions.push(connect_sqlserver(&cfg).await?);
    }
    Ok((sessions, database))
}

/// Extract `key` from `.env` `contents` with lenient, python-dotenv-like
/// rules (pure; no I/O, no environment mutation).
///
/// Every line is trimmed; empty lines and `#` comments are skipped and an
/// optional leading `export ` is stripped. The line is split at the first
/// `=` and the trimmed left side must equal `key`. The trimmed value is
/// returned verbatim between matching `"` or `'` quotes; otherwise it is
/// cut at the first whitespace-preceded `#` (inline comment) and trimmed.
/// Unquoted values may contain spaces. The first matching line wins (the
/// same rule as `dotenvy`). No variable substitution is performed.
fn dotenv_value_lenient(contents: &str, key: &str) -> Option<String> {
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let v = v.trim();
        let b = v.as_bytes();
        if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
            return Some(v[1..v.len() - 1].to_string());
        }
        let cut = v
            .char_indices()
            .find(|&(i, c)| c == '#' && v[..i].ends_with(char::is_whitespace))
            .map_or(v.len(), |(i, _)| i);
        return Some(v[..cut].trim().to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// Output helpers
// ---------------------------------------------------------------------------

/// Print the backup summary line and the per-object result list.
///
/// [`read_description`] re-reads the description tree that
/// `backup_database` just wrote, so the list covers every extracted
/// object; tables additionally show their validated snapshot row count
/// from the manifest. `(0 failed)` is fixed: the backup stack aborts on
/// the first failing object, so this line can only appear after every
/// object succeeded.
fn print_backup_summary(output: &Path, manifest: &SnapshotManifest) -> Result<(), ToolError> {
    let set = read_description(output)?;
    let row_counts: HashMap<&str, u64> = manifest
        .tables
        .iter()
        .map(|t| (t.table.as_str(), t.row_count))
        .collect();

    println!(
        "backup complete: {} objects to {} (0 failed)",
        object_count(&set),
        output.display()
    );
    for t in &set.tables {
        let name = format!("{}.{}", t.schema, t.name);
        match row_counts.get(name.as_str()) {
            Some(rows) => println!("  table {name} ({rows} rows)"),
            None => println!("  table {name}"),
        }
    }
    for v in &set.views {
        println!("  view {}.{}", v.schema, v.name);
    }
    for p in &set.procedures {
        println!("  procedure {}.{}", p.schema, p.name);
    }
    for f in &set.functions {
        println!("  function {}.{}", f.schema, f.name);
    }
    for i in &set.indexes {
        println!(
            "  index {}.{} on {}.{}",
            i.schema, i.name, i.schema, i.table
        );
    }
    for ty in &set.types {
        match ty {
            TypeDescription::Alias(a) => println!("  type {}.{}", a.schema, a.name),
            TypeDescription::Table(t) => println!("  type {}.{}", t.schema, t.name),
        }
    }
    for s in &set.synonyms {
        println!("  synonym {}.{}", s.schema, s.name);
    }
    Ok(())
}

/// Number of objects in a description set, matching the offline
/// `parsed N objects` counting convention.
fn object_count(set: &DescriptionSet) -> usize {
    set.tables.len()
        + set.views.len()
        + set.procedures.len()
        + set.functions.len()
        + set.indexes.len()
        + set.types.len()
        + set.synonyms.len()
}

#[cfg(test)]
mod tests {
    use super::dotenv_value_lenient;

    const KEY: &str = "DATABASE_CONNECTION";

    fn lenient(contents: &str) -> Option<String> {
        dotenv_value_lenient(contents, KEY)
    }

    #[test]
    fn unquoted_full_connection_string_with_space() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=Server=h,1433;User Id=sa;Password=p").as_deref(),
            Some("Server=h,1433;User Id=sa;Password=p")
        );
    }

    #[test]
    fn unquoted_value_with_space() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=User Id=sa").as_deref(),
            Some("User Id=sa")
        );
    }

    #[test]
    fn double_quoted_value_is_unquoted() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=\"User Id=sa;Password=p\"").as_deref(),
            Some("User Id=sa;Password=p")
        );
    }

    #[test]
    fn export_prefix_and_single_quotes() {
        assert_eq!(
            lenient("export DATABASE_CONNECTION='a b'").as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn comments_and_other_keys_skipped_first_wins() {
        let contents = "# comment\n\nOTHER=1\n  # DATABASE_CONNECTION=commented\nDATABASE_CONNECTION=first\nDATABASE_CONNECTION=second\n";
        assert_eq!(lenient(contents).as_deref(), Some("first"));
    }

    #[test]
    fn inline_comment_is_cut() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=a b # note").as_deref(),
            Some("a b")
        );
        // A `#` not preceded by whitespace is part of the value.
        assert_eq!(
            lenient("DATABASE_CONNECTION=Password=p#1").as_deref(),
            Some("Password=p#1")
        );
    }

    #[test]
    fn missing_key_is_none() {
        assert_eq!(lenient("OTHER=x\n# DATABASE_CONNECTION=y\n"), None);
        assert_eq!(lenient(""), None);
    }
}
