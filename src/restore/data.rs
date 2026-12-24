//! Data-load phase of a restore: load each table's complete Parquet
//! snapshot into the tables this restore run just created.
//!
//! # Contract
//!
//! - Only tables **created by the current run** are loaded (fresh, empty
//!   tables); anything pre-existing or failed-to-create is skipped with a
//!   reason, never mixed into, and nothing is ever deleted.
//! - Only `complete` Parquet snapshots are loaded (`partial` is skipped);
//!   each file's SHA-256 is verified against the manifest before the
//!   table's transaction starts, and the streamed row count must match.
//! - FK ordering is made irrelevant: `NOCHECK CONSTRAINT ALL` before the
//!   load, `WITH CHECK CHECK CONSTRAINT ALL` after every table that had
//!   `NOCHECK` applied — loaded or failed — so constraints end re-validated
//!   and trusted and a failed load never leaves them switched off (covering
//!   self-referencing and cyclic FKs). A re-validation failure is reported
//!   for its table.
//! - Single-chunk tables load in ONE transaction on their own worker
//!   session, so a failure rolls back to empty. A table stored as several
//!   chunk files commits ONE TRANSACTION PER CHUNK (one transaction for
//!   50B rows is not viable): a mid-table failure rolls the failing chunk
//!   back and reports how many earlier chunks (rows) were already
//!   committed, so the table is known to be partially loaded.
//!   `IDENTITY_INSERT` is bracketed ON ... OFF around identity tables,
//!   also on failure.
//! - Bounded memory: rows stream in Parquet record batches and are
//!   inserted as chunks with bound parameters only —
//!   `max(1, min(1000, 2000 / columns))` rows per statement (SQL Server's
//!   2100-parameter and 1000-row VALUES limits). NULL cells are the
//!   literal `NULL`, never a bound parameter (a typed NVARCHAR NULL would
//!   be refused for binary columns); no SQL is ever built with literal
//!   row values.
//! - Concurrency: up to `sessions.len()` tables load at once, as
//!   concurrent futures over disjoint `&mut S` from the session slice
//!   (a shared work index; no `tokio::spawn` of generic sessions).
//!
//! Error messages name tables and columns only — never row values.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures::stream::{FuturesUnordered, StreamExt};

use crate::data::manifest::{SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot};
use crate::data::plan::is_rowversion;
use crate::data::snapshot::{TypedValue, open_table_rows, sha256_file};
use crate::db::{DbSession, DbValue, values_tuple};
use crate::description::{TableDescription, read_description};
use crate::error::ToolError;

/// Bound-parameter budget per INSERT statement (SQL Server caps at 2100).
const PARAM_BUDGET: usize = 2000;
/// Row-tuple budget per INSERT statement (SQL Server caps at 1000).
const ROW_BUDGET: usize = 1000;

/// Outcome of the data-load phase.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataLoadReport {
    /// Successfully loaded tables as `(qualified name, inserted rows)`.
    pub loaded: Vec<(String, u64)>,
    /// Skipped tables as `(qualified name, reason)`; nothing was inserted.
    pub skipped: Vec<(String, String)>,
    /// Failed tables as `(qualified name, error text)`; each rolled back.
    pub failed: Vec<(String, String)>,
}

/// One table scheduled for loading.
struct LoadItem {
    /// Qualified name `schema.name`.
    qn: String,
    schema: String,
    name: String,
    /// The manifest entry (re-opened later for the row stream).
    entry: TableSnapshot,
    /// Insertable columns (computed columns excluded), in order.
    insert_columns: Vec<String>,
    /// Whether the table has an identity column.
    identity: bool,
}

/// One worker's result for one table.
struct LoadOutcome {
    qn: String,
    result: Result<u64, String>,
    /// Whether `NOCHECK CONSTRAINT ALL` was applied to this table. The
    /// re-validation phase must cover exactly these tables, loaded or
    /// failed: a load that fails must not leave its constraints off.
    nocheck: bool,
}

/// Read and check a snapshot's `manifest.toml` (format version must be 1).
pub(crate) fn read_snapshot_manifest(path: &Path) -> Result<SnapshotManifest, ToolError> {
    let text = std::fs::read_to_string(path)?;
    let manifest: SnapshotManifest =
        toml::from_str(&text).map_err(|e| ToolError::Toml(e.to_string()))?;
    if manifest.snapshot_format_version != 1 {
        return Err(ToolError::Validation(format!(
            "unsupported snapshot format version {}",
            manifest.snapshot_format_version
        )));
    }
    Ok(manifest)
}

