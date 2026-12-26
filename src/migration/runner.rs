//! Transactional apply (up) of a data-migration bundle.
//!
//! One session transaction holds every write: an exclusive `sp_getapplock`
//! serializes concurrent runners, sidecar rows are staged into session
//! temp tables with bound parameters in bounded chunks (a whole Parquet
//! file is never loaded into memory), the bundle's reviewed UPDATE /
//! INSERT / soft-delete UPDATE statements run in order, then the
//! applied-state row and one append-only success history row are written
//! and everything commits. Any failure at any phase rolls the transaction
//! back, restores `IDENTITY_INSERT` to OFF so the session stays usable,
//! and returns a [`MigrationFailure`] that keeps the run id and the
//! failing phase.
//!
//! Preflight verifies the bundle digests, the configured engine (SQL
//! Server 2017, compatibility level 140), that the target table/columns
//! exist and that every affected key still equals the bundle's
//! before-image — all before any write. A rerun of an applied version is
//! refused before any DML. Once the transaction and the application lock
//! are held, the applied-state and before-image checks are repeated under
//! `WITH (UPDLOCK, HOLDLOCK)`: a runner that waited for the lock cannot
//! apply a version another runner just applied, nor overwrite rows another
//! writer changed — a refusal there still precedes every DML.
//!
//! No hard DELETE is ever issued, and error text never carries row values
//! or credentials: table/column names and counts only.

use std::fs;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use arrow::array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray,
};
use arrow::datatypes::DataType;
use arrow::record_batch::RecordBatch;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use sha2::{Digest, Sha256};

use crate::data::bundle::{BundleManifest, BundleRole};
use crate::data::plan::TablePolicy;
use crate::db::{DbSession, DbValue, values_tuple};
use crate::description::Engine;
use crate::error::ToolError;
use crate::migration::MigrationBundle;
use crate::migration::config::MigrationConfig;
use crate::migration::diagnostics;
use crate::migration::file::{
    bundle_checksum, hex_digest, parse_migration_filename, reject_sqlcmd, validate_relative,
};
use crate::migration::history::{HistoryEvent, append_history, failure_history_event};
use crate::migration::plan::PlanDirection;
use crate::migration::repository::legacy_up_checksum;
use crate::migration::tracker::record_applied;
use crate::sql::split_go_batches;

/// Upper bound of rows buffered while streaming one sidecar file.
pub(crate) const READ_BATCH_ROWS: usize = 5000;
/// Upper bound of bound parameters per staging INSERT (SQL Server caps a
/// single request at 2100 parameters).
const PARAM_BUDGET: usize = 2000;
/// Application-lock resource shared by all apply runners.
const APPLOCK_RESOURCE: &str = "tsql-util:migrate:apply";

/// Row-lock hint a verification read appends to its table reference.
/// [`RowLock::None`] is the plain preflight read; [`RowLock::UntilCommit`]
/// is the re-check inside the transaction and the application lock, so a
/// row verified there cannot change again before the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowLock {
    /// Plain read, no lock hint.
    None,
    /// `WITH (UPDLOCK, HOLDLOCK)`: the rows read stay locked until the
    /// owning transaction ends.
    UntilCommit,
}

impl RowLock {
    /// Table-reference hint text (empty for [`RowLock::None`]).
    fn table_hint(self) -> &'static str {
        match self {
            RowLock::None => "",
            RowLock::UntilCommit => " WITH (UPDLOCK, HOLDLOCK)",
        }
    }
}

/// Row effects of one apply attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Rows inserted by the bundle's INSERT statement.
    pub inserted: i64,
    /// Rows updated by the bundle's upsert UPDATE statement.
    pub updated: i64,
    /// Rows soft-deleted by the bundle's removed-keys UPDATE statement.
    pub soft_deleted: i64,
}

/// Summary of one apply attempt, success or failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptReport {
    /// Unique id of this attempt.
    pub run_id: String,
    /// Migration version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// `up` for this runner.
    pub direction: String,
    /// Attempt start time, UTC text form.
    pub started_at: String,
    /// Attempt finish time, UTC text form.
    pub finished_at: String,
    /// Phase the attempt reached: the last phase on success, the phase
    /// that failed otherwise.
    pub phase: String,
    /// Rows inserted/updated/soft-deleted so far.
    pub counts: Counts,
    /// Short category of the failing error, `None` on success.
    pub error_category: Option<String>,
}

/// A failed apply attempt: the failing phase and underlying error, with
/// the full report (run id, version, counts) preserved.
#[derive(Debug)]
pub struct MigrationFailure {
    /// Report of the failed attempt; `phase` names the failing phase.
    pub report: AttemptReport,
    /// The error that failed the attempt.
    pub source: ToolError,
}

/// Mutable state of one running attempt.
struct RunContext {
    run_id: String,
    version: String,
    started_at: String,
    table: String,
    counts: Counts,
    identity_insert_on: bool,
    in_transaction: bool,
}

/// Apply one migration bundle (up direction) inside a single transaction
/// under an exclusive application lock.
///
/// On success returns the report with `phase = "commit"`. On any failure
/// everything is rolled back and the returned [`MigrationFailure`] keeps
/// the run id and the failing phase; the session is left usable
/// (`IDENTITY_INSERT` back to OFF, transaction rolled back).
pub async fn apply_up(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_up_checked(session, bundle, cfg, None).await
}

async fn apply_up_checked(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let (secs, nanos) = unix_now();
    let mut ctx = RunContext {
        run_id: format_run_id(secs, nanos),
        version: String::new(),
        started_at: format_timestamp(secs),
        table: String::new(),
        counts: Counts::default(),
        identity_insert_on: false,
        in_transaction: false,
    };

    // The report always carries the version, even on the earliest failure.
    match bundle_version(bundle) {
        Ok(version) => ctx.version = version,
        Err(source) => return Err(failed(session, ctx, "preflight", source).await),
    }

    match run_apply(session, bundle, cfg, &mut ctx, expected).await {
        Ok(()) => Ok(AttemptReport {
            run_id: ctx.run_id,
            version: ctx.version,
            direction: "up".to_string(),
            started_at: ctx.started_at,
            finished_at: format_timestamp(unix_now().0),
            phase: "commit".to_string(),
            counts: ctx.counts,
            error_category: None,
        }),
        Err((phase, source)) => Err(failed(session, ctx, &phase, source).await),
    }
}

/// Apply one migration bundle (up) as a tool-managed run of the project
/// at `project`.
///
/// Identical to [`apply_up`], plus the failure trace required by the
/// diagnostics contract: when the attempt fails, the rollback has
/// already happened when the failure is returned, and this wrapper then
/// writes the redacted local diagnostic to
/// `{project}/_diagnostics/<run-id>.json` (printed to stderr instead if
/// the file write fails) and attempts a concise `failed` history row in
/// a NEW transaction. A failed history attempt is ignored — the local
/// file is the record — and no history success is claimed. Detailed
/// errors never reach the database.
pub async fn apply_up_in_project(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_up_in_project_checked(project, session, bundle, cfg, None).await
}

/// [`apply_up_in_project`] with the in-lock `expected_next` guard of a
/// confirmed range run (T7-P3C): once the application lock is held, the
/// attempt refuses at `preflight` — rolled back, no DML — when any
/// version newer than the planned step is already applied.
pub(crate) async fn apply_up_in_project_expected(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: &ExpectedNext,
) -> Result<AttemptReport, MigrationFailure> {
    apply_up_in_project_checked(project, session, bundle, cfg, Some(expected)).await
}

async fn apply_up_in_project_checked(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let failure = match apply_up_checked(session, bundle, cfg, expected).await {
        Ok(report) => return Ok(report),
        Err(failure) => failure,
    };
    let event = failure_history_event(bundle, cfg, &failure.report);
    diagnostics::record_failure(
        project,
        session,
        cfg,
        &event,
        &failure.report,
        &failure.source.to_string(),
    )
    .await;
    Err(failure)
}

