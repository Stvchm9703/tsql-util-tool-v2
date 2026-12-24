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
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;

use crate::archive::{self, ArchiveSummary};
use crate::backup::{BackupOptions, SnapshotGuard, backup_database, create_snapshot, sync_file};
use crate::data::SnapshotManifest;
use crate::data::snapshot::sha256_file;
use crate::db::{SqlServerConfig, SqlServerSession, connect_sqlserver};
use crate::description::{DescriptionSet, TypeDescription, read_description};
use crate::error::ToolError;
use crate::restore::{RestoreOptions, RestoreReport, restore_descriptions};
use crate::table_filter::TableFilter;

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
    /// Skip the data of tables matching these glob / `re:` regex patterns
    /// (see [`BackupOptions::exclude_tables`]).
    pub exclude_tables: Vec<String>,
    /// Description-only backup: no data files and no `manifest.toml`.
    pub skip_data: bool,
    /// Also export formatted `.sql` sidecars under `<output>/sql/`.
    pub emit_sql: bool,
    /// Number of parallel workers (also the number of database sessions
    /// opened for the run).
    pub jobs: usize,
    /// After a successful backup, pack the output directory into a
    /// verified `<output>.7z` archive and remove the directory.
    pub archive: bool,
    /// Maximum rows per data file; larger tables are split into ordered
    /// chunk files, `0` keeps one file per table (see
    /// [`BackupOptions::chunk_rows`]).
    pub chunk_rows: u64,
    /// Split tables larger than `chunk_rows` into contiguous
    /// clustered-key ranges, one job each (see
    /// [`BackupOptions::split_tables`]); opt-in because the ranges are
    /// read at different moments, so a split table is not one point in
    /// time.
    pub split_tables: bool,
    /// Back up from a SQL Server database snapshot: the run creates a
    /// snapshot of the source database (needs the CREATE DATABASE
    /// permission; a missing permission aborts before any backup file
    /// is written), opens the worker sessions on it — so every table
    /// and every range is read at one point in time — and drops it
    /// afterwards on success and on failure alike (see
    /// [`SnapshotGuard`]). The manifest records
    /// `consistency = "snapshot"`.
    pub db_snapshot: bool,
}

/// Show how `backup` would chunk the data, without writing anything: read
/// the catalog, size every selected table and print the chunk plan. With
/// `--split-tables` the number of key ranges each qualifying table would
/// be cut into is printed too.
pub async fn run_backup_plan(opts: BackupArgs) -> Result<(), ToolError> {
    TableFilter::new(&opts.exclude_tables)?;
    let (mut sessions, database) = sessions_from_env(opts.db_name.as_deref(), 1).await?;
    let backup_opts = backup_options(&opts, database.clone());
    let plan = crate::backup::plan_backup(&mut sessions, &backup_opts).await?;
    crate::progress::print_chunk_plan(&format!("Backup plan · {database}"), &plan);
    if backup_opts.split_tables {
        // The ranges each qualifying table would be cut into, from the
        // same statistics the run itself would use.
        let splits =
            crate::backup::plan_split_ranges(&mut sessions[0], &plan, &backup_opts).await?;
        for (table, ranges, est_rows) in splits {
            println!(
                "{table}: {ranges} ranges (est rows {})",
                crate::progress::fmt_int(est_rows)
            );
        }
    }
    Ok(())
}

