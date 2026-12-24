//! Migration use cases: `migrate init/new/up/rollback/status/load/history`,
//! `datasync` and the explicit legacy CSV conversion.
//!
//! The CLI and (in a later plan) the TUI both call these functions; the
//! interface layer adds no business logic on top of the `migration`
//! module. Output contract: normal output goes to stdout, warnings and
//! failure run ids go to stderr, and every failure is a [`ToolError`] so
//! the caller exits non-zero.
//!
//! Live commands (`up`, `rollback/down`, `status`, `load`, `history`)
//! connect through `DATABASE_CONNECTION` exactly like `backup`/`restore`;
//! credentials are never printed. `status` deliberately works without a
//! configured database (the tracker is then treated as empty), so a
//! fresh project can be inspected before any connection exists.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::data::legacy_csv::convert_legacy_csv;
use crate::data::manifest::TableSnapshot;
use crate::data::plan::{TablePolicy, plan_data_change_with_progress};
use crate::data::snapshot::validate_snapshot;
use crate::data::stream_plan::write_bundle_streaming;
use crate::db::DbSession;
use crate::description::{Engine, TableDescription};
use crate::error::ToolError;
use crate::migration::diagnostics::DIAGNOSTICS_DIR;
use crate::migration::file::{parse_migration_filename, write_schema_migration};
use crate::migration::history::{HistoryEvent, append_history};
use crate::migration::repository::{
    HistoryRow, MigrationState, compute_status, discover_migrations, legacy_up_checksum,
    read_applied, read_history,
};
use crate::migration::rollback::apply_down_in_project;
use crate::migration::runner::{
    apply_schema_down_in_project, apply_schema_up_in_project, apply_up_in_project, new_run_id,
    utc_now_text, utc_version_from_unix, utc_version_now,
};
use crate::migration::tracker::{ensure_tracking_schema, record_applied};
use crate::migration::{
    MigrationBundle, MigrationConfig, MigrationKind, MigrationMeta, RollbackKind, write_bundle,
};
use crate::sql::split_go_batches;
use crate::table_filter::TableFilter;
use crate::usecases::live::{connection_configured, session_from_env};
use crate::usecases::offline::diff_to_sql;

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// Arguments of [`run_init`], as parsed from the `migrate init` command.
#[derive(Debug, Clone)]
pub struct InitArgs {
    /// Project directory to initialize.
    pub project: PathBuf,
    /// Overwrite an existing `migrate.toml`.
    pub force: bool,
}

/// Template `migrate.toml`: SQL Server 2017 (compatibility level 140)
/// only; `default_author` is left empty on purpose so `migrate new`
/// fails with a clear message until it is set (or `--author` is passed).
const INIT_CONFIG_TEMPLATE: &str = r#"# tsql-util migration project configuration.
# Target: SQL Server 2017 (compatibility level 140) only.
# Author stamped into new migrations when --author is not given;
# left empty on purpose so `migrate new` fails with a clear message
# until it is set (or --author is passed).
default_author = ""

[engine]
kind = "sqlserver"
dialect = "tsql"
compatibility_level = 140

# Optional project-level soft-delete defaults; per-table values win.
# [soft_delete_defaults]
# deleted_value = "D"
# actor = "migrate"
# audit_clock = "server_utc"

# One entry per table that may appear in a data sync.
# [[data_tables]]
# table = "dbo.Gizmo"
# key_columns = ["GizmoId"]
"#;

/// Initialize a migration project: `migrate.toml`, `migrations/` and a
/// `.gitignore` covering `_diagnostics/` (local failure traces, T3-P7A)
/// and `.env` (connection settings).
pub fn run_init(args: InitArgs) -> Result<(), ToolError> {
    let project = &args.project;
    fs::create_dir_all(project)?;
    let config_path = project.join("migrate.toml");
    if config_path.exists() && !args.force {
        return Err(ToolError::Validation(format!(
            "{} already exists; use --force to overwrite",
            config_path.display()
        )));
    }
    fs::write(&config_path, INIT_CONFIG_TEMPLATE)?;
    fs::create_dir_all(project.join("migrations"))?;
    ensure_gitignore(project)?;
    println!("initialized migration project in {}", project.display());
    Ok(())
}