/// Run every phase; on error, report the failing phase.
async fn run_apply(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &mut RunContext,
    expected: Option<&ExpectedNext>,
) -> Result<(), (String, ToolError)> {
    // ---- preflight (no writes) ----
    let pre = preflight(session, bundle, cfg, &ctx.version)
        .await
        .map_err(|source| ("preflight".to_string(), source))?;
    ctx.table = pre.table.clone();

    // ---- lock: one transaction, one exclusive application lock ----
    session
        .begin()
        .await
        .map_err(|source| ("lock".to_string(), source))?;
    ctx.in_transaction = true;
    acquire_applock(session)
        .await
        .map_err(|source| ("lock".to_string(), source))?;

    // ---- in-lock expected-next guard (T7-P3C): a confirmed range run
    //      refuses when any version newer than its step is already
    //      applied — another runner moved the target while this one
    //      waited for the lock. Preflight refusal, no DML. ----
    if let Some(expected) = expected {
        ensure_expected_next(session, cfg, expected)
            .await
            .map_err(|source| ("preflight".to_string(), source))?;
    }

    // ---- in-lock re-checks (no writes yet): another runner may have
    //      applied this version or changed the target rows while this
    //      one waited for the lock. The re-checked rows are held until
    //      commit; a refusal here reports preflight and rolls back with
    //      no DML run. ----
    ensure_not_applied(session, cfg, &ctx.version, RowLock::UntilCommit)
        .await
        .map_err(|source| ("preflight".to_string(), source))?;
    verify_rows_match(
        session,
        &pre.table,
        &pre.keys,
        &pre.before_paths,
        &pre.before_columns,
        RowLock::UntilCommit,
    )
    .await
    .map_err(|source| ("preflight".to_string(), source))?;

    // ---- stage: bound rows in bounded chunks into session temp tables ----
    let staged = stage_bundle(session, bundle, &pre)
        .await
        .map_err(|source| ("stage".to_string(), source))?;

    // ---- update ----
    if let Some(statement) = &staged.update_stmt {
        ctx.counts.updated = session
            .execute(statement, &[])
            .await
            .map_err(|source| ("update".to_string(), source))? as i64;
    }

    // ---- insert (IDENTITY_INSERT only around the insert, when needed) ----
    if let Some(statement) = &staged.insert_stmt {
        if pre.identity_needed {
            session
                .execute_batch(&format!("SET IDENTITY_INSERT {} ON", pre.table))
                .await
                .map_err(|source| ("insert".to_string(), source))?;
            ctx.identity_insert_on = true;
        }
        ctx.counts.inserted = session
            .execute(statement, &[])
            .await
            .map_err(|source| ("insert".to_string(), source))? as i64;
        if pre.identity_needed {
            session
                .execute_batch(&format!("SET IDENTITY_INSERT {} OFF", pre.table))
                .await
                .map_err(|source| ("insert".to_string(), source))?;
            ctx.identity_insert_on = false;
        }
    }

    // ---- soft_delete: only the staged removed keys ----
    if let Some(statement) = &staged.soft_delete_stmt {
        ctx.counts.soft_deleted = session
            .execute(statement, &[])
            .await
            .map_err(|source| ("soft_delete".to_string(), source))?
            as i64;
    }

    // ---- tracker: the applied-state row ----
    record_applied(session, cfg, bundle)
        .await
        .map_err(|source| ("tracker".to_string(), source))?;

    // ---- history: one append-only success row ----
    append_history(session, cfg, &success_history_event(bundle, cfg, ctx))
        .await
        .map_err(|source| ("history".to_string(), source))?;

    // ---- commit ----
    session
        .commit()
        .await
        .map_err(|source| ("commit".to_string(), source))?;
    ctx.in_transaction = false;
    Ok(())
}

/// Best-effort session hygiene, then the failure report.
async fn failed(
    session: &mut impl DbSession,
    mut ctx: RunContext,
    phase: &str,
    source: ToolError,
) -> MigrationFailure {
    // IDENTITY_INSERT is a session-level switch that survives rollback;
    // restore OFF so the session remains usable.
    if ctx.identity_insert_on {
        let _ = session
            .execute_batch(&format!("SET IDENTITY_INSERT {} OFF", ctx.table))
            .await;
        ctx.identity_insert_on = false;
    }
    if ctx.in_transaction {
        let _ = session.rollback().await;
        ctx.in_transaction = false;
    }
    MigrationFailure {
        report: AttemptReport {
            run_id: ctx.run_id,
            version: ctx.version,
            direction: "up".to_string(),
            started_at: ctx.started_at,
            finished_at: format_timestamp(unix_now().0),
            phase: phase.to_string(),
            counts: ctx.counts,
            error_category: Some(error_category(&source)),
        },
        source,
    }
}

// ---------------------------------------------------------------------------
// Preflight
// ---------------------------------------------------------------------------

/// Everything the later phases need from a passed preflight.
struct Preflight {
    /// Configured key columns of the target table.
    keys: Vec<String>,
    table: String,
    manifest: BundleManifest,
    data_dir: PathBuf,
    identity_needed: bool,
    /// Before-image sidecar part files, in manifest order.
    before_paths: Vec<PathBuf>,
    /// Before-image sidecar columns.
    before_columns: Vec<String>,
}

/// Verify (with no DB writes) that this bundle can be applied right now:
/// digests, engine, applied-state, live table/columns and before-image
/// equality.
async fn preflight(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    version: &str,
) -> Result<Preflight, ToolError> {
    // 1. Bundle digests: every sidecar file and the full bundle checksum.
    let data_dir = bundle
        .sidecars
        .first()
        .and_then(|sidecar| sidecar.parent())
        .map(Path::to_path_buf)
        .ok_or_else(|| ToolError::Validation("migration has no .data sidecar bundle".into()))?;
    let manifest = read_manifest(&data_dir)?;
    verify_bundle(bundle, &data_dir, &manifest)?;

    // 2. Engine: SQL Server 2017 (compatibility level 140) only; the live
    //    compatibility level is enforced by the session itself.
    match cfg.engine {
        Engine::SqlServer {
            compatibility_level: 140,
        } => {}
        Engine::SqlServer {
            compatibility_level,
        } => {
            return Err(ToolError::EngineMismatch(format!(
                "config engine compatibility level {compatibility_level} is not the live target 140"
            )));
        }
    }

    // 3. Table policy: keys come from the validated project config, never
    //    from the bundle files.
    let table = manifest.table.clone();
    validate_name("table", &table)?;
    let policy: &TablePolicy = cfg
        .data_tables
        .iter()
        .find(|p| p.table == table)
        .ok_or_else(|| ToolError::Validation(format!("no data-table policy for {table}")))?;
    for key in &policy.key_columns {
        validate_name("key column", key)?;
    }

    // 4. Rerun of an applied version is refused before any DML.
    ensure_not_applied(session, cfg, version, RowLock::None).await?;

    // 5. Live table and columns exist; detect identity columns so INSERT
    //    can be wrapped in IDENTITY_INSERT when it needs to be.
    let upsert_columns = sidecar_columns(&data_dir, &manifest, BundleRole::Upserts)?;
    let before_columns = sidecar_columns(&data_dir, &manifest, BundleRole::Before)?;
    let removed_columns = sidecar_columns(&data_dir, &manifest, BundleRole::RemovedKeys)?;
    let live = session
        .query(
            "SELECT name, is_identity FROM sys.columns WHERE object_id = OBJECT_ID(@P1)",
            &[DbValue::Text(table.clone())],
        )
        .await?;
    if live.is_empty() {
        return Err(ToolError::Validation(format!(
            "target table {table} does not exist"
        )));
    }
    let mut live_columns: Vec<String> = Vec::new();
    let mut identity_columns: Vec<String> = Vec::new();
    for row in &live {
        match (row.values.first(), row.values.get(1)) {
            (Some(DbValue::Text(name)), Some(DbValue::Bool(true)) | Some(DbValue::I64(1))) => {
                identity_columns.push(name.clone());
                live_columns.push(name.clone());
            }
            (Some(DbValue::Text(name)), _) => live_columns.push(name.clone()),
            _ => {}
        }
    }
    // Upserts and before images always place their column demands on the
    // live table. A removed-keys sidecar does so only when it holds rows:
    // the bundle writer publishes an empty one with a synthetic `_row`
    // stub column so the declared sidecar file exists, no real table
    // carries that column, and an empty sidecar stages nothing.
    let removed_keys_hold_rows = manifest.role_row_count(BundleRole::RemovedKeys) > 0;
    for column in upsert_columns.iter().chain(&before_columns) {
        validate_name("column", column)?;
        if !live_columns.contains(column) {
            return Err(ToolError::Validation(format!(
                "table {table} has no column {column}"
            )));
        }
    }
    for column in &removed_columns {
        validate_name("column", column)?;
        if removed_keys_hold_rows && !live_columns.contains(column) {
            return Err(ToolError::Validation(format!(
                "table {table} has no column {column}"
            )));
        }
    }
    let identity_needed = upsert_columns.iter().any(|c| identity_columns.contains(c));

    // 6. Before-image equality: every affected key must still look exactly
    //    like the bundle's before snapshot (drift fails preflight, and
    //    nothing is written).
    let before_paths = sidecar_paths(&data_dir, &manifest, BundleRole::Before)?;
    verify_rows_match(
        session,
        &table,
        &policy.key_columns,
        &before_paths,
        &before_columns,
        RowLock::None,
    )
    .await?;

    Ok(Preflight {
        keys: policy.key_columns.clone(),
        table,
        manifest,
        data_dir,
        identity_needed,
        before_paths,
        before_columns,
    })
}