/// Load the complete snapshots of `created_tables` from the snapshot rooted
/// at `desc_dir`, up to `sessions.len()` tables concurrently (one session
/// per table, one transaction per table).
///
/// With `strict` the first data failure stops dispatching new tables
/// (in-flight tables still finish or roll back), constraints are
/// re-validated for the tables already loaded, and an [`Err`] naming the
/// first failed table is returned. Without `strict` failures are collected
/// in the report and the caller decides the exit code.
pub(crate) async fn load_table_data<S: DbSession>(
    sessions: &mut [S],
    desc_dir: &Path,
    created_tables: &[String],
    manifest: &SnapshotManifest,
    strict: bool,
) -> Result<DataLoadReport, ToolError> {
    if sessions.is_empty() {
        return Err(ToolError::Validation(
            "data load requires at least one database session".into(),
        ));
    }
    let set = read_description(desc_dir)?;
    let tables: HashMap<String, &TableDescription> = set
        .tables
        .iter()
        .map(|t| (format!("{}.{}", t.schema, t.name), t))
        .collect();

    // Classify every manifest entry before touching any session: a table
    // is only loadable when THIS run created it and its snapshot is
    // complete. Never mix restored rows into existing data.
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut items: Vec<LoadItem> = Vec::new();
    for entry in &manifest.tables {
        if items.iter().any(|i| i.qn == entry.table) {
            continue; // duplicate manifest entry; the first one wins
        }
        let Some(desc) = tables.get(&entry.table) else {
            skipped.push((entry.table.clone(), "no table description".into()));
            continue;
        };
        if !created_tables.contains(&entry.table) {
            skipped.push((
                entry.table.clone(),
                "table not created by this restore run".into(),
            ));
            continue;
        }
        if entry.mode != SnapshotMode::Complete {
            skipped.push((entry.table.clone(), "partial snapshot (not loaded)".into()));
            continue;
        }
        if entry.format != SnapshotFormat::Parquet {
            skipped.push((
                entry.table.clone(),
                "unsupported snapshot mode/format pair".into(),
            ));
            continue;
        }
        let insert_columns: Vec<String> = desc
            .columns
            .iter()
            // Computed and rowversion (`timestamp`) columns are generated
            // by the server and must never be inserted (error 273);
            // identity columns stay insertable (IDENTITY_INSERT brackets
            // them). Snapshot cells match by name, so an excluded column
            // is simply never expected from the file.
            .filter(|c| c.computed.is_none() && !is_rowversion(c))
            .map(|c| c.name.clone())
            .collect();
        if insert_columns.is_empty() {
            skipped.push((entry.table.clone(), "no insertable columns".into()));
            continue;
        }
        items.push(LoadItem {
            qn: entry.table.clone(),
            schema: desc.schema.clone(),
            name: desc.name.clone(),
            entry: entry.clone(),
            identity: desc.columns.iter().any(|c| c.identity.is_some()),
            insert_columns,
        });
    }

    // Read plan: which files each table streams, shown by the dashboard
    // as real row totals and chunk counters.
    let progress = crate::progress::current();
    let stage = progress.stage("Loading table data", "rows");
    let bars: Vec<crate::progress::Task> = items
        .iter()
        .map(|i| {
            let bar = stage.task(&i.qn, Some(i.entry.row_count));
            bar.set_chunk(0, i.entry.data_files().len() as u32);
            bar
        })
        .collect();
    for (qn, reason) in &skipped {
        stage.task(qn, Some(0)).skip(reason);
    }

    // Work queue: concurrent futures over disjoint `&mut S`, one worker per
    // session, pulling tables from a shared index.
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let mut workers = FuturesUnordered::new();
    for session in sessions.iter_mut() {
        workers.push(load_worker(
            session, desc_dir, &items, &bars, &next, &stop, strict,
        ));
    }
    let mut results: HashMap<String, Result<u64, String>> = HashMap::new();
    let mut nocheck: HashMap<String, bool> = HashMap::new();
    while let Some(batch) = workers.next().await {
        for outcome in batch {
            nocheck.insert(outcome.qn.clone(), outcome.nocheck);
            results.insert(outcome.qn, outcome.result);
        }
    }
    drop(workers);

    // Assemble the report in manifest order for deterministic output.
    let mut loaded: Vec<(String, u64)> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for entry in &manifest.tables {
        let Some(item) = items.iter().find(|i| i.qn == entry.table) else {
            continue;
        };
        match results.get(&item.qn) {
            Some(Ok(rows)) => loaded.push((item.qn.clone(), *rows)),
            Some(Err(e)) => failed.push((item.qn.clone(), e.clone())),
            // Never dispatched (a strict run stopped early): the caller
            // gets an Err below, so no report entry is needed.
            None => {}
        }
    }

    // Re-validate constraints (trusted again) for every table that had
    // NOCHECK applied this run — loaded or failed: a failed load must not
    // leave its constraints switched off. `WITH CHECK` re-scans the rows
    // actually present, so a violation is reported for its table, never
    // hidden and never blindly marked trusted.
    let Some(session) = sessions.first_mut() else {
        return Err(ToolError::Validation(
            "data load requires at least one database session".into(),
        ));
    };
    for entry in &manifest.tables {
        let Some(item) = items.iter().find(|i| i.qn == entry.table) else {
            continue;
        };
        if !nocheck.get(&item.qn).copied().unwrap_or(false) {
            continue;
        }
        let sql = format!(
            "ALTER TABLE [{}].[{}] WITH CHECK CHECK CONSTRAINT ALL",
            item.schema, item.name
        );
        if let Err(e) = session.execute(&sql, &[]).await {
            failed.push((
                item.qn.clone(),
                format!("constraint re-validation failed: {e}"),
            ));
        }
    }

    stage.set_detail(&format!(
        "{} loaded, {} skipped, {} failed",
        loaded.len(),
        skipped.len(),
        failed.len()
    ));
    if failed.is_empty() {
        stage.finish();
    } else {
        stage.fail();
    }
    if strict && !failed.is_empty() {
        let (qn, reason) = &failed[0];
        return Err(ToolError::Db(format!(
            "data load failed for {qn}: {reason}"
        )));
    }
    Ok(DataLoadReport {
        loaded,
        skipped,
        failed,
    })
}