/// Create or extend the project `.gitignore` so `_diagnostics/` and
/// `.env` are never committed; existing lines are kept untouched.
fn ensure_gitignore(project: &Path) -> Result<(), ToolError> {
    let path = project.join(".gitignore");
    let mut text = fs::read_to_string(&path).unwrap_or_default();
    for line in ["_diagnostics/", ".env"] {
        if !text.lines().any(|existing| existing.trim() == line) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
            text.push('\n');
        }
    }
    fs::write(&path, &text)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared project loading
// ---------------------------------------------------------------------------

/// Read and validate the project's `migrate.toml`, then discover every
/// migration file (fully parsed and validated) under its `migrations_dir`.
fn load_project(project: &Path) -> Result<(MigrationConfig, Vec<MigrationBundle>), ToolError> {
    if !project.join("migrate.toml").exists() {
        return Err(ToolError::Validation(format!(
            "no migrate.toml in {}; run `migrate init` first",
            project.display()
        )));
    }
    let cfg = crate::migration::read_migration_config(project)?;
    let files = discover_migrations(&project.join(&cfg.migrations_dir))?;
    Ok((cfg, files))
}

/// Version stamp of a bundle's file name (`YYYYMMDD_HHMMSS`).
fn file_version(bundle: &MigrationBundle) -> String {
    bundle
        .sql_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_migration_filename)
        .map(|(version, _)| version)
        .unwrap_or_default()
}

/// `dbo.Gizmo 2` -> `dbo_gizmo_2` (the reference slugify contract; the
/// slug must remain a safe lowercase file-name token).
fn slugify(name: &str) -> Result<String, ToolError> {
    let lowered = name.to_ascii_lowercase();
    let mut slug = String::new();
    let mut underscore = false;
    for byte in lowered.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            slug.push(byte as char);
            underscore = false;
        } else if !underscore && !slug.is_empty() {
            slug.push('_');
            underscore = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        return Err(ToolError::Validation(format!(
            "migration name {name:?} has no usable slug characters"
        )));
    }
    Ok(slug)
}

// ---------------------------------------------------------------------------
// new
// ---------------------------------------------------------------------------

/// Arguments of [`run_new`], as parsed from the `migrate new` command.
#[derive(Debug, Clone)]
pub struct NewArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Migration name (slugified into the file name).
    pub name: String,
    /// Source (before) description dir; requires `from_target`.
    pub from_source: Option<PathBuf>,
    /// Target (after) description dir; requires `from_source`.
    pub from_target: Option<PathBuf>,
    /// Author identity; defaults to the project's `default_author`.
    pub author: Option<String>,
}