/// Stream one sidecar stream (every part file, in manifest order) in
/// bounded batches and require each affected key to still live-match its
/// snapshot image — the before image on the up path, the upsert image on
/// the down path. `lock` adds `WITH (UPDLOCK, HOLDLOCK)` for the re-check
/// under the application lock, so a verified row cannot change again
/// before the commit. Never reports row values, only table and column
/// names.
pub(crate) async fn verify_rows_match(
    session: &mut impl DbSession,
    table: &str,
    keys: &[String],
    paths: &[PathBuf],
    columns: &[String],
    lock: RowLock,
) -> Result<(), ToolError> {
    if keys.is_empty() || columns.is_empty() {
        return Ok(());
    }
    let mut key_indexes = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(index) = columns.iter().position(|c| c == key) else {
            return Err(ToolError::Validation(format!(
                "table {table}: before-image sidecar has no key column {key}"
            )));
        };
        key_indexes.push(index);
    }
    let predicate = keys
        .iter()
        .enumerate()
        .map(|(i, key)| format!("{key} = @P{}", i + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let select_list = columns.join(", ");

    for path in paths {
        let mut reader = open_reader(path, READ_BATCH_ROWS)?;
        for batch in reader.by_ref() {
            let batch: RecordBatch = batch.map_err(|e| {
                ToolError::Validation(format!("before-image sidecar read failed: {e}"))
            })?;
            for row in 0..batch.num_rows() {
                let mut params = Vec::with_capacity(keys.len());
                for &index in &key_indexes {
                    params.push(cell_value(batch.column(index), row)?);
                }
                let live = session
                    .query(
                        &format!(
                            "SELECT {select_list} FROM {table}{hint} WHERE {predicate}",
                            hint = lock.table_hint()
                        ),
                        &params,
                    )
                    .await?;
                let Some(live_row) = live.first() else {
                    return Err(ToolError::Validation(format!(
                        "table {table}: a snapshot before-image key is no longer present live"
                    )));
                };
                for (index, column) in columns.iter().enumerate() {
                    let staged = cell_value(batch.column(index), row)?;
                    let Some(actual) = live_row.values.get(index) else {
                        return Err(ToolError::Validation(format!(
                            "table {table}: live row does not carry column {column}"
                        )));
                    };
                    if !values_equal(actual, &staged) {
                        return Err(ToolError::Validation(format!(
                            "table {table}: column {column} no longer equals the snapshot before-image"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Applied-state check of the up paths: a version already recorded in the
/// tracker is refused. [`RowLock::None`] serves the preflight read;
/// [`RowLock::UntilCommit`] serves the re-check inside the transaction
/// and the application lock, where a racing apply's committed row must
/// still be visible.
pub(crate) async fn ensure_not_applied(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
    version: &str,
    lock: RowLock,
) -> Result<(), ToolError> {
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    validate_name("tracking table", &tracking)?;
    let applied = session
        .query(
            &format!(
                "SELECT 1 FROM {tracking}{hint} WHERE version = @P1",
                hint = lock.table_hint()
            ),
            &[DbValue::Text(version.to_string())],
        )
        .await?;
    if !applied.is_empty() {
        return Err(ToolError::Validation(format!(
            "migration {version} is already applied; rerun refused"
        )));
    }
    Ok(())
}

/// Applied-state check of the down paths: the version must still be
/// recorded in the tracker when the runner acts on it, with the same
/// lock-hint contract as [`ensure_not_applied`].
pub(crate) async fn ensure_applied(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
    version: &str,
    lock: RowLock,
) -> Result<(), ToolError> {
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    validate_name("tracking table", &tracking)?;
    let applied = session
        .query(
            &format!(
                "SELECT 1 FROM {tracking}{hint} WHERE version = @P1",
                hint = lock.table_hint()
            ),
            &[DbValue::Text(version.to_string())],
        )
        .await?;
    if applied.is_empty() {
        return Err(ToolError::Validation(format!(
            "migration {version} is not applied; down refused"
        )));
    }
    Ok(())
}

/// The next step a confirmed range run (T7-P3C) expects to execute,
/// checked inside the application lock so a runner that changed the
/// tracker while this one waited is refused before any DML.
#[derive(Debug, Clone)]
pub(crate) struct ExpectedNext {
    /// Direction of the confirmed plan the step belongs to.
    pub direction: PlanDirection,
    /// Version of the step about to run.
    pub version: String,
}

/// In-lock guard of a confirmed range run: `up` refuses when any
/// version greater than the expected step is already applied (the
/// plan's order was overtaken); `down` refuses unless the expected
/// step is the greatest applied version (a newer version would be
/// skipped by the revert). A refusal reports `preflight`, rolls back
/// and runs no DML. Re-read with `UPDLOCK, HOLDLOCK` so the checked
/// rows cannot change again before the commit.
pub(crate) async fn ensure_expected_next(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
    expected: &ExpectedNext,
) -> Result<(), ToolError> {
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    validate_name("tracking table", &tracking)?;
    let ahead = session
        .query(
            &format!(
                "SELECT 1 FROM {tracking}{hint} WHERE version > @P1",
                hint = RowLock::UntilCommit.table_hint()
            ),
            &[DbValue::Text(expected.version.clone())],
        )
        .await?;
    if !ahead.is_empty() {
        let message = match expected.direction {
            PlanDirection::Up => format!(
                "migration {} is no longer the next pending version; \
                 a newer version is already applied",
                expected.version
            ),
            PlanDirection::Down => format!(
                "migration {} is no longer the newest applied version; \
                 a newer version is applied",
                expected.version
            ),
        };
        return Err(ToolError::Validation(message));
    }
    Ok(())
}

/// Read and parse the bundle manifest next to the sidecar files.
pub(crate) fn read_manifest(data_dir: &Path) -> Result<BundleManifest, ToolError> {
    let bytes = fs::read(data_dir.join("manifest.toml"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| ToolError::Validation(format!("bundle manifest is not UTF-8: {e}")))?;
    let manifest: BundleManifest = toml::from_str(text)
        .map_err(|e| ToolError::Validation(format!("bundle manifest parse failed: {e}")))?;
    manifest.validate_version()?;
    Ok(manifest)
}

/// Re-verify every sidecar digest and the full bundle checksum from disk,
/// so a bundle edited after `read_migration` fails before any write.
pub(crate) fn verify_bundle(
    bundle: &MigrationBundle,
    data_dir: &Path,
    manifest: &BundleManifest,
) -> Result<(), ToolError> {
    let manifest_bytes = fs::read(data_dir.join("manifest.toml"))?;
    let mut digests = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        validate_relative(&entry.path)?;
        let actual = sha256_file(&data_dir.join(&entry.path))?;
        if actual != entry.sha256 {
            return Err(ToolError::Validation(format!(
                "sidecar digest mismatch for {}",
                entry.path
            )));
        }
        digests.push(entry.sha256.clone());
    }
    let sql_text = fs::read_to_string(&bundle.sql_path)?;
    if bundle_checksum(&sql_text, &manifest_bytes, &digests) != bundle.checksum {
        return Err(ToolError::Validation(
            "bundle checksum no longer matches its files".into(),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lock, staging and DML phases
// ---------------------------------------------------------------------------

/// Take the exclusive, transaction-owned application lock so two runners
/// cannot apply at once. `sp_getapplock` through a plain batch returns no
/// result set, so the return code is assigned to a variable and selected
/// through the normal query path.
pub async fn acquire_applock(session: &mut impl DbSession) -> Result<(), ToolError> {
    let sql = format!(
        "DECLARE @r int; EXEC @r = sys.sp_getapplock @Resource = N'{APPLOCK_RESOURCE}', \
         @LockMode = 'Exclusive', @LockOwner = 'Transaction', @LockTimeout = 0; \
         SELECT @r AS result;"
    );
    let rows = session.query(&sql, &[]).await?;
    let code = rows
        .first()
        .and_then(|row| row.values.first().cloned())
        .ok_or_else(|| ToolError::Db("sp_getapplock returned no result code".into()))?;
    let granted = match code {
        DbValue::I64(code) => code >= 0,
        other => {
            return Err(ToolError::Db(format!(
                "unexpected sp_getapplock result {other:?}"
            )));
        }
    };
    if !granted {
        return Err(ToolError::Db(
            "another migration apply holds the application lock".into(),
        ));
    }
    Ok(())
}

/// The bundle's reviewed DML statements, ready to execute after staging.
struct Staged {
    update_stmt: Option<String>,
    insert_stmt: Option<String>,
    soft_delete_stmt: Option<String>,
}

/// Execute the bundle's staging-table DDL, then stage the upsert and
/// removed-key sidecars with bound parameters in bounded chunks. The
/// statement set is exactly what the bundle writer generated; anything
/// else fails closed.
async fn stage_bundle(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    pre: &Preflight,
) -> Result<Staged, ToolError> {
    let mut staged = Staged {
        update_stmt: None,
        insert_stmt: None,
        soft_delete_stmt: None,
    };
    let mut stage_upserts = false;
    let mut stage_removed = false;

    for statement in split_statements(&bundle.up_sql) {
        if statement.starts_with("CREATE TABLE #stage_upserts") {
            session.execute_batch(&statement).await?;
            stage_upserts = true;
        } else if statement.starts_with("CREATE TABLE #stage_removed_keys") {
            session.execute_batch(&statement).await?;
            stage_removed = true;
        } else if statement.starts_with("CREATE TABLE #stage_before") {
            session.execute_batch(&statement).await?;
        } else if statement.starts_with("UPDATE") && statement.contains("#stage_upserts") {
            staged.update_stmt = Some(statement);
        } else if statement.starts_with("INSERT") {
            staged.insert_stmt = Some(statement);
        } else if statement.starts_with("UPDATE") && statement.contains("#stage_removed_keys") {
            staged.soft_delete_stmt = Some(statement);
        } else {
            return Err(ToolError::Validation(format!(
                "unsupported statement in the bundle up section: {}",
                truncate(&statement)
            )));
        }
    }

    if stage_upserts {
        stage_role(
            session,
            &pre.data_dir,
            &pre.manifest,
            BundleRole::Upserts,
            "#stage_upserts",
        )
        .await?;
    }
    if stage_removed {
        stage_role(
            session,
            &pre.data_dir,
            &pre.manifest,
            BundleRole::RemovedKeys,
            "#stage_removed_keys",
        )
        .await?;
    }
    Ok(staged)
}

/// Stream one sidecar Parquet file and insert its rows into a session temp
/// table with bound parameters, in chunks bounded by both the row budget
/// and the server parameter budget. The whole file is never in memory.
pub(crate) async fn stage_rows(
    session: &mut impl DbSession,
    stage_table: &str,
    columns: &[String],
    path: &Path,
) -> Result<(), ToolError> {
    if columns.is_empty() {
        return Ok(());
    }
    let rows_per_call = (PARAM_BUDGET / columns.len()).clamp(1, READ_BATCH_ROWS);
    let column_list = columns.join(", ");
    let mut reader = open_reader(path, READ_BATCH_ROWS)?;
    for batch in reader.by_ref() {
        let batch: RecordBatch = batch.map_err(|e| {
            ToolError::Validation(format!("sidecar read failed in {stage_table}: {e}"))
        })?;
        for chunk_start in (0..batch.num_rows()).step_by(rows_per_call) {
            let chunk_end = (chunk_start + rows_per_call).min(batch.num_rows());
            let mut params: Vec<DbValue> =
                Vec::with_capacity((chunk_end - chunk_start) * columns.len());
            let mut tuples = Vec::with_capacity(chunk_end - chunk_start);
            // NULL cells are the literal `NULL`, never a bound parameter
            // (a bound NULL is a typed NVARCHAR parameter, which SQL Server
            // refuses to convert to binary); the parameter list carries
            // exactly the non-null values, in row order.
            let mut next_param = 1usize;
            for row in chunk_start..chunk_end {
                let values: Vec<DbValue> = (0..columns.len())
                    .map(|column| cell_value(batch.column(column), row))
                    .collect::<Result<_, _>>()?;
                tuples.push(values_tuple(&values, &mut next_param));
                params.extend(
                    values
                        .into_iter()
                        .filter(|value| !matches!(value, DbValue::Null)),
                );
            }
            let sql = format!(
                "INSERT INTO {stage_table} ({column_list}) VALUES {}",
                tuples.join(", ")
            );
            session.execute(&sql, &params).await?;
        }
    }
    Ok(())
}

/// Stage every part file of one role, in manifest order, into its session
/// temp table. The parts share one schema, so the columns are read from
/// the first part; every part streams in bounded batches.
async fn stage_role(
    session: &mut impl DbSession,
    data_dir: &Path,
    manifest: &BundleManifest,
    role: BundleRole,
    stage_table: &str,
) -> Result<(), ToolError> {
    let columns = sidecar_columns(data_dir, manifest, role)?;
    if columns.is_empty() {
        return Ok(());
    }
    for path in sidecar_paths(data_dir, manifest, role)? {
        stage_rows(session, stage_table, &columns, &path).await?;
    }
    Ok(())
}

/// Split generated SQL into statements at `;` outside string literals,
/// dropping whole-line comments. The generated up section contains no
/// other `;` occurrences.
pub(crate) fn split_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    for line in sql.lines() {
        if line.trim_start().starts_with("--") {
            continue;
        }
        for ch in line.chars() {
            if in_string {
                current.push(ch);
                if ch == '\'' {
                    in_string = false;
                }
            } else if ch == '\'' {
                current.push(ch);
                in_string = true;
            } else if ch == ';' {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    statements.push(trimmed.to_string());
                }
                current.clear();
            } else {
                current.push(ch);
            }
        }
        current.push(' ');
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        statements.push(trimmed.to_string());
    }
    statements
}

/// First ~60 characters of a statement, for a fail-closed error message.
pub(crate) fn truncate(text: &str) -> &str {
    match text.char_indices().nth(60) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

// ---------------------------------------------------------------------------
// Sidecar reading
// ---------------------------------------------------------------------------

/// Open a streaming Parquet reader with a bounded batch size.
pub(crate) fn open_reader(
    path: &Path,
    batch_rows: usize,
) -> Result<ParquetRecordBatchReader, ToolError> {
    let file = File::open(path).map_err(|_| {
        ToolError::Validation(format!(
            "bundle sidecar is missing: {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ))
    })?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| ToolError::Validation(format!("sidecar parquet open failed: {e}")))?;
    builder
        .with_batch_size(batch_rows)
        .build()
        .map_err(|e| ToolError::Validation(format!("sidecar parquet reader failed: {e}")))
}

/// Column names of one staging stream (schema only, no rows read): the
/// first part file's schema, since every part of a stream shares it.
pub(crate) fn sidecar_columns(
    data_dir: &Path,
    manifest: &BundleManifest,
    role: BundleRole,
) -> Result<Vec<String>, ToolError> {
    let name = role.base_name();
    let files = manifest.files_for_role(role);
    let Some(first) = files.first() else {
        return Err(ToolError::Validation(format!(
            "bundle manifest is missing {name}"
        )));
    };
    let path = data_dir.join(&first.path);
    let file = File::open(&path)
        .map_err(|_| ToolError::Validation(format!("bundle sidecar {name} is missing")))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| ToolError::Validation(format!("bundle sidecar {name} open failed: {e}")))?;
    Ok(builder
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().to_string())
        .collect())
}

/// Paths of every part file of one staging stream, validated
/// manifest-relative and in read order.
pub(crate) fn sidecar_paths(
    data_dir: &Path,
    manifest: &BundleManifest,
    role: BundleRole,
) -> Result<Vec<PathBuf>, ToolError> {
    manifest
        .files_for_role(role)
        .iter()
        .map(|entry| {
            validate_relative(&entry.path)?;
            Ok(data_dir.join(&entry.path))
        })
        .collect()
}

/// One Parquet cell as a bound parameter value.
pub(crate) fn cell_value(array: &ArrayRef, row: usize) -> Result<DbValue, ToolError> {
    if array.is_null(row) {
        return Ok(DbValue::Null);
    }
    let value = match array.data_type() {
        DataType::Boolean => DbValue::Bool(
            array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(sidecar_type_err)?
                .value(row),
        ),
        DataType::Int64 => DbValue::I64(
            array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(sidecar_type_err)?
                .value(row),
        ),
        DataType::Float64 => DbValue::F64(
            array
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(sidecar_type_err)?
                .value(row),
        ),
        DataType::Utf8 => DbValue::Text(
            array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(sidecar_type_err)?
                .value(row)
                .to_string(),
        ),
        DataType::Binary => DbValue::Bytes(
            array
                .as_any()
                .downcast_ref::<BinaryArray>()
                .ok_or_else(sidecar_type_err)?
                .value(row)
                .to_vec(),
        ),
        other => {
            return Err(ToolError::Validation(format!(
                "unsupported sidecar column type {other:?}"
            )));
        }
    };
    Ok(value)
}

fn sidecar_type_err() -> ToolError {
    ToolError::Validation("sidecar column type mismatch".into())
}

/// SHA-256 hex digest of a file, read in bounded chunks.
fn sha256_file(path: &Path) -> Result<String, ToolError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Live value vs. staged before-image value. Decimal/date-time values
/// arrive as text forms on both sides and compare as trimmed text.
fn values_equal(live: &DbValue, staged: &DbValue) -> bool {
    match (live, staged) {
        (DbValue::Null, DbValue::Null) => true,
        (DbValue::Bool(a), DbValue::Bool(b)) => a == b,
        (DbValue::I64(a), DbValue::I64(b)) => a == b,
        (DbValue::F64(a), DbValue::F64(b)) => a == b,
        (DbValue::Bytes(a), DbValue::Bytes(b)) => a == b,
        (DbValue::Text(a), DbValue::Text(b)) => a.trim() == b.trim(),
        (DbValue::Decimal(a) | DbValue::DateTime(a), DbValue::Text(b))
        | (DbValue::Text(a), DbValue::Decimal(b) | DbValue::DateTime(b)) => a.trim() == b.trim(),
        _ => false,
    }
}

/// Migration version from the bundle's file name.
pub(crate) fn bundle_version(bundle: &MigrationBundle) -> Result<String, ToolError> {
    bundle
        .sql_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_migration_filename)
        .map(|(version, _)| version)
        .ok_or_else(|| {
            ToolError::Validation(format!(
                "not a migration file: {}",
                bundle.sql_path.display()
            ))
        })
}

/// The append-only success history row of this attempt.
fn success_history_event(
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &RunContext,
) -> HistoryEvent {
    let checksum_kind = if bundle.checksum == legacy_up_checksum(bundle) {
        "legacy-up"
    } else {
        "bundle-sha256"
    };
    HistoryEvent {
        run_id: ctx.run_id.clone(),
        version: ctx.version.clone(),
        direction: "up".to_string(),
        outcome: "succeeded".to_string(),
        author: cfg.default_author.clone(),
        started_at: ctx.started_at.clone(),
        finished_at: format_timestamp(unix_now().0),
        checksum_kind: checksum_kind.to_string(),
        checksum: bundle.checksum.clone(),
        inserted: ctx.counts.inserted,
        updated: ctx.counts.updated,
        soft_deleted: ctx.counts.soft_deleted,
    }
}

/// Short error category for the report (diagnostics live elsewhere).
pub(crate) fn error_category(error: &ToolError) -> String {
    match error {
        ToolError::Io(_) => "io",
        ToolError::Toml(_) => "toml",
        ToolError::UnsupportedVersion { .. } | ToolError::Validation(_) => "validation",
        ToolError::EngineMismatch(_) => "engine",
        ToolError::PathEscape(_) => "path",
        ToolError::Unsupported(_) => "unsupported",
        ToolError::Db(_) => "db",
        ToolError::Formatter(_) => "formatter",
        ToolError::Other(_) => "other",
    }
    .to_string()
}

/// Plain `[A-Za-z0-9_.#]` identifier, the same contract the bundle writer
/// enforces, so no interpolated name can carry injection syntax.
pub(crate) fn validate_name(kind: &str, name: &str) -> Result<(), ToolError> {
    let ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'#'));
    if ok {
        Ok(())
    } else {
        Err(ToolError::Validation(format!(
            "unsafe {kind} name in the migration bundle"
        )))
    }
}

pub(crate) fn unix_now() -> (u64, u64) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs(), u64::from(duration.subsec_nanos())),
        Err(_) => (0, 0),
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` UTC text of a Unix timestamp.
pub(crate) fn format_timestamp(secs: u64) -> String {
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Unique run id: UTC `YYYYMMDD_HHMMSS` stamp plus a nanosecond suffix.
pub(crate) fn format_run_id(secs: u64, nanos: u64) -> String {
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{year:04}{month:02}{day:02}_{:02}{:02}{:02}_{nanos:09x}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to (year, month, day) — Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u64;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

// ---------------------------------------------------------------------------
// Schema-only migrations (no `.data` sidecars)
// ---------------------------------------------------------------------------
//
// `migrate new` authors schema-only `.sql` files and legacy Python-era
// projects hold schema-only files with no sidecars; the data runner above
// requires a `.data` bundle, so these files run through the dedicated
// schema path below. It shares the data runner's transaction + exclusive
// application lock, tracker row and append-only history row.

/// Fresh unique run id (for CLI-authored history rows such as baselines).
pub fn new_run_id() -> String {
    let (secs, nanos) = unix_now();
    format_run_id(secs, nanos)
}

/// Current UTC time in history-row text form.
pub fn utc_now_text() -> String {
    format_timestamp(unix_now().0)
}

/// Current UTC migration version stamp `YYYYMMDD_HHMMSS` (authoring helper
/// for `migrate new` and `datasync`).
pub fn utc_version_now() -> String {
    utc_version_from_unix(unix_now().0)
}

/// UTC migration version stamp `YYYYMMDD_HHMMSS` of a Unix timestamp.
/// Callers may offset the seconds to keep multi-bundle versions unique and
/// ordered.
pub fn utc_version_from_unix(secs: u64) -> String {
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{year:04}{month:02}{day:02}_{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Apply one SCHEMA-only migration file (a bundle with no `.data`
/// sidecars) inside a single transaction under the same exclusive
/// application lock as the data runner.
///
/// Phase naming (documented decision): the schema path reuses the data
/// runner's contract where the phases coincide — `preflight` (bundle kind,
/// engine, SQLCMD and rerun checks), `lock`, `update` (script batch
/// execution: the schema analogue of the data runner's first write phase),
/// `tracker`, `history`, `commit`. A data bundle routed here is refused at
/// preflight before any DB write.
pub async fn apply_schema_up(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_schema_up_checked(session, bundle, cfg, None).await
}

async fn apply_schema_up_checked(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let (secs, nanos) = unix_now();
    let mut ctx = RunContext {
        run_id: format_run_id(secs, nanos),
        version: String::new(),
        started_at: format_timestamp(secs),
        table: String::new(),
        counts: Counts::default(),
        identity_insert_on: false,
        in_transaction: false,
    };

    match bundle_version(bundle) {
        Ok(version) => ctx.version = version,
        Err(source) => {
            return Err(schema_failure(session, ctx, "up", "preflight", source).await);
        }
    }

    match run_schema_up(session, bundle, cfg, &mut ctx, expected).await {
        Ok(()) => Ok(AttemptReport {
            run_id: ctx.run_id,
            version: ctx.version,
            direction: "up".to_string(),
            started_at: ctx.started_at,
            finished_at: format_timestamp(unix_now().0),
            phase: "commit".to_string(),
            counts: ctx.counts,
            error_category: None,
        }),
        Err((phase, source)) => Err(schema_failure(session, ctx, "up", &phase, source).await),
    }
}

/// Apply one SCHEMA-only migration as a tool-managed run of the project
/// at `project`; on failure this writes the redacted local diagnostic to
/// `{project}/_diagnostics/<run-id>.json` and the concise `failed` history
/// row, exactly like [`apply_up_in_project`].
pub async fn apply_schema_up_in_project(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_schema_up_in_project_checked(project, session, bundle, cfg, None).await
}

/// [`apply_schema_up_in_project`] with the in-lock `expected_next`
/// guard of a confirmed range run (T7-P3C).
pub(crate) async fn apply_schema_up_in_project_expected(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: &ExpectedNext,
) -> Result<AttemptReport, MigrationFailure> {
    apply_schema_up_in_project_checked(project, session, bundle, cfg, Some(expected)).await
}

async fn apply_schema_up_in_project_checked(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let failure = match apply_schema_up_checked(session, bundle, cfg, expected).await {
        Ok(report) => return Ok(report),
        Err(failure) => failure,
    };
    let event = failure_history_event(bundle, cfg, &failure.report);
    diagnostics::record_failure(
        project,
        session,
        cfg,
        &event,
        &failure.report,
        &failure.source.to_string(),
    )
    .await;
    Err(failure)
}

/// Roll one SCHEMA-only migration file back (down) inside a single
/// transaction under the same exclusive application lock.
///
/// Refused at `preflight` (no DB writes, tracker row untouched) when the
/// file has no `-- migrate:down` section: an unprovable automatic down is
/// never guessed. Phase naming mirrors [`apply_schema_up`] plus the data
/// runner's `tracker` row removal (the tracker row, never a data row).
pub async fn apply_schema_down(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_schema_down_checked(session, bundle, cfg, None).await
}

async fn apply_schema_down_checked(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let (secs, nanos) = unix_now();
    let mut ctx = RunContext {
        run_id: format_run_id(secs, nanos),
        version: String::new(),
        started_at: format_timestamp(secs),
        table: String::new(),
        counts: Counts::default(),
        identity_insert_on: false,
        in_transaction: false,
    };

    match bundle_version(bundle) {
        Ok(version) => ctx.version = version,
        Err(source) => {
            return Err(schema_failure(session, ctx, "down", "preflight", source).await);
        }
    }

    match run_schema_down(session, bundle, cfg, &mut ctx, expected).await {
        Ok(()) => Ok(AttemptReport {
            run_id: ctx.run_id,
            version: ctx.version,
            direction: "down".to_string(),
            started_at: ctx.started_at,
            finished_at: format_timestamp(unix_now().0),
            phase: "commit".to_string(),
            counts: ctx.counts,
            error_category: None,
        }),
        Err((phase, source)) => Err(schema_failure(session, ctx, "down", &phase, source).await),
    }
}

/// Roll one SCHEMA-only migration back as a tool-managed run of the
/// project at `project`; on failure this writes the redacted local
/// diagnostic and the concise `failed` history row, exactly like
/// [`apply_down_in_project`].
pub async fn apply_schema_down_in_project(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_schema_down_in_project_checked(project, session, bundle, cfg, None).await
}

/// [`apply_schema_down_in_project`] with the in-lock `expected_next`
/// guard of a confirmed range run (T7-P3C).
pub(crate) async fn apply_schema_down_in_project_expected(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: &ExpectedNext,
) -> Result<AttemptReport, MigrationFailure> {
    apply_schema_down_in_project_checked(project, session, bundle, cfg, Some(expected)).await
}

async fn apply_schema_down_in_project_checked(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let failure = match apply_schema_down_checked(session, bundle, cfg, expected).await {
        Ok(report) => return Ok(report),
        Err(failure) => failure,
    };
    let event = failure_history_event(bundle, cfg, &failure.report);
    diagnostics::record_failure(
        project,
        session,
        cfg,
        &event,
        &failure.report,
        &failure.source.to_string(),
    )
    .await;
    Err(failure)
}

/// Shared preflight of the schema path: no writes, so any refusal leaves
/// the session and the database untouched.
async fn schema_preflight(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    version: &str,
) -> Result<(), ToolError> {
    // Only sidecar-free files take this path; data bundles belong to the
    // data runner (their rows are staged from `.data`, never from SQL).
    if !bundle.sidecars.is_empty() {
        return Err(ToolError::Validation(
            "schema runner refuses a bundle with .data sidecars; use the data runner".into(),
        ));
    }
    // SQLCMD-only syntax never runs through this runner; legacy files skip
    // the format-2 checks in `read_migration`, so re-check here.
    reject_sqlcmd(&bundle.up_sql)?;
    if let Some(down_sql) = &bundle.down_sql {
        reject_sqlcmd(down_sql)?;
    }
    // Engine: SQL Server 2017 (compatibility level 140) only.
    match cfg.engine {
        Engine::SqlServer {
            compatibility_level: 140,
        } => {}
        Engine::SqlServer {
            compatibility_level,
        } => {
            return Err(ToolError::EngineMismatch(format!(
                "config engine compatibility level {compatibility_level} is not the live target 140"
            )));
        }
    }
    // Rerun of an applied version is refused before any write.
    ensure_not_applied(session, cfg, version, RowLock::None).await?;
    Ok(())
}

async fn run_schema_up(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &mut RunContext,
    expected: Option<&ExpectedNext>,
) -> Result<(), (String, ToolError)> {
    // ---- preflight (no writes) ----
    schema_preflight(session, bundle, cfg, &ctx.version)
        .await
        .map_err(|source| ("preflight".to_string(), source))?;

    // ---- lock: one transaction, one exclusive application lock ----
    session
        .begin()
        .await
        .map_err(|source| ("lock".to_string(), source))?;
    ctx.in_transaction = true;
    acquire_applock(session)
        .await
        .map_err(|source| ("lock".to_string(), source))?;

    // ---- in-lock expected-next guard (T7-P3C): see [`run_apply`]. ----
    if let Some(expected) = expected {
        ensure_expected_next(session, cfg, expected)
            .await
            .map_err(|source| ("preflight".to_string(), source))?;
    }

    // ---- in-lock re-check: the version must still be unapplied when the
    //      lock is finally held; a racing apply's tracker row is refused
    //      before any script batch runs. ----
    ensure_not_applied(session, cfg, &ctx.version, RowLock::UntilCommit)
        .await
        .map_err(|source| ("preflight".to_string(), source))?;

    // ---- update: the script, batch by batch (GO splitting) ----
    execute_script_batches(session, &bundle.up_sql)
        .await
        .map_err(|source| ("update".to_string(), source))?;

    // The script must not have changed the transaction boundary: the
    // tracker write and the commit below still expect exactly our
    // transaction.
    session
        .execute_batch(
            "IF @@TRANCOUNT <> 1 THROW 51000, \
             'a migration script changed the transaction boundary', 1;",
        )
        .await
        .map_err(|source| ("tracker".to_string(), source))?;

    // ---- tracker: the applied-state row ----
    record_applied(session, cfg, bundle)
        .await
        .map_err(|source| ("tracker".to_string(), source))?;

    // ---- history: one append-only success row ----
    append_history(session, cfg, &success_history_event(bundle, cfg, ctx))
        .await
        .map_err(|source| ("history".to_string(), source))?;

    // ---- commit ----
    session
        .commit()
        .await
        .map_err(|source| ("commit".to_string(), source))?;
    ctx.in_transaction = false;
    Ok(())
}

async fn run_schema_down(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &mut RunContext,
    expected: Option<&ExpectedNext>,
) -> Result<(), (String, ToolError)> {
    // ---- preflight: same checks, minus the rerun rule ----
    if !bundle.sidecars.is_empty() {
        return Err((
            "preflight".to_string(),
            ToolError::Validation(
                "schema runner refuses a bundle with .data sidecars; use the data runner".into(),
            ),
        ));
    }
    let down_sql = bundle.down_sql.clone().ok_or_else(|| {
        (
            "preflight".to_string(),
            ToolError::Validation(
                "schema migration has no down section; automatic down refused".into(),
            ),
        )
    })?;
    reject_sqlcmd(&down_sql).map_err(|source| ("preflight".to_string(), source))?;
    match cfg.engine {
        Engine::SqlServer {
            compatibility_level: 140,
        } => {}
        Engine::SqlServer {
            compatibility_level,
        } => {
            return Err((
                "preflight".to_string(),
                ToolError::EngineMismatch(format!(
                    "config engine compatibility level {compatibility_level} is not the live target 140"
                )),
            ));
        }
    }

    // ---- lock ----
    session
        .begin()
        .await
        .map_err(|source| ("lock".to_string(), source))?;
    ctx.in_transaction = true;
    acquire_applock(session)
        .await
        .map_err(|source| ("lock".to_string(), source))?;

    // ---- in-lock expected-next guard (T7-P3C): see [`run_apply`]. ----
    if let Some(expected) = expected {
        ensure_expected_next(session, cfg, expected)
            .await
            .map_err(|source| ("preflight".to_string(), source))?;
    }

    // ---- in-lock re-check: the version must still be applied when the
    //      lock is finally held; a racing down that removed the tracker
    //      row is refused before any script batch runs. ----
    ensure_applied(session, cfg, &ctx.version, RowLock::UntilCommit)
        .await
        .map_err(|source| ("preflight".to_string(), source))?;

    // ---- update: the down script, batch by batch ----
    execute_script_batches(session, &down_sql)
        .await
        .map_err(|source| ("update".to_string(), source))?;

    // The script must not have changed the transaction boundary: the
    // tracker removal and the commit below still expect exactly our
    // transaction.
    session
        .execute_batch(
            "IF @@TRANCOUNT <> 1 THROW 51000, \
             'a migration script changed the transaction boundary', 1;",
        )
        .await
        .map_err(|source| ("tracker".to_string(), source))?;

    // ---- tracker: remove the applied-state row (never a data row) ----
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    validate_name("tracking table", &tracking).map_err(|source| ("tracker".to_string(), source))?;
    session
        .execute(
            &format!("DELETE FROM {tracking} WHERE version = @P1"),
            &[DbValue::Text(ctx.version.clone())],
        )
        .await
        .map_err(|source| ("tracker".to_string(), source))?;

    // ---- history: one append-only down row ----
    append_history(session, cfg, &schema_down_history_event(bundle, cfg, ctx))
        .await
        .map_err(|source| ("history".to_string(), source))?;

    // ---- commit ----
    session
        .commit()
        .await
        .map_err(|source| ("commit".to_string(), source))?;
    ctx.in_transaction = false;
    Ok(())
}

/// Execute one script section batch by batch (`GO` splitting); a section
/// that is empty after trimming executes nothing.
async fn execute_script_batches(
    session: &mut impl DbSession,
    script: &str,
) -> Result<(), ToolError> {
    for batch in split_go_batches(script)? {
        if !batch.sql.trim().is_empty() {
            session.execute_batch(&batch.sql).await?;
        }
    }
    Ok(())
}

/// Best-effort transaction rollback, then the failure report (schema
/// path). `IDENTITY_INSERT` is never touched here, so only the open
/// transaction needs restoring.
async fn schema_failure(
    session: &mut impl DbSession,
    mut ctx: RunContext,
    direction: &str,
    phase: &str,
    source: ToolError,
) -> MigrationFailure {
    if ctx.in_transaction {
        let _ = session.rollback().await;
        ctx.in_transaction = false;
    }
    MigrationFailure {
        report: AttemptReport {
            run_id: ctx.run_id,
            version: ctx.version,
            direction: direction.to_string(),
            started_at: ctx.started_at,
            finished_at: format_timestamp(unix_now().0),
            phase: phase.to_string(),
            counts: ctx.counts,
            error_category: Some(error_category(&source)),
        },
        source,
    }
}

/// The append-only down history row of one schema rollback.
fn schema_down_history_event(
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &RunContext,
) -> HistoryEvent {
    let checksum_kind = if bundle.checksum == legacy_up_checksum(bundle) {
        "legacy-up"
    } else {
        "bundle-sha256"
    };
    HistoryEvent {
        run_id: ctx.run_id.clone(),
        version: ctx.version.clone(),
        direction: "down".to_string(),
        outcome: "succeeded".to_string(),
        author: cfg.default_author.clone(),
        started_at: ctx.started_at.clone(),
        finished_at: format_timestamp(unix_now().0),
        checksum_kind: checksum_kind.to_string(),
        checksum: bundle.checksum.clone(),
        inserted: 0,
        updated: 0,
        soft_deleted: 0,
    }
}

#[cfg(test)]
mod stream_bundle_tests {
    //! The runner must stage a STREAMED bundle (chunked sidecar part files
    //! tagged by role) exactly like a classic single-file bundle: every
    //! part of a stream in manifest order, bound parameters only.

    use super::*;
    use crate::data::manifest::{SnapshotFormat, SnapshotMode, TableSnapshot};
    use crate::data::plan::{SoftDeletePolicy, TablePolicy};
    use crate::data::{AuditClock, StreamLimits, write_bundle_streaming_with_limits};
    use crate::db::DbRow;
    use crate::description::Engine;
    use crate::migration::{MigrationKind, MigrationMeta, RollbackKind};
    use std::pin::Pin;

    /// Minimal recording session: every executed statement lands in
    /// `calls` as `(sql, params)`.
    struct StageFake {
        calls: Vec<(String, Vec<DbValue>)>,
    }

    impl StageFake {
        fn new() -> Self {
            Self { calls: Vec::new() }
        }
    }

    impl DbSession for StageFake {
        async fn begin(&mut self) -> Result<(), ToolError> {
            Ok(())
        }
        async fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64, ToolError> {
            self.calls.push((sql.to_string(), params.to_vec()));
            Ok(0)
        }
        async fn query(
            &mut self,
            _sql: &str,
            _params: &[DbValue],
        ) -> Result<Vec<DbRow>, ToolError> {
            Ok(Vec::new())
        }
        async fn commit(&mut self) -> Result<(), ToolError> {
            Ok(())
        }
        async fn rollback(&mut self) -> Result<(), ToolError> {
            Ok(())
        }
        fn stream_rows<'a>(
            &'a mut self,
            _sql: &'a str,
        ) -> Pin<Box<dyn futures::Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
            Box::pin(futures::stream::empty())
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("runner-stream-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One complete Parquet snapshot of `dbo.t` (Id int key, Name
    /// nvarchar) with description and manifest.
    fn write_snapshot(root: &Path, rows: &[(i64, &str)]) -> TableSnapshot {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{Field, Schema};
        use arrow::record_batch::RecordBatch;
        use parquet::arrow::ArrowWriter;

        fs::create_dir_all(root.join("tables")).unwrap();
        fs::write(
            root.join("tables/dbo.t.toml"),
            "schema = \"dbo\"\nname = \"t\"\n\
             \n[[columns]]\nname = \"Id\"\ndata_type = \"int\"\nnullable = false\n\
             \n[[columns]]\nname = \"Name\"\ndata_type = \"nvarchar(50)\"\nnullable = true\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        let rel = "data/dbo.t.parquet";
        let path = root.join(rel);
        let schema = std::sync::Arc::new(Schema::new(vec![
            Field::new("Id", arrow::datatypes::DataType::Int64, false),
            Field::new("Name", arrow::datatypes::DataType::Utf8, true),
        ]));
        let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
        let names: Vec<Option<&str>> = rows.iter().map(|(_, n)| Some(*n)).collect();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                std::sync::Arc::new(Int64Array::from(ids)),
                std::sync::Arc::new(StringArray::from(names)),
            ],
        )
        .unwrap();
        let file = File::create(&path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let digest: String = Sha256::digest(&fs::read(&path).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let entry = TableSnapshot {
            table: "dbo.t".into(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            path: rel.into(),
            row_count: rows.len() as u64,
            sha256: digest,
            provenance: None,
            files: Vec::new(),
        };
        use crate::data::SnapshotManifest;
        let manifest = SnapshotManifest {
            snapshot_format_version: 1,
            engine: "sqlserver".into(),
            dialect: "tsql".into(),
            tables: vec![entry.clone()],
        };
        fs::write(
            root.join("manifest.toml"),
            toml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        entry
    }

    fn policy() -> TablePolicy {
        TablePolicy {
            table: "dbo.t".into(),
            key_columns: vec!["Id".into()],
            collation: "SQL_Latin1_General_CP1_CI_AS".into(),
            soft_delete: Some(SoftDeletePolicy {
                status_column: "RecordStatus".into(),
                deleted_value: "D".into(),
                created_by: "CreatedBy".into(),
                created_on: "CreatedOn".into(),
                modified_by: "ModifiedBy".into(),
                modified_on: "ModifiedOn".into(),
                actor: "runner".into(),
                audit_clock: AuditClock::ServerUtc,
            }),
        }
    }

    /// One row per sorted run, per merge group and per sidecar part: the
    /// smallest inputs still exercise every bounded path.
    fn limits() -> StreamLimits {
        StreamLimits {
            sort_buffer_rows: 1,
            merge_fan_in: 2,
            sidecar_part_rows: 1,
        }
    }

    #[tokio::test]
    async fn streamed_bundle_parts_stage_in_manifest_order() {
        let before_dir = scratch("before");
        let after_dir = scratch("after");
        let out = scratch("out");
        let before_entry = write_snapshot(&before_dir, &[(1, "old1"), (2, "keep"), (5, "gone")]);
        let after_entry = write_snapshot(&after_dir, &[(1, "new1"), (2, "keep"), (3, "ins3")]);
        let meta = MigrationMeta {
            version: "20261218_030303".into(),
            author: "runner".into(),
            engine: Engine::SqlServer {
                compatibility_level: 140,
            },
            kind: MigrationKind::Data,
            rollback: RollbackKind::Logical,
        };
        let (bundle, counts) = write_bundle_streaming_with_limits(
            Some((&before_dir, &before_entry)),
            (&after_dir, &after_entry),
            &policy(),
            &out,
            &meta,
            &|_| {},
            limits(),
        )
        .expect("streamed bundle");
        assert_eq!(
            (counts.inserts, counts.updates, counts.soft_deletes),
            (1, 1, 1)
        );

        let data_dir = bundle.sql_path.with_extension("data");
        let manifest = read_manifest(&data_dir).unwrap();
        // One part per row at these limits; every part tagged with a role.
        assert_eq!(manifest.files_for_role(BundleRole::Upserts).len(), 2);
        assert_eq!(manifest.files_for_role(BundleRole::Before).len(), 2);
        assert_eq!(manifest.files_for_role(BundleRole::RemovedKeys).len(), 1);

        // The runner stages every part of every stream, in manifest order.
        let pre = Preflight {
            table: "dbo.t".into(),
            manifest: manifest.clone(),
            data_dir: data_dir.clone(),
            identity_needed: false,
            // Unused by stage_bundle: the in-lock re-checks own them.
            keys: Vec::new(),
            before_paths: Vec::new(),
            before_columns: Vec::new(),
        };
        let mut session = StageFake::new();
        stage_bundle(&mut session, &bundle, &pre)
            .await
            .expect("staging a streamed bundle");

        let staged_values = |table: &str| -> Vec<Vec<DbValue>> {
            session
                .calls
                .iter()
                .filter(|(sql, _)| sql.contains(&format!("INSERT INTO {table}")))
                .map(|(_, params)| params.clone())
                .collect()
        };
        // Upserts: key 1's overlaid image then key 3's insert, one part
        // file each, read across the part boundary in manifest order.
        assert_eq!(
            staged_values("#stage_upserts"),
            vec![
                vec![DbValue::I64(1), DbValue::Text("new1".into())],
                vec![DbValue::I64(3), DbValue::Text("ins3".into())],
            ]
        );
        // The up direction stages upserts and removed keys only; the
        // before images are staged by the (reviewed) down path.
        assert!(staged_values("#stage_before").is_empty());
        // Removed keys: the soft-deleted key only.
        assert_eq!(
            staged_values("#stage_removed_keys"),
            vec![vec![DbValue::I64(5)]]
        );
        // The staging DDL ran (three staging tables), bound parameters only.
        assert!(
            session
                .calls
                .iter()
                .any(|(sql, _)| sql.starts_with("CREATE TABLE #stage_upserts"))
        );
        for (sql, params) in &session.calls {
            if sql.starts_with("INSERT INTO #stage") {
                assert!(!params.is_empty(), "no literal-value inserts");
            }
        }
    }
}
