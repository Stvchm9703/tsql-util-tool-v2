//! Transactional down of a data-migration bundle.
//!
//! The down direction restores the previous values of existing rows from
//! the bundle's before-image sidecar. Keys the up migration INSERTED are
//! never physically deleted: when the table has a valid soft-delete
//! policy, a *logical* rollback marks them with the configured deleted
//! status and stamps the modified-by/on audit columns, and the history
//! row is visibly labeled `logical`. Without a before image for updated
//! rows, or without a valid policy for inserted rows, the migration is
//! classified irreversible and automatic down is refused in preflight —
//! before any database change, with the tracker row untouched.
//!
//! Everything runs in one session transaction under the same exclusive
//! `sp_getapplock` as the up runner: once the lock is held, every row the
//! up migration wrote is re-verified against the bundle's upsert image
//! under `WITH (UPDLOCK, HOLDLOCK)` — rows changed since the apply are
//! refused before any restore or soft-delete DML — then the applied-state
//! tracker row is removed and one append-only down history row is written
//! only after the reversal succeeded; any failure at any phase rolls the
//! transaction back. No hard DELETE is ever issued against a data table (the only
//! DELETE is the tracker-row removal), and error text never carries row
//! values or credentials.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use arrow::record_batch::RecordBatch;

use crate::data::bundle::{BundleManifest, BundleRole};
use crate::data::plan::{AuditClock, SoftDeletePolicy, TablePolicy};
use crate::db::{DbSession, DbValue};
use crate::description::Engine;
use crate::error::ToolError;
use crate::migration::MigrationBundle;
use crate::migration::config::MigrationConfig;
use crate::migration::diagnostics;
use crate::migration::history::{HistoryEvent, append_history, failure_history_event};
use crate::migration::repository::legacy_up_checksum;
use crate::migration::runner::{
    AttemptReport, Counts, ExpectedNext, MigrationFailure, READ_BATCH_ROWS, RowLock,
    acquire_applock, bundle_version, cell_value, ensure_applied, ensure_expected_next,
    error_category, format_run_id, format_timestamp, open_reader, read_manifest, sidecar_columns,
    sidecar_paths, split_statements, stage_rows, truncate, unix_now, validate_name, verify_bundle,
    verify_rows_match,
};

/// Reversibility of this bundle's down, derived from the bundle contents
/// and the configured policies (never trusted from a header claim alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownKind {
    /// Only updates; every affected row has a before image.
    Exact,
    /// Has up-inserted keys and a valid soft-delete policy for them.
    Logical,
}

/// Everything the down phases need from a passed preflight.
struct DownPlan {
    kind: DownKind,
    table: String,
    manifest: BundleManifest,
    data_dir: PathBuf,
    keys: Vec<String>,
    before_columns: Vec<String>,
    /// Columns of the upserts sidecar (the image the up migration wrote).
    upserts_columns: Vec<String>,
    /// Part files of the upserts sidecar, in manifest order.
    upserts_paths: Vec<PathBuf>,
    /// Keys the up migration inserted (empty for an Exact down).
    inserted_keys: Vec<Vec<DbValue>>,
    /// Soft-delete policy used by a Logical down.
    policy: Option<SoftDeletePolicy>,
    /// The down section's `#stage_before` restore UPDATE.
    restore_stmt: Option<String>,
    /// `CREATE TABLE #stage_before` DDL from the up section.
    before_stage_ddl: Option<String>,
}

/// Mutable state of one running down attempt.
struct RunContext {
    run_id: String,
    version: String,
    started_at: String,
    counts: Counts,
    in_transaction: bool,
}

/// Roll one migration bundle back (down direction) inside a single
/// transaction under the same exclusive application lock as the up
/// runner.
///
/// On success returns the report with `phase = "commit"`. The down is
/// refused with a `preflight` [`MigrationFailure`] (no DB writes, tracker
/// row untouched) when the bundle is irreversible: no down section, no
/// before image for updated rows, or up-inserted keys without a valid
/// soft-delete policy. On any other failure everything is rolled back and
/// the returned failure keeps the run id and the failing phase.
pub async fn apply_down(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_down_checked(session, bundle, cfg, None).await
}

async fn apply_down_checked(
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
        counts: Counts::default(),
        in_transaction: false,
    };

    // The report always carries the version, even on the earliest failure.
    match bundle_version(bundle) {
        Ok(version) => ctx.version = version,
        Err(source) => return Err(failed(session, ctx, "preflight", source).await),
    }

    match run_down(session, bundle, cfg, &mut ctx, expected).await {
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
        Err((phase, source)) => Err(failed(session, ctx, &phase, source).await),
    }
}