/// One worker's loop: pull tables from the shared index and load them on
/// `session`, one table (and one transaction) at a time. In strict mode the
/// first failure stops further dispatching; in-flight tables still finish.
async fn load_worker<'a, S: DbSession>(
    session: &'a mut S,
    desc_dir: &'a Path,
    items: &'a [LoadItem],
    bars: &'a [crate::progress::Task],
    next: &'a AtomicUsize,
    stop: &'a AtomicBool,
    strict: bool,
) -> Vec<LoadOutcome> {
    let mut out = Vec::new();
    loop {
        if strict && stop.load(Ordering::Relaxed) {
            break;
        }
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(item) = items.get(index) else {
            break;
        };
        let bar = &bars[index];
        bar.start();
        let mut nocheck = false;
        let result = load_one(session, desc_dir, item, bar, &mut nocheck).await;
        match &result {
            Ok(_) => bar.finish(),
            Err(e) => bar.fail(&e.to_string()),
        }
        if result.is_err() && strict {
            stop.store(true, Ordering::Relaxed);
        }
        out.push(LoadOutcome {
            qn: item.qn.clone(),
            result: result.map_err(|e| e.to_string()),
            nocheck,
        });
    }
    out
}

/// Load one table on its worker session: verify every data file's digest
/// first (fail closed before touching the database), then `NOCHECK
/// CONSTRAINT ALL` and the insert phase. A single-chunk table runs in one
/// transaction (all-or-nothing); a chunked table commits per chunk file.
/// `nocheck` is set once the `NOCHECK` statement has been applied, so the
/// caller re-validates exactly the tables whose constraints were switched
/// off, whatever the load outcome.
async fn load_one<S: DbSession>(
    session: &mut S,
    desc_dir: &Path,
    item: &LoadItem,
    bar: &crate::progress::Task,
    nocheck: &mut bool,
) -> Result<u64, ToolError> {
    // Fail closed before touching the database: every data file (one per
    // chunk) must exist under the snapshot root and match its digest.
    let files = item.entry.data_files();
    for file in &files {
        let path = safe_join(desc_dir, &file.path)?;
        let digest = sha256_file(&path)
            .map_err(|e| ToolError::Validation(format!("data file unreadable: {e}")))?;
        if digest != file.sha256 {
            return Err(ToolError::Validation(
                "SHA-256 mismatch against the manifest".into(),
            ));
        }
    }

    let table_sql = format!("[{}].[{}]", item.schema, item.name);
    session
        .execute(
            &format!("ALTER TABLE {table_sql} NOCHECK CONSTRAINT ALL"),
            &[],
        )
        .await?;
    *nocheck = true;
    if item.identity {
        session
            .execute_batch(&format!("SET IDENTITY_INSERT {table_sql} ON"))
            .await?;
    }
    let mut committed: u64 = 0;
    let loaded: Result<u64, ToolError> = if files.len() > 1 {
        load_committed_per_chunk(
            session,
            desc_dir,
            item,
            &table_sql,
            &files,
            bar,
            &mut committed,
        )
        .await
    } else {
        load_single_transaction(session, desc_dir, item, &table_sql, bar).await
    };
    if !item.identity {
        return loaded;
    }
    // OFF also on failure; a failed load error wins over a failed OFF.
    match (
        loaded,
        session
            .execute_batch(&format!("SET IDENTITY_INSERT {table_sql} OFF"))
            .await,
    ) {
        (Ok(total), Ok(_)) => Ok(total),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
    }
}

