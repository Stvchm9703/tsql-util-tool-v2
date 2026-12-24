//! Live SQL Server backup: catalog extraction into a [`DescriptionSet`] and
//! complete, validated Parquet snapshots published atomically.

mod extract;
mod parquet;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use std::collections::HashMap;

use futures::{StreamExt, stream::FuturesUnordered};
use serde::Serialize;

use crate::data::chunk_plan::{ChunkPlan, DEFAULT_CHUNK_ROWS, chunk_rel_path, single_rel_path};
use crate::data::manifest::{DataFile, combined_digest};
use crate::data::{SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot};
use crate::db::{DbSession, DbValue};
use crate::description::{Column, DescriptionSet, Engine, write_description};
use crate::error::ToolError;
use crate::sql::format::format_sql_or_original;
use crate::table_filter::TableFilter;

pub use extract::extract_descriptions;

/// Options of [`backup_database`].
#[derive(Debug, Clone)]
pub struct BackupOptions {
    /// Description-only backup: no data files and no `manifest.toml`.
    pub skip_data: bool,
    /// Dump only tables whose `schema.name` or bare name starts with this
    /// prefix (case-insensitive); empty selects every table.
    pub table_prefix: String,
    /// Skip the data of tables matching any of these patterns: a
    /// case-insensitive glob (`dbo.Log*`, `*_bk_*`) or, with the `re:`
    /// prefix, a regex (see [`crate::table_filter`]). Applied after
    /// `table_prefix`; the description tree still covers every table.
    pub exclude_tables: Vec<String>,
    /// Also write formatted `.sql` sidecars under `<dest>/sql/`.
    pub emit_sql: bool,
    /// Database name of the backup (recorded with the backup run).
    pub db_name: String,
    /// Number of parallel table-pull workers; matches `sessions.len()`
    /// (one connection per worker). `1` dumps tables sequentially on the
    /// catalog session; the catalog itself always uses `sessions[0]`.
    pub jobs: usize,
    /// Maximum rows per data file; a larger table is split into ordered
    /// chunk files (`data/<schema>.<table>.part00001.parquet`, ...). `0`
    /// writes one file per table regardless of size. See
    /// [`DEFAULT_CHUNK_ROWS`].
    pub chunk_rows: u64,
}

impl BackupOptions {
    /// Default rows per chunk file for callers that do not choose one.
    pub const DEFAULT_CHUNK_ROWS: u64 = DEFAULT_CHUNK_ROWS;
}

/// One table selected for data dump.
struct TableTask {
    label: String,
    /// `data/<schema>.<table>`: the chunk/file name stem under the root.
    base: String,
    /// Catalog column descriptions: the names for the Parquet header and
    /// the types for the money conversion in [`select_sql`].
    columns: Vec<Column>,
    sql: String,
}

/// Tables of `set` selected by the prefix and exclude options.
fn select_tables(
    set: &DescriptionSet,
    opts: &BackupOptions,
    exclude: &TableFilter,
) -> Vec<TableTask> {
    set.tables
        .iter()
        .filter(|t| matches_table_prefix(&opts.table_prefix, &t.schema, &t.name))
        .filter(|t| !exclude.is_excluded(&t.schema, &t.name))
        .map(|t| TableTask {
            label: format!("{}.{}", t.schema, t.name),
            base: format!(
                "data/{}.{}",
                crate::description::safe_file_component(&t.schema),
                crate::description::safe_file_component(&t.name)
            ),
            sql: select_sql(&t.schema, &t.name, &t.columns),
            columns: t.columns.clone(),
        })
        .collect()
}

/// Row counts per `schema.name` from the partition metadata: instant (no
/// table scan), exact enough to size a chunk plan. Best effort: any
/// failure or unexpected answer yields an empty map and the plan simply
/// shows unknown sizes.
async fn estimate_row_counts<S: DbSession>(session: &mut S) -> HashMap<String, u64> {
    const SQL: &str = "SELECT s.name AS schema_name, t.name AS table_name, \
        SUM(p.row_count) AS est_rows \
        FROM sys.dm_db_partition_stats p \
        JOIN sys.tables t ON t.object_id = p.object_id \
        JOIN sys.schemas s ON s.schema_id = t.schema_id \
        WHERE p.index_id IN (0, 1) GROUP BY s.name, t.name";
    let Ok(rows) = session.query(SQL, &[]).await else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for row in rows {
        let (Some(DbValue::Text(schema)), Some(DbValue::Text(table))) =
            (row.get("schema_name"), row.get("table_name"))
        else {
            continue;
        };
        let rows = match row.get("est_rows") {
            Some(DbValue::I64(n)) => u64::try_from(*n).unwrap_or(0),
            Some(DbValue::Decimal(s)) => s.parse().unwrap_or(0),
            _ => continue,
        };
        out.insert(format!("{schema}.{table}"), rows);
    }
    out
}