fn backup_options(opts: &BackupArgs, db_name: String) -> BackupOptions {
    BackupOptions {
        skip_data: opts.skip_data,
        table_prefix: opts.table_prefix.clone().unwrap_or_default(),
        exclude_tables: opts.exclude_tables.clone(),
        emit_sql: opts.emit_sql,
        db_name,
        jobs: opts.jobs,
        chunk_rows: opts.chunk_rows,
        split_tables: opts.split_tables,
        from_db_snapshot: opts.db_snapshot,
    }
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
///
/// With `opts.archive` the finished backup directory is packed into
/// `<output>.7z` (refused up front, before connecting, when that file
/// already exists) and verified by unpacking it into a temp dir; only
/// then is the directory removed. A packing or verification failure
/// keeps the backup directory and removes the partial archive.
///
/// With `opts.db_snapshot` the run first creates a SQL Server database
/// snapshot of the source database and opens the worker sessions on the
/// SNAPSHOT, so every table and every range is read at one point in
/// time; the snapshot is dropped afterwards on success and on failure
/// alike (see [`run_backup_from_snapshot`]). A missing CREATE DATABASE
/// permission aborts before any backup file is written. Without the
/// flag nothing changes.
pub async fn run_backup(opts: BackupArgs) -> Result<SnapshotManifest, ToolError> {
    // `--archive`: refuse before connecting when `<output>.7z` already
    // exists (pack_dir refuses too, but only after the backup ran, so
    // this check keeps the database out of a doomed run).
    let archive_path = opts.archive.then(|| archive_path_for(&opts.output));
    if let Some(path) = &archive_path
        && fs::symlink_metadata(path).is_ok()
    {
        return Err(ToolError::Validation(format!(
            "archive already exists: {}",
            path.display()
        )));
    }
    // Reject a malformed exclude pattern before touching the database.
    TableFilter::new(&opts.exclude_tables)?;
    if opts.db_snapshot {
        return run_backup_from_snapshot(opts, archive_path).await;
    }
    // `jobs` sessions are opened before any work; if any of them fails
    // to open the command aborts with no partial backup on disk.
    let (mut sessions, database) = sessions_from_env(opts.db_name.as_deref(), opts.jobs).await?;
    run_backup_with_sessions(&mut sessions, &opts, &database, archive_path).await
}

/// The shared backup run over already-open worker sessions of
/// `database`: the dashboard, [`backup_database`], the summary lines and
/// the optional archiving.
async fn run_backup_with_sessions(
    sessions: &mut [SqlServerSession],
    opts: &BackupArgs,
    database: &str,
    archive_path: Option<PathBuf>,
) -> Result<SnapshotManifest, ToolError> {
    let backup_opts = backup_options(opts, database.to_string());
    let ui = crate::progress::session(
        "Backup",
        &format!("{database} -> {}", opts.output.display()),
    );
    let manifest = backup_database(sessions, &opts.output, &backup_opts).await?;
    // Stop the dashboard (and print its result table) before the plain
    // summary lines below.
    ui.finish();
    print_backup_summary(&opts.output, &manifest)?;
    if let Some(path) = &archive_path {
        archive_backup_dir(&opts.output, &manifest, path)?;
    }
    Ok(manifest)
}

/// `--db-snapshot`: one point in time for the whole backup.
///
/// One session into the SOURCE database creates the snapshot
/// (`{db}_bkp_{yyyymmddHHMMSS}`; see [`create_snapshot`]); a failure
/// there — e.g. a missing CREATE DATABASE permission — aborts BEFORE
/// any backup file is written. The `jobs` worker sessions then open
/// against the SNAPSHOT database name (the connection's `Database`
/// field) and the run itself is the ordinary one; the manifest records
/// the SOURCE database and `consistency = "snapshot"`. Afterwards the
/// worker sessions are closed (a database cannot be dropped while a
/// session is still connected to it) and the snapshot is dropped — on
/// success AND on every failure path, by [`SnapshotGuard::finish`]; a
/// drop failure warns on stderr with the exact `DROP DATABASE`
/// statement and does not undo the backup result.
async fn run_backup_from_snapshot(
    opts: BackupArgs,
    archive_path: Option<PathBuf>,
) -> Result<SnapshotManifest, ToolError> {
    let cfg = connection_config_from_env(opts.db_name.as_deref())?;
    let database = cfg.database.clone();
    // Create the snapshot before anything is written: the data-file
    // query and the CREATE DATABASE statement run on a session into the
    // source database, and any failure here returns with no backup file
    // on disk.
    let mut setup = connect_sqlserver(&cfg).await?;
    let snapshot = create_snapshot(&mut setup, &database).await?;
    drop(setup);
    // From here the snapshot exists; the guard makes sure it is dropped
    // again whatever happens below — the backup's outcome is captured
    // and only returned after the drop.
    let guard = SnapshotGuard::new(cfg.clone(), snapshot.clone());
    let outcome = snapshot_backup_run(&cfg, &database, &snapshot, &opts, archive_path).await;
    guard.finish().await;
    outcome
}

/// Open the worker sessions on the snapshot database and run the shared
/// backup body. Every failure — including opening a worker session — is
/// returned, never unwrapped: the caller drops the snapshot afterwards
/// either way. The manifest still records the SOURCE database; the
/// snapshot is the mechanism, not the subject.
async fn snapshot_backup_run(
    cfg: &SqlServerConfig,
    database: &str,
    snapshot: &str,
    opts: &BackupArgs,
    archive_path: Option<PathBuf>,
) -> Result<SnapshotManifest, ToolError> {
    // The worker connections' `Database` field is the snapshot's name,
    // so every read of the run sees the one point in time the snapshot
    // froze; if the snapshot is gone they all fail to open and nothing
    // is written.
    let mut snapshot_cfg = cfg.clone();
    snapshot_cfg.database = snapshot.to_string();
    let mut sessions = Vec::with_capacity(opts.jobs);
    for _ in 0..opts.jobs {
        sessions.push(connect_sqlserver(&snapshot_cfg).await?);
    }
    run_backup_with_sessions(&mut sessions, opts, database, archive_path).await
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
///
/// `desc_dir` may also be a `.7z` backup archive (see `backup
/// --archive`): it is unpacked into a fresh temp directory first
/// (`extracted N files from <archive>`) and the restore then runs from
/// that directory exactly as for a plain one; the temp directory is
/// removed on success and on failure alike. Detection lives here (not
/// in the CLI) so the TUI inherits it.
pub async fn run_restore(
    desc_dir: &Path,
    jobs: usize,
    opts: &RestoreOptions,
) -> Result<RestoreReport, ToolError> {
    // Reject a malformed exclude pattern before extracting or connecting.
    TableFilter::new(&opts.exclude_tables)?;
    if archive::is_7z_archive(desc_dir) {
        let guard = TempDirGuard::create("tsql-util-restore-extract")?;
        let summary = archive::unpack(desc_dir, guard.path())?;
        println!(
            "extracted {} files from {}",
            summary.files,
            desc_dir.display()
        );
        return restore_from_dir(guard.path(), jobs, opts).await;
    }
    restore_from_dir(desc_dir, jobs, opts).await
}

/// Open the sessions and run the restore from a plain description
/// directory, printing the object and data reports.
async fn restore_from_dir(
    dir: &Path,
    jobs: usize,
    opts: &RestoreOptions,
) -> Result<RestoreReport, ToolError> {
    let (mut sessions, database) = sessions_from_env(None, jobs).await?;
    let ui = crate::progress::session("Restore", &format!("{} -> {database}", dir.display()));
    let report = restore_descriptions(&mut sessions, dir, opts).await?;
    ui.finish();
    print_restore_report(&report);
    Ok(report)
}

/// Print the object and data-load reports of a finished restore run.
fn print_restore_report(report: &RestoreReport) {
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
}

// ---------------------------------------------------------------------------
// Backup archiving and archive extraction
// ---------------------------------------------------------------------------

/// Archive path for a backup output: `.7z` appended to the OUTPUT path
/// as given (`out` -> `out.7z`).
fn archive_path_for(output: &Path) -> PathBuf {
    let mut os = output.as_os_str().to_os_string();
    os.push(".7z");
    PathBuf::from(os)
}

/// Pack the finished backup directory `output` into `archive_path` and
/// verify the archive by unpacking it into a fresh temp dir and
/// comparing file count, total bytes and every manifest sha256 against
/// the unpacked Parquet files. Only after full verification — and a
/// disk flush of the archive — is the backup directory removed and
/// `archived N files (B bytes) to <archive>` printed; a packing or
/// verification failure keeps the directory and removes the partial or
/// unverified archive, and a flush failure aborts with the directory
/// and the verified archive both still in place.
fn archive_backup_dir(
    output: &Path,
    manifest: &SnapshotManifest,
    archive_path: &Path,
) -> Result<(), ToolError> {
    let packed = match archive::pack_dir(output, archive_path) {
        Ok(packed) => packed,
        Err(e) => {
            remove_partial_archive(archive_path);
            return Err(e);
        }
    };
    if let Err(e) = verify_packed_archive(archive_path, manifest, packed) {
        remove_partial_archive(archive_path);
        return Err(e);
    }
    // Verified: flush the archive to stable storage BEFORE the directory
    // it was packed from is removed — the archive is the durable copy now,
    // so a sync failure must abort while the directory still exists.
    sync_file(archive_path)?;
    fs::remove_dir_all(output)?;
    println!(
        "archived {} files ({} bytes) to {}",
        packed.files,
        packed.bytes,
        archive_path.display()
    );
    Ok(())
}

/// Unpack `archive_path` into a fresh temp dir and verify the unpacked
/// tree against the backup (the temp dir is always removed).
fn verify_packed_archive(
    archive_path: &Path,
    manifest: &SnapshotManifest,
    packed: ArchiveSummary,
) -> Result<(), ToolError> {
    let guard = TempDirGuard::create("tsql-util-archive-verify")?;
    archive::unpack(archive_path, guard.path())?;
    verify_unpacked_backup(guard.path(), manifest, packed)
}

/// Best-effort removal of a partial or unverified archive: the final
/// path plus pack_dir's `.tmp` working file.
fn remove_partial_archive(archive_path: &Path) {
    let _ = fs::remove_file(archive_path);
    let mut os = archive_path.as_os_str().to_os_string();
    os.push(".tmp");
    let _ = fs::remove_file(PathBuf::from(os));
}

/// Verify that a directory unpacked from a backup archive matches the
/// backup it was packed from: same regular-file count and total byte
/// count as `packed`, and every manifest entry's data file present with
/// the recorded SHA-256. With `--skip-data` the manifest lists no
/// tables, so verification reduces to the count/byte comparison.
fn verify_unpacked_backup(
    unpacked: &Path,
    manifest: &SnapshotManifest,
    packed: ArchiveSummary,
) -> Result<(), ToolError> {
    let (files, bytes) = dir_stats(unpacked)?;
    if files != packed.files || bytes != packed.bytes {
        return Err(ToolError::Validation(format!(
            "archive verify failed: expected {} files ({} bytes), found {} files ({} bytes)",
            packed.files, packed.bytes, files, bytes
        )));
    }
    for table in &manifest.tables {
        // Every chunk file of a table is checked on its own.
        for file in table.data_files() {
            let digest = sha256_file(&unpacked.join(&file.path))?;
            if !digest.eq_ignore_ascii_case(&file.sha256) {
                return Err(ToolError::Validation(format!(
                    "archive verify failed: {} ({}) sha256 mismatch (expected {}, computed {})",
                    table.table, file.path, file.sha256, digest
                )));
            }
        }
    }
    Ok(())
}

/// Recursive regular-file count and total byte count under `dir`.
fn dir_stats(dir: &Path) -> Result<(u64, u64), ToolError> {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                stack.push(path);
            } else {
                files += 1;
                bytes += entry.metadata()?.len();
            }
        }
    }
    Ok((files, bytes))
}