/// Single-chunk load: one transaction holding the whole table, so a failure
/// rolls back to empty.
async fn load_single_transaction<S: DbSession>(
    session: &mut S,
    desc_dir: &Path,
    item: &LoadItem,
    table_sql: &str,
    bar: &crate::progress::Task,
) -> Result<u64, ToolError> {
    session.begin().await?;
    match stream_insert(session, desc_dir, item, &item.entry, table_sql, bar).await {
        Ok(total) => match session.commit().await {
            Ok(()) => Ok(total),
            Err(e) => {
                let _ = session.rollback().await;
                Err(e)
            }
        },
        Err(e) => {
            let _ = session.rollback().await;
            Err(e)
        }
    }
}

/// Chunked load: one transaction per chunk file, committing each chunk as
/// it completes. A failing chunk rolls back to that chunk's start and
/// returns an error naming the committed prefix (earlier chunks stay
/// committed; the table is partially loaded and the message says so).
async fn load_committed_per_chunk<S: DbSession>(
    session: &mut S,
    desc_dir: &Path,
    item: &LoadItem,
    table_sql: &str,
    files: &[crate::data::manifest::DataFile],
    bar: &crate::progress::Task,
    committed: &mut u64,
) -> Result<u64, ToolError> {
    let chunks = files.len() as u32;
    for (index, file) in files.iter().enumerate() {
        bar.set_chunk(index as u32 + 1, chunks);
        // One-chunk view of this file: same validation, but the streamed
        // row count is checked against the chunk's own row count.
        let entry = file_entry(item, file);
        session.begin().await?;
        let outcome = stream_insert(session, desc_dir, item, &entry, table_sql, bar).await;
        let inserted = match outcome {
            Ok(rows) => rows,
            Err(e) => {
                let _ = session.rollback().await;
                return Err(partial_failure(index, chunks, *committed, e));
            }
        };
        match session.commit().await {
            Ok(()) => *committed += inserted,
            Err(e) => {
                let _ = session.rollback().await;
                return Err(partial_failure(index, chunks, *committed, e));
            }
        }
    }
    Ok(*committed)
}