/// Plan the chunking of a backup without writing anything: read the
/// catalog on the first session, pick the tables the options select, and
/// size each one (row estimate -> number of chunk files).
pub async fn plan_backup<S: DbSession>(
    sessions: &mut [S],
    opts: &BackupOptions,
) -> Result<ChunkPlan, ToolError> {
    let Some(catalog) = sessions.first_mut() else {
        return Err(ToolError::Validation(
            "backup requires at least one database session".into(),
        ));
    };
    let exclude = TableFilter::new(&opts.exclude_tables)?;
    let set = extract_descriptions(&mut *catalog).await?;
    let tasks = select_tables(&set, opts, &exclude);
    Ok(build_plan(catalog, &tasks, opts.chunk_rows).await)
}

async fn build_plan<S: DbSession>(
    session: &mut S,
    tasks: &[TableTask],
    chunk_rows: u64,
) -> ChunkPlan {
    let estimates = estimate_row_counts(session).await;
    ChunkPlan::new(
        chunk_rows,
        tasks
            .iter()
            .map(|t| (t.label.clone(), estimates.get(&t.label).copied())),
    )
}

/// Back up the live database behind `sessions[0]` (the catalog session)
/// into `dest`; `sessions.len()` equals [`BackupOptions::jobs`].
///
/// The canonical TOML description tree is written first. Before any table
/// is streamed a chunk plan is made ([`plan_backup`]): estimated rows per
/// table give the progress totals, and with [`BackupOptions::chunk_rows`]
/// set a table larger than that is split into ordered chunk files, each
/// validated on its own and listed under the table's manifest entry. Unless
/// [`BackupOptions::skip_data`] is set, every selected table is then
/// streamed to `<dest>/data/<schema>.<table>.parquet` through a temp
/// file, validated (row count + SHA-256), renamed into place, and
/// recorded as a `complete` manifest entry. Table data is pulled
/// concurrently: up to `sessions.len()` tables stream at a time, one per
/// session, each session taking the next pending table from a shared
/// work queue; a single session reproduces the old sequential dump
/// exactly. Before anything is created or the catalog is read, a
/// destination that already holds a backup (a `manifest.toml` or a
/// non-empty `data/`) is refused, so an existing backup is never
/// damaged; an existing but empty destination proceeds. Text values
/// the driver decoded with replacement characters (U+FFFD) are counted
/// per table and reported through a progress warning that never
/// includes a value. The manifest is written — atomically, after a
/// temp+rename —
/// only after ALL selected tables succeeded, so an interrupted or failed
/// backup leaves no complete manifest behind. With
/// [`BackupOptions::emit_sql`] each object's definition is additionally
/// exported as a formatted `<dest>/sql/<schema>.<name>.sql` sidecar; the
/// description TOML always keeps the raw SQL text.
///
/// NOTE: parallel connections do not give one point-in-time snapshot;
/// neither did the sequential backup (no snapshot transaction is
/// taken). The guarantee is unchanged, and the manifest records
/// `consistency = "per-table"`.
pub async fn backup_database<S: DbSession>(
    sessions: &mut [S],
    dest: &Path,
    opts: &BackupOptions,
) -> Result<SnapshotManifest, ToolError> {
    // Refuse a destination that already holds a backup before anything
    // is created or the catalog is read: a complete manifest or any data
    // file means writing here could damage an existing backup. An
    // existing but empty destination (with or without an empty `data/`)
    // proceeds as before. `skip_data` runs get the same guard.
    let holds_backup = dest.join("manifest.toml").exists()
        || fs::read_dir(dest.join("data"))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
    if holds_backup {
        return Err(ToolError::Validation(format!(
            "{} already holds a backup; move it away or choose another destination",
            dest.display()
        )));
    }
    let Some(catalog) = sessions.first_mut() else {
        return Err(ToolError::Validation(
            "backup requires at least one database session".into(),
        ));
    };
    let exclude = TableFilter::new(&opts.exclude_tables)?;
    fs::create_dir_all(dest)?;
    let progress = crate::progress::current();
    let catalog_step = progress.step("Reading catalog", "");
    let set = match extract_descriptions(&mut *catalog).await {
        Ok(set) => set,
        Err(e) => {
            catalog_step.fail(&e.to_string());
            return Err(e);
        }
    };
    catalog_step.finish();
    // The description tree is the canonical record; raw SQL bodies are kept
    // byte-for-byte by the writer.
    write_description(dest, &set)?;
    let engine = set.engine()?;

    if opts.emit_sql {
        emit_sql_sidecars(dest, &set, &engine)?;
    }

    let meta = set.meta.clone().unwrap_or_default();
    let mut manifest = SnapshotManifest {
        snapshot_format_version: 1,
        engine: meta.engine.clone(),
        dialect: meta.dialect.clone(),
        tables: Vec::new(),
    };

    if opts.skip_data {
        // Descriptions only: no data files and no complete manifest entries.
        return Ok(manifest);
    }

    fs::create_dir_all(dest.join("data"))?;

    // Work queue in description order: each worker records its result into
    // the slot of the table it pulled, so the manifest ends up identical
    // to a sequential run regardless of completion order.
    let tasks = select_tables(&set, opts, &exclude);

    // Plan first: size every table (rows -> chunk files) so the dashboard
    // has real totals and each table knows its expected chunk count.
    let plan = build_plan(&mut *catalog, &tasks, opts.chunk_rows).await;

    #[derive(Debug)]
    struct WorkState {
        next: usize,
        first_err: Option<ToolError>,
        results: Vec<Option<TableSnapshot>>,
    }
    let shared = Arc::new(Mutex::new(WorkState {
        next: 0,
        first_err: None,
        results: vec![None; tasks.len()],
    }));

    // Concurrency model: concurrent futures over disjoint `&mut S`
    // borrowed from the slice (FuturesUnordered + a shared next-table
    // index). The sessions are never `tokio::spawn`ed: native
    // async-fn-in-trait futures of a generic `S` are not provably `Send`,
    // and everything here is polled on the current task.
    // NOTE (unchanged guarantee): parallel connections give no single
    // point-in-time snapshot; neither did the sequential backup (no
    // snapshot transaction is taken).
    let stage = progress.stage("Dumping table data", "rows");
    let bars: Vec<crate::progress::Task> = plan
        .tables
        .iter()
        .map(|t| stage.task(&t.table, t.rows))
        .collect();
    let mut workers = FuturesUnordered::new();
    for session in sessions.iter_mut().take(opts.jobs.max(1)) {
        let shared = Arc::clone(&shared);
        let tasks = &tasks;
        let bars = &bars;
        let plan = &plan;
        let chunk_rows = opts.chunk_rows;
        workers.push(async move {
            loop {
                // Fail-fast: stop dispatching the moment a table failed.
                let index = {
                    let mut g = shared.lock().expect("backup work queue");
                    if g.first_err.is_some() || g.next >= tasks.len() {
                        break;
                    }
                    let index = g.next;
                    g.next += 1;
                    index
                };
                let task = &tasks[index];
                let bar = &bars[index];
                let expected_chunks = plan.tables[index].chunks.unwrap_or(1).max(1);
                bar.start();
                let base_path = dest.join(&task.base);
                let column_names: Vec<String> =
                    task.columns.iter().map(|c| c.name.clone()).collect();
                // Bounded streaming is per table: at most one BATCH_ROWS
                // buffer per in-flight table, so peak memory stays
                // proportional to the number of workers.
                let mut stream = session.stream_rows(&task.sql);
                let dumped = parquet::write_table_parquet(
                    &task.label,
                    &column_names,
                    &base_path,
                    chunk_rows,
                    &mut stream,
                    &|i| {
                        // The estimate can be stale: never show chunk 7/5.
                        let of = expected_chunks.max(i as u64);
                        bar.set_chunk(i as u32, of as u32);
                    },
                    &|n| bar.inc(n),
                )
                .await;
                let outcome: Result<TableSnapshot, ToolError> = match dumped {
                    Ok(chunks) => {
                        // One warning per table whose text was decoded with
                        // replacement characters: the count is rows, never
                        // occurrences, and the warning never names a value.
                        let lossy: u64 = chunks.iter().map(|c| c.lossy_values).sum();
                        if lossy > 0 {
                            crate::progress::current().warn(&format!(
                                "{}: {lossy} value(s) contained invalid text and were replaced",
                                task.label
                            ));
                        }
                        publish_chunks(dest, task, chunks)
                    }
                    Err(e) => Err(e),
                };
                match &outcome {
                    Ok(entry) => {
                        bar.set_total(entry.row_count);
                        bar.set_chunk(
                            entry.data_files().len() as u32,
                            entry.data_files().len() as u32,
                        );
                        bar.finish();
                    }
                    Err(e) => bar.fail(&e.to_string()),
                }
                let mut g = shared.lock().expect("backup work queue");
                match outcome {
                    Ok(entry) => g.results[index] = Some(entry),
                    Err(e) => {
                        if g.first_err.is_none() {
                            g.first_err = Some(e);
                        }
                    }
                }
                if g.first_err.is_some() {
                    break;
                }
            }
        });
    }
    while workers.next().await.is_some() {}
    drop(workers);

    let state = Arc::try_unwrap(shared)
        .expect("all backup workers finished")
        .into_inner()
        .expect("backup work queue");

    if let Some(err) = state.first_err {
        // Fail-fast: write no manifest and remove every temp file of this
        // run; without a manifest no partial backup is published.
        stage.fail();
        remove_tmp_files(dest);
        return Err(err);
    }
    stage.set_detail(&format!(
        "{} tables, {} rows",
        state.results.len(),
        crate::progress::fmt_int(
            state
                .results
                .iter()
                .flatten()
                .map(|e| e.row_count)
                .sum::<u64>()
        )
    ));
    stage.finish();

    // Description order again: slot `i` belongs to task `i`.
    manifest.tables = state
        .results
        .into_iter()
        .map(|slot| slot.expect("every pulled table completed"))
        .collect();

    write_manifest(dest, &manifest)?;
    Ok(manifest)
}