/// Author a new schema migration `<UTC timestamp>_<slug>.sql` in the
/// project's migrations directory.
///
/// The author comes from `--author`, else `migrate.toml`'s
/// `default_author`, else the command fails: an audit header is never
/// guessed. With `--from-source/--from-target` the up section embeds the
/// full schema diff from `emit_schema_sql`; the down section stays empty
/// until reviewed by hand (an unprovable automatic down is refused by
/// the runner, never fabricated here).
pub fn run_new(args: NewArgs) -> Result<(), ToolError> {
    let (cfg, _files) = load_project(&args.project)?;
    let author = match args.author.as_deref().map(str::trim) {
        Some(author) if !author.is_empty() => author.to_string(),
        _ => {
            let default = cfg.default_author.trim();
            if default.is_empty() {
                return Err(ToolError::Validation(
                    "no author: pass --author or set default_author in migrate.toml".into(),
                ));
            }
            default.to_string()
        }
    };
    let slug = slugify(&args.name)?;
    let version = utc_version_now();

    let up_sql = match (&args.from_source, &args.from_target) {
        (Some(source), Some(target)) => diff_to_sql(source, target, true)?,
        (None, None) => String::new(),
        _ => {
            return Err(ToolError::Validation(
                "--from-source and --from-target must be given together".into(),
            ));
        }
    };

    let root = args.project.join(&cfg.migrations_dir);
    let path = write_schema_migration(&root, &version, &slug, &author, &up_sql, "")?;
    println!(
        "created {} (version {version}, author {author})",
        path.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// up
// ---------------------------------------------------------------------------

/// Arguments of [`run_up`], as parsed from the `migrate up` command.
#[derive(Debug, Clone)]
pub struct UpArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Keep applying after a failed migration; the exit code still
    /// reports the failures at the end.
    pub continue_on_error: bool,
}

/// Apply every pending migration in version order, each inside its own
/// transaction with its own tracker and history rows. Sidecar-free files
/// run through the schema runner, data bundles through the data runner.
///
/// On failure the run id and failing phase are printed; the detailed
/// error lives in the local `_diagnostics/<run-id>.json` file only.
pub async fn run_up(args: UpArgs) -> Result<(), ToolError> {
    let project = &args.project;
    let (cfg, files) = load_project(project)?;
    let (mut session, _) = session_from_env(None).await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let applied = read_applied(&mut session, &cfg).await?;
    let statuses = compute_status(&files, &applied);

    let mut failures = 0usize;
    let mut applied_any = false;
    for status in &statuses {
        if status.state != MigrationState::Pending {
            continue;
        }
        let Some(bundle) = files.iter().find(|b| file_version(b) == status.version) else {
            continue;
        };
        let result = if bundle.sidecars.is_empty() {
            apply_schema_up_in_project(project, &mut session, bundle, &cfg).await
        } else {
            apply_up_in_project(project, &mut session, bundle, &cfg).await
        };
        match result {
            Ok(report) => {
                applied_any = true;
                println!(
                    "applied {} (run {}, inserted {}, updated {}, soft-deleted {})",
                    report.version,
                    report.run_id,
                    report.counts.inserted,
                    report.counts.updated,
                    report.counts.soft_deleted
                );
            }
            Err(failure) => {
                failures += 1;
                // The console line carries only the run id, phase and
                // category; row values and detailed errors never reach it.
                eprintln!(
                    "migration {} failed at phase {} ({}); diagnostic: {}_diagnostics/{}.json",
                    failure.report.version,
                    failure.report.phase,
                    failure.report.error_category.as_deref().unwrap_or("error"),
                    if project == Path::new(".") {
                        String::new()
                    } else {
                        format!("{}{}", project.display(), std::path::MAIN_SEPARATOR)
                    },
                    failure.report.run_id
                );
                if !args.continue_on_error {
                    return Err(ToolError::Db(format!(
                        "migration {} failed at phase {}; see _diagnostics/{}.json",
                        failure.report.version, failure.report.phase, failure.report.run_id
                    )));
                }
            }
        }
    }

    if !applied_any && failures == 0 {
        println!("nothing to apply");
    }
    if failures > 0 {
        return Err(ToolError::Db(format!("{failures} migration(s) failed")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// rollback / down
// ---------------------------------------------------------------------------

/// Arguments of [`run_down`], as parsed from the `migrate rollback`
/// command (aliased `down`).
#[derive(Debug, Clone)]
pub struct DownArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Number of migrations to roll back (newest first).
    pub steps: u32,
}

/// Roll back the last `steps` applied migrations, newest first. An
/// applied version without a file on disk is refused: its down is not
/// provable. A schema file without a down section is refused by the
/// runner for the same reason.
pub async fn run_down(args: DownArgs) -> Result<(), ToolError> {
    if args.steps == 0 {
        return Err(ToolError::Validation("--steps must be at least 1".into()));
    }
    let (cfg, files) = load_project(&args.project)?;
    let (mut session, _) = session_from_env(None).await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let applied = read_applied(&mut session, &cfg).await?;

    let mut rolled = 0usize;
    for row in applied.iter().rev().take(args.steps as usize) {
        let Some(bundle) = files.iter().find(|b| file_version(b) == row.version) else {
            return Err(ToolError::Validation(format!(
                "applied migration {} ({}) has no file on disk; cannot roll back",
                row.version, row.name
            )));
        };
        let result = if bundle.sidecars.is_empty() {
            apply_schema_down_in_project(&args.project, &mut session, bundle, &cfg).await
        } else {
            apply_down_in_project(&args.project, &mut session, bundle, &cfg).await
        };
        match result {
            Ok(report) => {
                rolled += 1;
                println!(
                    "rolled back {} (run {}, updated {}, soft-deleted {})",
                    report.version,
                    report.run_id,
                    report.counts.updated,
                    report.counts.soft_deleted
                );
            }
            Err(failure) => {
                return Err(ToolError::Db(format!(
                    "rolling back {} failed at phase {}; see _diagnostics/{}.json",
                    failure.report.version, failure.report.phase, failure.report.run_id
                )));
            }
        }
    }
    if rolled == 0 {
        println!("nothing to roll back");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// Arguments of [`run_status`], as parsed from the `migrate status`
/// command.
#[derive(Debug, Clone)]
pub struct StatusArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Exit non-zero when anything is pending, drifted or missing.
    pub exit_code: bool,
    /// Print nothing; only the exit code reflects the state.
    pub quiet: bool,
}

/// List applied/pending/drifted/missing migrations against the live
/// tracker.
///
/// Works without a configured database (the smoke-test contract): with
/// no `DATABASE_CONNECTION` the tracker is treated as empty and every
/// discovered file is listed as pending, with a warning on stderr.
pub async fn run_status(args: StatusArgs) -> Result<(), ToolError> {
    let (cfg, files) = load_project(&args.project)?;
    let applied = if connection_configured() {
        let (mut session, _) = session_from_env(None).await?;
        ensure_tracking_schema(&mut session, &cfg).await?;
        read_applied(&mut session, &cfg).await?
    } else {
        eprintln!(
            "warning: no DATABASE_CONNECTION; listing migration files \
             without tracker state"
        );
        Vec::new()
    };

    let statuses = compute_status(&files, &applied);
    let mut applied_n = 0usize;
    let mut pending = 0usize;
    let mut drifted = 0usize;
    let mut missing = 0usize;
    for status in &statuses {
        let label = match status.state {
            MigrationState::Applied => {
                applied_n += 1;
                "applied"
            }
            MigrationState::Pending => {
                pending += 1;
                "pending"
            }
            MigrationState::Drifted => {
                drifted += 1;
                "drifted"
            }
            MigrationState::Missing => {
                missing += 1;
                "missing"
            }
        };
        if !args.quiet {
            println!(
                "{:<17} {:<32} {}",
                status.version,
                status.name.as_deref().unwrap_or("-"),
                label
            );
        }
    }
    if !args.quiet {
        println!("{applied_n} applied, {pending} pending, {drifted} drifted, {missing} missing");
    }
    if args.exit_code && (pending + drifted + missing) > 0 {
        return Err(ToolError::Validation(format!(
            "migrations are not fully applied: {pending} pending, \
             {drifted} drifted, {missing} missing"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// load
// ---------------------------------------------------------------------------

/// Arguments of [`run_load`], as parsed from the `migrate load` command.
#[derive(Debug, Clone)]
pub struct LoadArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Schema-only SQL script to execute first (e.g. a `diff` output).
    pub schema: Option<PathBuf>,
}

/// RECONSTRUCTION (reference repo absent; flagged for the T4-P5A docs):
/// `migrate load` semantics, reconstructed from the spec ("baselines
/// SCHEMA-only SQL and tracker rows") and the plan ("baselines
/// schema-only SQL and history without treating a data-sidecar migration
/// as applied when its data was never loaded"):
///
/// 1. With `--schema PATH`, the given SQL script is executed first, in
///    `GO` batches inside one transaction, bringing the database schema
///    to the baseline state. A data-bundle migration file is refused
///    here: its row payloads were never loaded.
/// 2. Every SCHEMA-only migration file of the project is then
///    baseline-stamped as applied (tracker row plus append-only history
///    row) WITHOUT executing it again — the schema is assumed present via
///    the script (or a restored backup).
/// 3. Data bundles (`.data` sidecars) are NEVER stamped: their data was
///    never loaded, so they stay pending for `migrate up`.
pub async fn run_load(args: LoadArgs) -> Result<(), ToolError> {
    let (cfg, files) = load_project(&args.project)?;
    let (mut session, _) = session_from_env(None).await?;
    ensure_tracking_schema(&mut session, &cfg).await?;

    if let Some(schema) = &args.schema {
        execute_schema_script(&mut session, schema, &files).await?;
        println!("loaded baseline schema from {}", schema.display());
    }

    let applied = read_applied(&mut session, &cfg).await?;
    let mut stamped = 0usize;
    let mut data_bundles = 0usize;
    for bundle in &files {
        // A data bundle whose data was never loaded must NOT be stamped
        // as applied.
        if !bundle.sidecars.is_empty() {
            data_bundles += 1;
            continue;
        }
        if applied
            .iter()
            .any(|row| row.version == file_version(bundle))
        {
            continue;
        }
        session.begin().await?;
        match stamp_baseline(&mut session, &cfg, bundle).await {
            Ok(()) => {
                session.commit().await?;
                stamped += 1;
            }
            Err(source) => {
                let _ = session.rollback().await;
                return Err(source);
            }
        }
    }

    println!("baselined {stamped} schema migration(s)");
    if data_bundles > 0 {
        println!(
            "{data_bundles} data bundle(s) left pending \
             (their data was never loaded; run `migrate up`)"
        );
    }
    Ok(())
}

/// Execute one schema-only SQL script in `GO` batches inside a single
/// transaction. Refuses a data-bundle migration file (its rows were
/// never loaded) and SQLCMD-only syntax; on any batch failure the
/// transaction is rolled back and nothing is claimed as loaded.
async fn execute_schema_script(
    session: &mut impl DbSession,
    path: &Path,
    files: &[MigrationBundle],
) -> Result<(), ToolError> {
    let text = fs::read_to_string(path)?;
    if let Some(bundle) = files.iter().find(|b| b.sql_path == path)
        && !bundle.sidecars.is_empty()
    {
        return Err(ToolError::Validation(format!(
            "{} is a data-bundle migration; refusing to baseline it as schema-only SQL",
            path.display()
        )));
    }
    split_go_batches(&text)?;
    crate::migration::file::reject_sqlcmd(&text)?;

    session.begin().await?;
    let result = async {
        for batch in split_go_batches(&text)? {
            if !batch.sql.trim().is_empty() {
                session.execute_batch(&batch.sql).await?;
            }
        }
        Ok::<(), ToolError>(())
    }
    .await;
    match result {
        Ok(()) => {
            session.commit().await?;
            Ok(())
        }
        Err(source) => {
            let _ = session.rollback().await;
            Err(source)
        }
    }
}

/// Baseline-stamp one schema-only migration as applied: tracker row plus
/// append-only history row, no SQL executed.
async fn stamp_baseline(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
    bundle: &MigrationBundle,
) -> Result<(), ToolError> {
    record_applied(session, cfg, bundle).await?;
    append_history(
        session,
        cfg,
        &HistoryEvent {
            run_id: new_run_id(),
            version: file_version(bundle),
            direction: "up".to_string(),
            outcome: "succeeded".to_string(),
            author: cfg.default_author.clone(),
            started_at: utc_now_text(),
            finished_at: utc_now_text(),
            checksum_kind: if bundle.checksum == legacy_up_checksum(bundle) {
                "legacy-up"
            } else {
                "bundle-sha256"
            }
            .to_string(),
            checksum: bundle.checksum.clone(),
            inserted: 0,
            updated: 0,
            soft_deleted: 0,
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// history
// ---------------------------------------------------------------------------

/// Arguments of [`run_history`], as parsed from the `migrate history`
/// command.
#[derive(Debug, Clone)]
pub struct HistoryArgs {
    /// Migration project directory.
    pub project: PathBuf,
}

/// List the append-only DB history rows; for failed ones, report whether
/// the local diagnostic file exists (the run id correlates both).
pub async fn run_history(args: HistoryArgs) -> Result<(), ToolError> {
    let (cfg, _files) = load_project(&args.project)?;
    let (mut session, _) = session_from_env(None).await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let rows = read_history(&mut session, &cfg).await?;
    if rows.is_empty() {
        println!("no migration history");
        return Ok(());
    }
    for row in &rows {
        print_history_row(row);
        if row.outcome == "failed" {
            // The run id correlates the DB row with the local trace.
            let diagnostic = args
                .project
                .join(DIAGNOSTICS_DIR)
                .join(format!("{}.json", row.run_id));
            if diagnostic.exists() {
                println!("  diagnostic: {}", diagnostic.display());
            } else {
                println!("  no local diagnostic ({})", diagnostic.display());
            }
        }
    }
    Ok(())
}

fn print_history_row(row: &HistoryRow) {
    println!(
        "{:<25} {:<17} {:<4} {:<10} {:<12} {:<20} ins={} upd={} sd={}",
        row.run_id,
        row.version,
        row.direction,
        row.outcome,
        row.author,
        row.finished_at,
        row.inserted,
        row.updated,
        row.soft_deleted
    );
}

// ---------------------------------------------------------------------------
// datasync
// ---------------------------------------------------------------------------

/// Combined input rows beyond which a table is planned through the
/// bounded-memory streaming planner instead of in-memory staging (also
/// forced for chunked snapshots, whatever their size).
pub const IN_MEMORY_PLAN_MAX_ROWS: u64 = 2_000_000;

/// Arguments of [`run_datasync`], as parsed from the `datasync` command.
#[derive(Debug, Clone)]
pub struct DatasyncArgs {
    /// Source (before) snapshot directory (`manifest.toml` + data files).
    pub source: PathBuf,
    /// Target (after) snapshot directory (`manifest.toml` + data files).
    pub target: PathBuf,
    /// Directory to write the migration bundle(s) into.
    pub output: PathBuf,
    /// Migration project directory (holds `migrate.toml`).
    pub project: PathBuf,
    /// Plan only tables whose qualified or bare name starts with this
    /// prefix.
    pub table_prefix: Option<String>,
    /// Do not plan tables matching these glob / `re:` regex patterns
    /// (see [`crate::table_filter`]).
    pub exclude_tables: Vec<String>,
    /// Number of parallel worker threads used to plan and write the
    /// per-table bundles (clamped to the table count; 1 = sequential).
    pub jobs: usize,
}

/// Plan the keyed data change between two validated snapshots and write
/// it as tool-managed migration bundle(s) (SQL + `.data/` sidecars).
///
/// INTENTIONAL DIFFERENCE from the Python tool (collected for the docs
/// task T4-P5A): the Python `datasync` emitted a single upsert-only
/// `MERGE` script; this implementation plans the keyed change and writes
/// an auditable format-2 bundle — staged
/// UPDATE, INSERT and soft-delete UPDATE executed by the runner with
/// bound parameters. No `MERGE` statement appears anywhere. Missing
/// `[[data_tables]]` keys config or a missing target description fails
/// closed.
pub fn run_datasync(args: DatasyncArgs) -> Result<(), ToolError> {
    let (cfg, _files) = load_project(&args.project)?;
    let author = cfg.default_author.trim().to_string();
    if author.is_empty() {
        return Err(ToolError::Validation(
            "datasync requires an author: set default_author in migrate.toml".into(),
        ));
    }
    let exclude = TableFilter::new(&args.exclude_tables)?;
    let before = validate_snapshot(&args.source)?;
    let after = validate_snapshot(&args.target)?;

    let selected: Vec<&TableSnapshot> = after
        .tables
        .iter()
        .filter(|entry| prefix_matches(&entry.table, args.table_prefix.as_deref()))
        .filter(|entry| !exclude.is_excluded_qualified(&entry.table))
        .collect();
    if selected.is_empty() {
        return Err(ToolError::Validation(format!(
            "target snapshot {} lists no table matching the selection",
            args.target.display()
        )));
    }

    // Validate every table and stamp its version BEFORE any worker
    // starts: the version is fixed by the list position (`base +
    // index`) exactly as in a sequential run, so file names and
    // versions never depend on thread timing, and a missing keys
    // config fails before any file is written.
    let base = unix_secs_now();
    let ui = crate::progress::session(
        "Data sync",
        &format!("{} -> {}", args.source.display(), args.target.display()),
    );
    let stage = ui.progress().stage("Planning data changes", "rows");
    let jobs: Vec<DatasyncJob> = selected
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            // Keys config comes from the validated project config,
            // never from the snapshot files.
            let policy = cfg
                .data_tables
                .iter()
                .find(|p| p.table == entry.table)
                .ok_or_else(|| {
                    ToolError::Validation(format!(
                        "table {}: no [[data_tables]] keys config in migrate.toml",
                        entry.table
                    ))
                })?;
            let before_entry = before.tables.iter().find(|t| t.table == entry.table);
            // Rows to read: both snapshots of the table.
            let rows = entry.row_count + before_entry.map_or(0, |b| b.row_count);
            // Memory strategy: complete Parquet inputs too large to stage
            // (or already chunked) go through the streaming planner.
            let complete_parquet = |e: &TableSnapshot| {
                matches!(
                    (e.mode, e.format),
                    (
                        crate::data::SnapshotMode::Complete,
                        crate::data::SnapshotFormat::Parquet
                    )
                )
            };
            let streamable = complete_parquet(entry) && before_entry.map_or(true, complete_parquet);
            let stream = streamable
                && (rows > IN_MEMORY_PLAN_MAX_ROWS
                    || entry.is_chunked()
                    || before_entry.is_some_and(|b| b.is_chunked()));
            Ok(DatasyncJob {
                entry,
                policy,
                before_entry,
                version: utc_version_from_unix(base + index as u64),
                bar: stage.task(&entry.table, Some(rows)),
                stream,
            })
        })
        .collect::<Result<Vec<_>, ToolError>>()?;

    // Scoped worker pool over a shared work index: each worker plans
    // and writes one table at a time, holding only that table's plan,
    // and records the small per-table outcome at its list position.
    // `thread::scope` joins every worker before this function
    // continues, so `run_datasync` stays synchronous.
    let outcomes: Vec<Mutex<Option<Result<DatasyncOutcome, ToolError>>>> =
        jobs.iter().map(|_| Mutex::new(None)).collect();
    let next_index = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let worker_count = args.jobs.min(jobs.len()).max(1);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    // Stop claiming new tables once any table has failed;
                    // tables already in flight still finish so their
                    // bundles can be rolled back below.
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let result = plan_and_write_job(&args, &author, &cfg.engine, job);
                    let mut slot = outcomes[index]
                        .lock()
                        .expect("datasync outcome slot poisoned");
                    if result.is_err() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    *slot = Some(result);
                }
            });
        }
    });

    // First error in table order, plus every bundle this run wrote.
    let mut first_error: Option<ToolError> = None;
    let mut written: Vec<DatasyncOutcome> = Vec::new();
    for slot in &outcomes {
        match slot.lock().expect("datasync outcome slot poisoned").take() {
            Some(Ok(outcome)) => written.push(outcome),
            Some(Err(error)) => first_error = first_error.or(Some(error)),
            None => {
                // Never dispatched because an earlier table failed.
            }
        }
    }

    if let Some(error) = first_error {
        // All-or-nothing: remove every bundle (SQL file plus its
        // same-name `.data/` sidecar dir) written by THIS run.
        for outcome in &written {
            let _ = fs::remove_file(&outcome.sql_path);
            let _ = fs::remove_dir_all(outcome.sql_path.with_extension("data"));
        }
        stage.fail();
        return Err(error);
    }
    stage.set_detail(&format!("{} bundle(s) written", written.len()));
    stage.finish();
    ui.finish();

    // Table-ordered summary, identical to a sequential run.
    for outcome in &written {
        println!(
            "wrote {} ({} insert(s), {} update(s), {} soft-delete(s))",
            outcome.sql_path.display(),
            outcome.inserts,
            outcome.updates,
            outcome.soft_deletes
        );
    }
    Ok(())
}

/// One selected table with its pre-resolved keys policy and its
/// pre-assigned version stamp (from the table's list position).
struct DatasyncJob<'a> {
    entry: &'a TableSnapshot,
    policy: &'a TablePolicy,
    before_entry: Option<&'a TableSnapshot>,
    version: String,
    bar: crate::progress::Task,
    /// Plan through the bounded-memory streaming writer (large or chunked
    /// complete-Parquet inputs) instead of in-memory staging.
    stream: bool,
}

/// The on-disk result of one finished table. Only this small summary
/// is kept per table, never the full plan.
struct DatasyncOutcome {
    sql_path: PathBuf,
    inserts: usize,
    updates: usize,
    soft_deletes: usize,
}

/// Plan one table and write its bundle. Runs on a worker thread; every
/// input is an immutable borrow owned by `run_datasync`, which
/// `thread::scope` guarantees outlives the worker.
fn plan_and_write_job(
    args: &DatasyncArgs,
    author: &str,
    engine: &Engine,
    job: &DatasyncJob,
) -> Result<DatasyncOutcome, ToolError> {
    job.bar.start();
    let meta = MigrationMeta {
        version: job.version.clone(),
        author: author.to_string(),
        engine: engine.clone(),
        kind: MigrationKind::Data,
        // The bundle's down restores before images and soft-deletes
        // inserted keys: a reviewed logical rollback.
        rollback: RollbackKind::Logical,
    };
    let (bundle, inserts, updates, soft_deletes) = if job.stream {
        let streamed = write_bundle_streaming(
            job.before_entry.map(|entry| (args.source.as_path(), entry)),
            (args.target.as_path(), job.entry),
            job.policy,
            &args.output,
            &meta,
            &|n| job.bar.inc(n),
        );
        match streamed {
            Ok((bundle, counts)) => (
                bundle,
                counts.inserts as usize,
                counts.updates as usize,
                counts.soft_deletes as usize,
            ),
            Err(e) => {
                job.bar.fail(&e.to_string());
                return Err(e);
            }
        }
    } else {
        let planned = plan_data_change_with_progress(
            job.before_entry.map(|entry| (args.source.as_path(), entry)),
            (args.target.as_path(), job.entry),
            job.policy,
            &|n| job.bar.inc(n),
        );
        let plan = match planned {
            Ok(plan) => plan,
            Err(e) => {
                job.bar.fail(&e.to_string());
                return Err(e);
            }
        };
        let counts = (
            plan.insert_count(),
            plan.update_count(),
            plan.soft_deleted_count(),
        );
        let bundle = match write_bundle(&plan, &args.output, &meta) {
            Ok(bundle) => bundle,
            Err(e) => {
                job.bar.fail(&e.to_string());
                return Err(e);
            }
        };
        (bundle, counts.0, counts.1, counts.2)
    };
    job.bar.finish();
    Ok(DatasyncOutcome {
        sql_path: bundle.sql_path,
        inserts,
        updates,
        soft_deletes,
    })
}

/// A table matches the optional prefix on its qualified or bare name
/// (the same contract as `backup --table-prefix`).
fn prefix_matches(table: &str, prefix: Option<&str>) -> bool {
    match prefix {
        None => true,
        Some(prefix) => {
            table.starts_with(prefix)
                || table
                    .split_once('.')
                    .is_some_and(|(_, name)| name.starts_with(prefix))
        }
    }
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// convert-csv
// ---------------------------------------------------------------------------

/// Arguments of [`run_convert_csv`], as parsed from the `convert-csv`
/// command.
#[derive(Debug, Clone)]
pub struct ConvertCsvArgs {
    /// Legacy complete CSV snapshot file.
    pub source_csv: PathBuf,
    /// TOML description file of the table.
    pub table: PathBuf,
    /// Snapshot directory to write the Parquet and manifest into.
    pub dest: PathBuf,
    /// Confirm the source CSV is a complete snapshot; without it nothing
    /// is written.
    pub confirm_complete: bool,
}

/// Explicit, confirmed conversion of one legacy complete CSV snapshot
/// into validated complete Parquet with a provenance manifest entry
/// (the `__NULL__`/base64 legacy encoding is decoded per the documented
/// rules; completeness is never inferred from the file name).
pub fn run_convert_csv(args: ConvertCsvArgs) -> Result<(), ToolError> {
    let text = fs::read_to_string(&args.table).map_err(|e| {
        ToolError::Validation(format!(
            "cannot read table description {}: {e}",
            args.table.display()
        ))
    })?;
    let table: TableDescription = toml::from_str(&text)
        .map_err(|e| ToolError::Toml(format!("{}: {e}", args.table.display())))?;
    let entry = convert_legacy_csv(&args.source_csv, &table, &args.dest, args.confirm_complete)?;
    println!(
        "converted {} -> {} ({} rows, complete parquet, provenance recorded)",
        args.source_csv.display(),
        args.dest.join(&entry.path).display(),
        entry.row_count
    );
    Ok(())
}