/// Single-file manifest view of one chunk: same fields, `path`/`row_count`
/// describing only this file.
fn file_entry(item: &LoadItem, file: &crate::data::manifest::DataFile) -> TableSnapshot {
    TableSnapshot {
        table: item.qn.clone(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        path: file.path.clone(),
        row_count: file.row_count,
        sha256: file.sha256.clone(),
        provenance: None,
        files: Vec::new(),
    }
}

/// Error for a chunk that failed after earlier chunks had already been
/// committed. Never row values: counts and the underlying reason only.
fn partial_failure(index: usize, chunks: u32, committed_rows: u64, cause: ToolError) -> ToolError {
    let chunk_no = index + 1;
    ToolError::Db(format!(
        "chunk {chunk_no}/{chunks} failed and was rolled back; {committed_rows} row(s) in earlier          committed chunk(s) are already loaded (the table is partially loaded): {cause}"
    ))
}

/// Stream the snapshot rows and insert them in bound-parameter chunks.
/// A whole file is never in memory.
async fn stream_insert<S: DbSession>(
    session: &mut S,
    desc_dir: &Path,
    item: &LoadItem,
    entry: &TableSnapshot,
    table_sql: &str,
    bar: &crate::progress::Task,
) -> Result<u64, ToolError> {
    let ncols = item.insert_columns.len();
    let rows_per_stmt = rows_per_statement(ncols);
    let column_list = item
        .insert_columns
        .iter()
        .map(|c| format!("[{c}]"))
        .collect::<Vec<_>>()
        .join(", ");
    // Snapshot cells match columns by name, so a reordered or partly
    // missing file is an error, never a silently wrong insert.
    let slot: HashMap<&str, usize> = item
        .insert_columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.as_str(), i))
        .collect();

    let mut rows = open_table_rows(desc_dir, entry)?;
    let mut total: u64 = 0;
    let mut chunk: Vec<Vec<DbValue>> = Vec::with_capacity(rows_per_stmt);
    for row in rows.by_ref() {
        let row = row?;
        let mut params = vec![DbValue::Null; ncols];
        let mut filled = vec![false; ncols];
        for (name, value) in &row.values {
            if let Some(&i) = slot.get(name.as_str()) {
                params[i] = db_value(value);
                filled[i] = true;
            }
        }
        if let Some(missing) = filled.iter().position(|f| !*f) {
            return Err(ToolError::Validation(format!(
                "column {} missing from the snapshot",
                item.insert_columns[missing]
            )));
        }
        chunk.push(params);
        total += 1;
        if chunk.len() >= rows_per_stmt {
            flush_chunk(session, table_sql, &column_list, &chunk).await?;
            bar.inc(chunk.len() as u64);
            chunk.clear();
        }
    }
    if total != entry.row_count {
        return Err(ToolError::Validation(format!(
            "streamed {total} rows, the manifest declares {}",
            entry.row_count
        )));
    }
    if !chunk.is_empty() {
        flush_chunk(session, table_sql, &column_list, &chunk).await?;
        bar.inc(chunk.len() as u64);
    }
    Ok(total)
}

/// Execute one multi-row INSERT with bound parameters only. NULL cells are
/// the literal `NULL` (a bound NULL is a typed NVARCHAR parameter, which
/// SQL Server refuses to convert to binary); every other cell is one bound
/// parameter, so the parameter list holds exactly the non-null values, in
/// row order.
async fn flush_chunk<S: DbSession>(
    session: &mut S,
    table_sql: &str,
    column_list: &str,
    chunk: &[Vec<DbValue>],
) -> Result<(), ToolError> {
    let mut tuples = Vec::with_capacity(chunk.len());
    let mut params = Vec::new();
    let mut next_param = 1usize;
    for row in chunk {
        tuples.push(values_tuple(row, &mut next_param));
        params.extend(
            row.iter()
                .filter(|value| !matches!(value, DbValue::Null))
                .cloned(),
        );
    }
    let sql = format!(
        "INSERT INTO {table_sql} ({column_list}) VALUES {}",
        tuples.join(", ")
    );
    session.execute(&sql, &params).await?;
    Ok(())
}

/// Rows per INSERT statement: SQL Server caps a statement at 2100 bound
/// parameters and a VALUES list at 1000 row tuples. `columns` is >= 1.
fn rows_per_statement(columns: usize) -> usize {
    (PARAM_BUDGET / columns).clamp(1, ROW_BUDGET)
}

/// One snapshot cell as a bound parameter value.
fn db_value(value: &TypedValue) -> DbValue {
    match value {
        TypedValue::Null => DbValue::Null,
        TypedValue::Bool(b) => DbValue::Bool(*b),
        TypedValue::Int(n) => DbValue::I64(*n),
        TypedValue::Float(f) => DbValue::F64(*f),
        TypedValue::Text(s) => DbValue::Text(s.clone()),
        TypedValue::Bytes(b) => DbValue::Bytes(b.clone()),
    }
}

/// Resolve a manifest-relative data path, rejecting escapes from the root.
fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, ToolError> {
    let p = Path::new(rel);
    if rel.is_empty() || p.is_absolute() {
        return Err(ToolError::PathEscape(format!(
            "invalid data file path {rel}"
        )));
    }
    if p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(ToolError::PathEscape(format!(
            "data file path escapes root: {rel}"
        )));
    }
    Ok(root.join(p))
}