/// Rename a table's finished chunk temp files into place and describe them
/// as one manifest entry. One chunk keeps the classic single-file layout
/// (`<base>.parquet`, no `files` list); several chunks are published as
/// `<base>.partNNNNN.parquet` and listed in order, with the table digest
/// folded from the chunk digests.
fn publish_chunks(
    dest: &Path,
    task: &TableTask,
    chunks: Vec<parquet::WrittenChunk>,
) -> Result<TableSnapshot, ToolError> {
    let chunked = chunks.len() > 1;
    let mut files: Vec<DataFile> = Vec::with_capacity(chunks.len());
    for (i, chunk) in chunks.iter().enumerate() {
        let rel = if chunked {
            chunk_rel_path(&task.base, i + 1)
        } else {
            single_rel_path(&task.base)
        };
        // Flush the finished chunk to disk before it takes its final
        // name: the published file must not beat its data to disk.
        sync_file(&chunk.tmp_path)?;
        fs::rename(&chunk.tmp_path, dest.join(&rel))?;
        files.push(DataFile {
            path: rel,
            row_count: chunk.rows,
            sha256: chunk.sha256.clone(),
        });
    }
    let row_count = files.iter().map(|f| f.row_count).sum();
    if !chunked {
        let only = files.remove(0);
        return Ok(TableSnapshot {
            table: task.label.clone(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            path: only.path,
            row_count,
            sha256: only.sha256,
            provenance: None,
            files: Vec::new(),
        });
    }
    Ok(TableSnapshot {
        table: task.label.clone(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        path: files[0].path.clone(),
        row_count,
        sha256: combined_digest(&files),
        provenance: None,
        files,
    })
}

/// Remove every temp file of a failed run: `data/*.tmp` plus a stale
/// manifest temp. Never panics on missing directories.
fn remove_tmp_files(dest: &Path) {
    let _ = fs::remove_file(dest.join("manifest.toml.tmp"));
    let Ok(entries) = fs::read_dir(dest.join("data")) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "tmp") {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Flush one finished file to stable storage before it is published or
/// relied on. The file is opened for writing without truncating it:
/// Windows cannot flush a read-only handle.
pub(crate) fn sync_file(path: &Path) -> Result<(), ToolError> {
    fs::OpenOptions::new().write(true).open(path)?.sync_all()?;
    Ok(())
}

/// Write `manifest.toml` atomically: content to a temp file, then rename.
fn write_manifest(dest: &Path, manifest: &SnapshotManifest) -> Result<(), ToolError> {
    /// Serialized manifest document; `consistency` records that tables were
    /// dumped per-table, not inside one snapshot transaction.
    #[derive(Serialize)]
    struct ManifestDoc {
        snapshot_format_version: u32,
        engine: String,
        dialect: String,
        consistency: String,
        tables: Vec<TableSnapshot>,
    }

    let doc = ManifestDoc {
        snapshot_format_version: manifest.snapshot_format_version,
        engine: manifest.engine.clone(),
        dialect: manifest.dialect.clone(),
        consistency: "per-table".to_string(),
        tables: manifest.tables.clone(),
    };
    let text = toml::to_string(&doc).map_err(|e| ToolError::Toml(e.to_string()))?;
    let tmp = dest.join("manifest.toml.tmp");
    fs::write(&tmp, text)?;
    // Flush the manifest before it takes its final name: a backup whose
    // manifest is on disk must have a manifest that survives a crash.
    sync_file(&tmp)?;
    fs::rename(&tmp, dest.join("manifest.toml"))?;
    Ok(())
}

/// Export every module body (views, procedures, functions) as a formatted
/// `.sql` sidecar. On formatter failure the file keeps the entire raw
/// definition and a warning goes to stderr; the TOML always keeps raw SQL.
fn emit_sql_sidecars(dest: &Path, set: &DescriptionSet, engine: &Engine) -> Result<(), ToolError> {
    let sql_dir = dest.join("sql");
    fs::create_dir_all(&sql_dir)?;
    let objects: Vec<(&str, &str, &str)> = set
        .views
        .iter()
        .map(|v| (v.schema.as_str(), v.name.as_str(), v.body.as_str()))
        .chain(
            set.procedures
                .iter()
                .map(|p| (p.schema.as_str(), p.name.as_str(), p.body.as_str())),
        )
        .chain(
            set.functions
                .iter()
                .map(|f| (f.schema.as_str(), f.name.as_str(), f.body.as_str())),
        )
        .collect();
    let progress = crate::progress::current();
    let step = progress.step("Writing SQL sidecars", "objects");
    step.set_total(objects.len() as u64);
    for (schema, name, body) in objects {
        let formatted = format_sql_or_original(body, engine)?;
        if let Some(warning) = &formatted.warning {
            progress.warn(&format!("{schema}.{name}: {warning}"));
        }
        fs::write(
            sql_dir.join(format!(
                "{}.{}.sql",
                crate::description::safe_file_component(schema),
                crate::description::safe_file_component(name)
            )),
            &formatted.sql,
        )?;
        step.inc(1);
    }
    step.finish();
    Ok(())
}

/// Case-insensitive prefix filter matching `schema.name` or the bare name.
fn matches_table_prefix(prefix: &str, schema: &str, name: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let p = prefix.to_ascii_lowercase();
    if name.to_ascii_lowercase().starts_with(&p) {
        return true;
    }
    format!("{schema}.{name}")
        .to_ascii_lowercase()
        .starts_with(&p)
}

/// Bracket-quote one identifier; `]` is escaped as `]]`.
fn quote_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Money and smallmoney columns: read as exact decimals, not through the
/// driver's approximate `f64` money representation.
fn is_money(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    t == "money" || t == "smallmoney"
}

/// Read-only column selection for one table. Money and smallmoney columns
/// are converted server-side to `decimal(19,4)` so they arrive as exact
/// decimals instead of the driver's `f64` approximation.
fn select_sql(schema: &str, name: &str, columns: &[Column]) -> String {
    let list = columns
        .iter()
        .map(|c| {
            let ident = quote_ident(&c.name);
            if is_money(&c.data_type) {
                format!("CONVERT(decimal(19,4), {ident}) AS {ident}")
            } else {
                ident
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT {list} FROM {}.{}",
        quote_ident(schema),
        quote_ident(name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A catalog column description with just name and type.
    fn column(name: &str, data_type: &str) -> Column {
        Column {
            name: name.into(),
            data_type: data_type.into(),
            ..Column::default()
        }
    }

    #[test]
    fn money_columns_are_selected_as_exact_decimals() {
        let sql = select_sql("dbo", "t", &[column("amount", "money"), column("n", "int")]);
        assert_eq!(
            sql,
            "SELECT CONVERT(decimal(19,4), [amount]) AS [amount], [n] FROM [dbo].[t]"
        );
    }

    #[test]
    fn smallmoney_is_converted_and_other_types_stay_plain() {
        let sql = select_sql(
            "s",
            "t",
            &[
                column("price", "SMALLMONEY"),
                column("qty", "int"),
                column("note", "nvarchar(50)"),
            ],
        );
        assert_eq!(
            sql,
            "SELECT CONVERT(decimal(19,4), [price]) AS [price], [qty], [note] FROM [s].[t]"
        );
    }
}