/// Roll one migration bundle back (down) as a tool-managed run of the
/// project at `project`.
///
/// Identical to [`apply_down`], plus the failure trace required by the
/// diagnostics contract: when the attempt fails, the rollback has
/// already happened when the failure is returned, and this wrapper then
/// writes the redacted local diagnostic to
/// `{project}/_diagnostics/<run-id>.json` (printed to stderr instead if
/// the file write fails) and attempts a concise `failed` history row in
/// a NEW transaction. A failed history attempt is ignored — the local
/// file is the record — and no history success is claimed. Detailed
/// errors never reach the database.
pub async fn apply_down_in_project(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
) -> Result<AttemptReport, MigrationFailure> {
    apply_down_in_project_checked(project, session, bundle, cfg, None).await
}

/// [`apply_down_in_project`] with the in-lock `expected_next` guard of a
/// confirmed range run (T7-P3C): once the application lock is held, the
/// attempt refuses at `preflight` — rolled back, no DML — unless the
/// planned step is still the greatest applied version.
pub(crate) async fn apply_down_in_project_expected(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: &ExpectedNext,
) -> Result<AttemptReport, MigrationFailure> {
    apply_down_in_project_checked(project, session, bundle, cfg, Some(expected)).await
}

async fn apply_down_in_project_checked(
    project: &Path,
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    expected: Option<&ExpectedNext>,
) -> Result<AttemptReport, MigrationFailure> {
    let failure = match apply_down_checked(session, bundle, cfg, expected).await {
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

/// Run every down phase; on error, report the failing phase.
async fn run_down(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &mut RunContext,
    expected: Option<&ExpectedNext>,
) -> Result<(), (String, ToolError)> {
    // ---- preflight (no writes; irreversible bundles are refused here) ----
    let plan = preflight_down(session, bundle, cfg, &ctx.version)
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

    // ---- in-lock expected-next guard (T7-P3C): a confirmed range run
    //      refuses unless its step is still the greatest applied
    //      version — another runner that moved the tracker while this
    //      one waited is refused before any restore or soft-delete
    //      DML. Preflight refusal, no DML. ----
    if let Some(expected) = expected {
        ensure_expected_next(session, cfg, expected)
            .await
            .map_err(|source| ("preflight".to_string(), source))?;
    }

    // ---- in-lock re-check (no writes yet): every row the up migration
    //      wrote must still hold the bundle's upsert image, so a restore
    //      never overwrites a later writer's change. The re-checked rows
    //      are held until commit; a refusal here reports preflight and
    //      rolls back before any staging or restore DML. ----
    verify_rows_match(
        session,
        &plan.table,
        &plan.keys,
        &plan.upserts_paths,
        &plan.upserts_columns,
        RowLock::UntilCommit,
    )
    .await
    .map_err(|source| ("preflight".to_string(), source))?;

    // ---- stage: the before image, bound in bounded chunks ----
    if !plan.before_columns.is_empty() {
        let Some(ddl) = &plan.before_stage_ddl else {
            return Err((
                "stage".to_string(),
                ToolError::Validation(
                    "bundle up section has no #stage_before staging table".into(),
                ),
            ));
        };
        session
            .execute_batch(
                // A #stage_before left on this session by an earlier
                // attempt (session temp tables outlive the transaction
                // rollback) would fail the CREATE TABLE below; drop it
                // first (T6 gate).
                "IF OBJECT_ID('tempdb..#stage_before') IS NOT NULL \
                 DROP TABLE #stage_before;",
            )
            .await
            .map_err(|source| ("stage".to_string(), source))?;
        session
            .execute_batch(ddl)
            .await
            .map_err(|source| ("stage".to_string(), source))?;
        let paths = sidecar_paths(&plan.data_dir, &plan.manifest, BundleRole::Before)
            .map_err(|source| ("stage".to_string(), source))?;
        for path in paths {
            stage_rows(session, "#stage_before", &plan.before_columns, &path)
                .await
                .map_err(|source| ("stage".to_string(), source))?;
        }
    }

    // ---- restore: the reviewed down-section UPDATE over #stage_before ----
    if let Some(statement) = &plan.restore_stmt {
        ctx.counts.updated = session
            .execute(statement, &[])
            .await
            .map_err(|source| ("restore".to_string(), source))? as i64;
    }

    // ---- soft_delete: logical rollback of the up-inserted keys ----
    if let Some(policy) = &plan.policy {
        let clock = match policy.audit_clock {
            AuditClock::ServerUtc => "SYSUTCDATETIME()",
            AuditClock::ServerLocal => "SYSDATETIME()",
        };
        let predicate = plan
            .keys
            .iter()
            .enumerate()
            .map(|(i, key)| format!("{key} = @P{}", i + 3))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = format!(
            "UPDATE {} SET {} = @P1, {} = @P2, {} = {} WHERE {predicate}",
            plan.table, policy.status_column, policy.modified_by, policy.modified_on, clock
        );
        for key in &plan.inserted_keys {
            let mut params = vec![
                DbValue::Text(policy.deleted_value.clone()),
                DbValue::Text(policy.actor.clone()),
            ];
            params.extend(key.iter().cloned());
            ctx.counts.soft_deleted += session
                .execute(&sql, &params)
                .await
                .map_err(|source| ("soft_delete".to_string(), source))?
                as i64;
        }
    }

    // ---- tracker: remove the applied-state row (never a data row) ----
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    session
        .execute(
            &format!("DELETE FROM {tracking} WHERE version = @P1"),
            &[DbValue::Text(ctx.version.clone())],
        )
        .await
        .map_err(|source| ("tracker".to_string(), source))?;

    // ---- history: one append-only down row ----
    append_history(
        session,
        cfg,
        &down_history_event(bundle, cfg, ctx, plan.kind),
    )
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

/// Best-effort rollback, then the failure report.
async fn failed(
    session: &mut impl DbSession,
    mut ctx: RunContext,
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
            direction: "down".to_string(),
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

/// Verify (with no DB writes) that this bundle can be rolled back right
/// now, and classify the down as [`DownKind::Exact`] or
/// [`DownKind::Logical`]; anything else is irreversible and fails here.
async fn preflight_down(
    session: &mut impl DbSession,
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    version: &str,
) -> Result<DownPlan, ToolError> {
    // 1. Bundle digests: every sidecar file and the full bundle checksum.
    let data_dir = bundle
        .sidecars
        .first()
        .and_then(|sidecar| sidecar.parent())
        .map(Path::to_path_buf)
        .ok_or_else(|| ToolError::Validation("migration has no .data sidecar bundle".into()))?;
    let manifest = read_manifest(&data_dir)?;
    verify_bundle(bundle, &data_dir, &manifest)?;

    // 2. Engine: SQL Server 2017 (compatibility level 140) only.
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

    // 3. Table policy: keys and soft-delete rules come from the validated
    //    project config, never from the bundle files.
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

    // 4. A down section must exist, and it may only be the reviewed
    //    #stage_before restore statement.
    let down_sql = bundle.down_sql.as_deref().ok_or_else(|| {
        ToolError::Validation("bundle has no down section; automatic down refused".into())
    })?;
    let mut restore_stmt = None;
    for statement in split_statements(down_sql) {
        if statement.starts_with("UPDATE") && statement.contains("#stage_before") {
            restore_stmt = Some(statement);
        } else {
            return Err(ToolError::Validation(format!(
                "unsupported statement in the bundle down section: {}",
                truncate(&statement)
            )));
        }
    }

    // 5. Applied state: down only runs for an applied version.
    ensure_applied(session, cfg, version, RowLock::None).await?;

    // 6. Live table and columns exist.
    let before_columns = sidecar_columns(&data_dir, &manifest, BundleRole::Before)?;
    let upserts_columns = sidecar_columns(&data_dir, &manifest, BundleRole::Upserts)?;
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
    for row in &live {
        if let Some(DbValue::Text(name)) = row.values.first() {
            live_columns.push(name.clone());
        }
    }
    for column in &before_columns {
        validate_name("column", column)?;
        if !live_columns.contains(column) {
            return Err(ToolError::Validation(format!(
                "table {table} has no column {column}"
            )));
        }
    }

    // 7. Classification from the sidecars plus the configured policy:
    //    up-inserted keys (upserts minus before) decide the kind.
    let before_keys = before_key_set(&data_dir, &manifest, &policy.key_columns, &before_columns)?;
    let inserted_keys = collect_inserted_keys(
        &data_dir,
        &manifest,
        &policy.key_columns,
        &upserts_columns,
        &before_keys,
    )?;
    let (kind, soft_delete) = if inserted_keys.is_empty() {
        if before_columns.is_empty() {
            return Err(ToolError::Validation(format!(
                "table {table}: no before image and no inserts; down is irreversible"
            )));
        }
        (DownKind::Exact, None)
    } else {
        let soft_delete = policy.soft_delete.clone().ok_or_else(|| {
            ToolError::Validation(format!(
                "table {table}: inserted keys have no valid soft-delete policy; down is irreversible"
            ))
        })?;
        for name in [
            &soft_delete.status_column,
            &soft_delete.modified_by,
            &soft_delete.modified_on,
        ] {
            validate_name("column", name)?;
            if !live_columns.contains(name) {
                return Err(ToolError::Validation(format!(
                    "table {table} has no column {name}"
                )));
            }
        }
        (DownKind::Logical, Some(soft_delete))
    };

    // 8. Updates must be restorable: a before image requires the down
    //    section's restore statement and its staging table.
    if !before_columns.is_empty() && restore_stmt.is_none() {
        return Err(ToolError::Validation(
            "down section has no restore statement; automatic down refused".into(),
        ));
    }
    let mut before_stage_ddl = None;
    for statement in split_statements(&bundle.up_sql) {
        if statement.starts_with("CREATE TABLE #stage_before") {
            before_stage_ddl = Some(statement);
        }
    }
    let upserts_paths = sidecar_paths(&data_dir, &manifest, BundleRole::Upserts)?;

    Ok(DownPlan {
        kind,
        table,
        manifest,
        data_dir,
        keys: policy.key_columns.clone(),
        before_columns,
        upserts_columns,
        upserts_paths,
        inserted_keys,
        policy: soft_delete,
        restore_stmt,
        before_stage_ddl,
    })
}

/// Key-column indexes inside one sidecar's column list.
fn key_indexes(
    columns: &[String],
    keys: &[String],
    sidecar: &str,
) -> Result<Vec<usize>, ToolError> {
    keys.iter()
        .map(|key| {
            columns.iter().position(|c| c == key).ok_or_else(|| {
                ToolError::Validation(format!("bundle sidecar {sidecar} has no key column {key}"))
            })
        })
        .collect()
}

/// Set of key tokens present in the before-image sidecar, streamed in
/// bounded batches. The token is an in-memory comparison form only; it is
/// never reported.
fn before_key_set(
    data_dir: &Path,
    manifest: &BundleManifest,
    keys: &[String],
    before_columns: &[String],
) -> Result<HashSet<String>, ToolError> {
    let mut set = HashSet::new();
    if before_columns.is_empty() {
        return Ok(set);
    }
    let indexes = key_indexes(before_columns, keys, "before.parquet")?;
    for path in sidecar_paths(data_dir, manifest, BundleRole::Before)? {
        let mut reader = open_reader(&path, READ_BATCH_ROWS)?;
        for batch in reader.by_ref() {
            let batch: RecordBatch = batch.map_err(|e| {
                ToolError::Validation(format!("before-image sidecar read failed: {e}"))
            })?;
            for row in 0..batch.num_rows() {
                set.insert(key_token(&batch, &indexes, row)?);
            }
        }
    }
    Ok(set)
}

/// Keys of rows the up migration inserted: upsert keys absent from the
/// before image, streamed in bounded batches.
fn collect_inserted_keys(
    data_dir: &Path,
    manifest: &BundleManifest,
    keys: &[String],
    upserts_columns: &[String],
    before_keys: &HashSet<String>,
) -> Result<Vec<Vec<DbValue>>, ToolError> {
    let mut out = Vec::new();
    if upserts_columns.is_empty() {
        return Ok(out);
    }
    let indexes = key_indexes(upserts_columns, keys, "upserts.parquet")?;
    for path in sidecar_paths(data_dir, manifest, BundleRole::Upserts)? {
        let mut reader = open_reader(&path, READ_BATCH_ROWS)?;
        for batch in reader.by_ref() {
            let batch: RecordBatch = batch
                .map_err(|e| ToolError::Validation(format!("upserts sidecar read failed: {e}")))?;
            for row in 0..batch.num_rows() {
                if !before_keys.contains(&key_token(&batch, &indexes, row)?) {
                    let values = indexes
                        .iter()
                        .map(|&i| cell_value(batch.column(i), row))
                        .collect::<Result<Vec<DbValue>, ToolError>>()?;
                    out.push(values);
                }
            }
        }
    }
    Ok(out)
}

/// Deterministic comparison token of one row's key cells.
fn key_token(batch: &RecordBatch, indexes: &[usize], row: usize) -> Result<String, ToolError> {
    let mut token = String::new();
    for &index in indexes {
        token.push_str(&format!(
            "{:?}\u{1f}",
            cell_value(batch.column(index), row)?
        ));
    }
    Ok(token)
}

/// The append-only down history row of this attempt.
fn down_history_event(
    bundle: &MigrationBundle,
    cfg: &MigrationConfig,
    ctx: &RunContext,
    kind: DownKind,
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
        outcome: match kind {
            DownKind::Logical => "logical",
            DownKind::Exact => "succeeded",
        }
        .to_string(),
        author: cfg.default_author.clone(),
        started_at: ctx.started_at.clone(),
        finished_at: format_timestamp(unix_now().0),
        checksum_kind: checksum_kind.to_string(),
        checksum: bundle.checksum.clone(),
        inserted: 0,
        updated: ctx.counts.updated,
        soft_deleted: ctx.counts.soft_deleted,
    }
}