/// A fresh, uniquely named empty directory under `std::env::temp_dir()`
/// that is removed (best-effort, recursively) when the guard is
/// dropped. Used for archive verification and `.7z` restore
/// extraction, so the temp dir goes away on success and on every
/// failure path alike.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, ToolError> {
        Ok(TempDirGuard {
            path: unique_temp_dir(prefix)?,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Create a fresh, uniquely named (and empty) directory under
/// `std::env::temp_dir()`. Uniqueness comes from `create_dir` refusing
/// an existing path; the attempt counter also covers leftovers from an
/// earlier run that reused the same process id.
fn unique_temp_dir(prefix: &str) -> Result<PathBuf, ToolError> {
    let base = env::temp_dir();
    for attempt in 0..u32::MAX {
        let candidate = base.join(format!("{prefix}-{}-{attempt}", process::id()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(ToolError::Validation(
        "could not create a unique temporary directory".into(),
    ))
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
    let row_counts: HashMap<&str, (u64, usize)> = manifest
        .tables
        .iter()
        .map(|t| (t.table.as_str(), (t.row_count, t.data_files().len())))
        .collect();

    println!(
        "backup complete: {} objects to {} (0 failed)",
        object_count(&set),
        output.display()
    );
    for t in &set.tables {
        let name = format!("{}.{}", t.schema, t.name);
        match row_counts.get(name.as_str()) {
            Some((rows, files)) if *files > 1 => {
                println!("  table {name} ({rows} rows, {files} files)")
            }
            Some((rows, _)) => println!("  table {name} ({rows} rows)"),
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

#[cfg(test)]
mod archive_verify_tests {
    use std::fs;
    use std::path::Path;

    use crate::archive;
    use crate::data::SnapshotManifest;
    use crate::data::manifest::{SnapshotFormat, SnapshotMode, TableSnapshot};
    use crate::data::snapshot::sha256_file;

    use super::{TempDirGuard, verify_unpacked_backup};

    /// Write a synthetic backup-shaped directory — `manifest.toml` plus
    /// `data/dbo.demo.parquet` whose manifest entry records the file's
    /// real sha256 — and return the backup's in-memory manifest.
    fn synthetic_backup(dir: &Path) -> SnapshotManifest {
        fs::create_dir_all(dir.join("data")).unwrap();
        let rel = "data/dbo.demo.parquet";
        let data_path = dir.join(rel);
        // Not real Parquet: verification only digests bytes.
        fs::write(&data_path, b"PAR1\x00\x01payload\x02").unwrap();
        let digest = sha256_file(&data_path).unwrap();
        let manifest = SnapshotManifest {
            snapshot_format_version: 1,
            engine: "sqlserver".into(),
            dialect: "tsql".into(),
            tables: vec![TableSnapshot {
                table: "dbo.demo".into(),
                mode: SnapshotMode::Complete,
                format: SnapshotFormat::Parquet,
                path: rel.into(),
                row_count: 1,
                sha256: digest,
                provenance: None,
                files: Vec::new(),
            }],
        };
        let manifest_text = toml::to_string(&manifest).unwrap();
        fs::write(dir.join("manifest.toml"), manifest_text).unwrap();
        manifest
    }

    #[test]
    fn archive_verify_roundtrip() {
        let backup = TempDirGuard::create("tsql-util-test-src").unwrap();
        let work = TempDirGuard::create("tsql-util-test-arch").unwrap();
        let manifest = synthetic_backup(backup.path());
        let archive_path = work.path().join("backup.7z");
        let packed = archive::pack_dir(backup.path(), &archive_path).unwrap();

        // A faithful unpack verifies.
        let unpacked = TempDirGuard::create("tsql-util-test-out").unwrap();
        archive::unpack(&archive_path, unpacked.path()).unwrap();
        assert!(verify_unpacked_backup(unpacked.path(), &manifest, packed).is_ok());

        // One corrupted byte in the unpacked data file (same length, so
        // the byte count still matches) fails the digest check.
        let data = unpacked.path().join("data/dbo.demo.parquet");
        let mut bytes = fs::read(&data).unwrap();
        bytes[3] ^= 0xff;
        fs::write(&data, bytes).unwrap();
        assert!(verify_unpacked_backup(unpacked.path(), &manifest, packed).is_err());

        // A corrupted manifest digest fails against a faithful unpack.
        let faithful = TempDirGuard::create("tsql-util-test-out2").unwrap();
        archive::unpack(&archive_path, faithful.path()).unwrap();
        let mut bad = manifest.clone();
        bad.tables[0].sha256 = "0".repeat(64);
        assert!(verify_unpacked_backup(faithful.path(), &bad, packed).is_err());
    }
}
