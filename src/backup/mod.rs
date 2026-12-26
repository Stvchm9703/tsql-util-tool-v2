//! Live SQL Server backup: catalog extraction into a [`DescriptionSet`] and
//! complete, validated Parquet snapshots published atomically.

mod db_snapshot;
mod extract;
mod parquet;
mod queue;
mod split;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use std::collections::HashMap;

use queue::{Job, WorkState, WorkerCtx, order_jobs, run_workers};
use serde::Serialize;

use crate::data::chunk_plan::{ChunkPlan, DEFAULT_CHUNK_ROWS, chunk_rel_path, single_rel_path};
use crate::data::manifest::{DataFile, combined_digest};
use crate::data::{SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot};
use crate::db::{DbSession, DbValue};
use crate::description::{
    Column, DescriptionSet, Engine, MetaDescription, SchemaCoverage, write_description,
};
use crate::error::ToolError;
use crate::object_selector::{MissingPrerequisite, ObjectSelector};
use crate::sql::format::format_sql_or_original;
use crate::table_filter::TableFilter;

pub use db_snapshot::{SnapshotGuard, create_snapshot, create_sql, drop_sql, snapshot_name};
pub use extract::{extract_descriptions, extract_descriptions_selected};

/// Options of [`backup_database`].
#[derive(Debug, Clone)]
pub struct BackupOptions {
    /// Description-only backup: no data files and no `manifest.toml`.
    pub skip_data: bool,
    /// Object selection driving every artifact of the run: descriptions,
    /// SQL sidecars, plan-only table list, row planning, Parquet files and
    /// the manifest all cover exactly the selected objects (see
    /// [`crate::object_selector`]). The unscoped selector keeps the
    /// legacy full-schema behavior; `--table-prefix` semantics are
    /// [`ObjectSelector::from_table_prefix`] — a literal stays a
    /// case-insensitive starts-with on the name or `schema.name`, `re:` is
    /// a searched regex, and the prefix now also scopes the schema export.
    pub selector: ObjectSelector,
    /// True when the operator made an explicit selection (`--include-object`
    /// patterns or a non-empty `--table-prefix`): the run then records
    /// `[coverage]` in `meta.toml` and refuses a selection that matches no
    /// object. `--exclude-table` stays data-only and never sets this.
    pub explicit_selection: bool,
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
    /// Split a table whose estimate exceeds `chunk_rows` into contiguous
    /// clustered-key ranges read from the index statistics (no table
    /// scan), one job each, so one huge table no longer occupies a
    /// single worker. Opt-in: the ranges are read at different moments,
    /// so a split table is not one point in time.
    pub split_tables: bool,
    /// The sessions of this run read a SQL Server database snapshot, so
    /// every table and every range was read at one point in time (the
    /// snapshot is created and dropped by the caller; see
    /// [`crate::usecases::live`]). The manifest then records
    /// `consistency = "snapshot"`, which takes precedence over the
    /// per-range and per-table values.
    pub from_db_snapshot: bool,
}

impl BackupOptions {
    /// Default rows per chunk file for callers that do not choose one.
    pub const DEFAULT_CHUNK_ROWS: u64 = DEFAULT_CHUNK_ROWS;
}

/// One table selected for data dump.
pub(crate) struct TableTask {
    label: String,
    /// `data/<schema>.<table>`: the chunk/file name stem under the root.
    base: String,
    /// Catalog column descriptions: the names for the Parquet header and
    /// the types for the money conversion in [`select_sql`].
    columns: Vec<Column>,
    sql: String,
}

/// Tables of the (already selected) `set` whose data is dumped: only the
/// data-only exclude filter applies here — the schema of an excluded
/// table is still exported.
fn select_tables(set: &DescriptionSet, exclude: &TableFilter) -> Vec<TableTask> {
    set.tables
        .iter()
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

/// Extract the catalog through `opts.selector`: the full set for an
/// unscoped run (exactly the legacy behavior), otherwise only the
/// selected objects plus the prerequisites the selection does not
/// cover. The selected set is computed once, here, and drives every
/// artifact of the run.
async fn extract_selected<S: DbSession>(
    catalog: &mut S,
    opts: &BackupOptions,
) -> Result<(DescriptionSet, Vec<MissingPrerequisite>), ToolError> {
    if opts.selector.is_all() {
        let set = extract_descriptions(&mut *catalog).await?;
        Ok((set, Vec::new()))
    } else {
        extract_descriptions_selected(&mut *catalog, &opts.selector).await
    }
}

/// True when the description set holds no object of any kind.
fn set_is_empty(set: &DescriptionSet) -> bool {
    set.tables.is_empty()
        && set.views.is_empty()
        && set.procedures.is_empty()
        && set.functions.is_empty()
        && set.indexes.is_empty()
        && set.types.is_empty()
        && set.synonyms.is_empty()
}

/// An explicit selection that matches no object aborts before anything is
/// created: nothing is published, not even the destination directory.
fn refuse_empty_selection(opts: &BackupOptions, set: &DescriptionSet) -> Result<(), ToolError> {
    if opts.explicit_selection && set_is_empty(set) {
        return Err(ToolError::Validation(
            "no object matches the selection".into(),
        ));
    }
    Ok(())
}

/// Plan the chunking of a backup without writing anything: read the
/// catalog on the first session, pick the selected tables and size each
/// one (row estimate -> number of chunk files). A scoped run plans only
/// the tables of its selection; an explicit selection matching nothing
/// is refused exactly as in the run.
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
    let (set, _missing) = extract_selected(&mut *catalog, opts).await?;
    refuse_empty_selection(opts, &set)?;
    let tasks = select_tables(&set, &exclude);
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

/// The `--split-tables` view of a planned backup: `(table, ranges,
/// est_rows)` for every table that would be cut into two or more
/// clustered-key ranges. Powers `backup --plan-only` with
/// `--split-tables`; the run itself re-derives the same ranges.
pub async fn plan_split_ranges<S: DbSession>(
    session: &mut S,
    plan: &ChunkPlan,
    opts: &BackupOptions,
) -> Result<Vec<(String, usize, u64)>, ToolError> {
    let predicates = split::split_predicates(session, plan, opts).await?;
    Ok(plan
        .tables
        .iter()
        .zip(&predicates)
        .filter(|(_, predicates)| predicates.len() >= 2)
        .map(|(table, predicates)| {
            (
                table.table.clone(),
                predicates.len(),
                table.rows.unwrap_or(0),
            )
        })
        .collect())
}

/// Back up the live database behind `sessions[0]` (the catalog session)
/// into `dest`; `sessions.len()` equals [`BackupOptions::jobs`].
///
/// Unless [`BackupOptions::selector`] narrows the run, the full schema is
/// captured exactly as before. A scoped run instead captures only the
/// selected objects — descriptions, SQL sidecars, plan, Parquet files
/// and manifest all cover the same selected set, decided from the
/// catalog inventory before any definition is converted, so an
/// unsupported object outside the scope cannot fail the backup. An
/// explicit selection records `[coverage]` in `meta.toml`, refuses to
/// match nothing, and warns about prerequisites outside the selection
/// instead of adding them.
///
/// The canonical TOML description tree is written first. Before any table
/// is streamed a chunk plan is made ([`plan_backup`]): estimated rows per
/// table give the progress totals, and with [`BackupOptions::chunk_rows`]
/// set a table larger than that is split into ordered chunk files, each
/// validated on its own and listed under the table's manifest entry. With
/// [`BackupOptions::split_tables`] a table whose estimate exceeds
/// `chunk_rows` is additionally cut into contiguous clustered-key ranges
/// read from its index statistics (no table scan), one job per range,
/// assembled and published as the table's parts when its last range
/// lands — the file names and the manifest entry keep the chunked shape,
/// so restore reads a split table without any change of its own. Unless
/// [`BackupOptions::skip_data`] is set, every selected table is then
/// streamed to `<dest>/data/<schema>.<table>.parquet` through a temp
/// file, validated (row count + SHA-256), renamed into place, and
/// recorded as a `complete` manifest entry. Table data is pulled as a
/// central job queue ordered largest-estimate-first: up to
/// `sessions.len()` jobs stream at a time, one per session, and on a
/// multi-thread runtime each session works on its own OS thread, so
/// row decoding, Parquet encoding and hashing run truly in parallel;
/// a single session (or a current-thread runtime) reproduces the old
/// sequential dump exactly. Before anything is created or the catalog is read, a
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
/// NOTE: unless [`BackupOptions::from_db_snapshot`] is set, parallel
/// connections do not give one point-in-time snapshot; neither did the
/// sequential backup (no snapshot transaction is taken). The guarantee
/// is unchanged, and the manifest records `consistency = "per-table"`
/// — or `"per-range"` when [`BackupOptions::split_tables`] cut any
/// table into key ranges, which are read at different moments. With
/// `from_db_snapshot` the sessions read one database snapshot instead
/// — every table and every range at the same moment — and the manifest
/// records `consistency = "snapshot"`, which takes precedence over the
/// per-range and per-table values.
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
    let progress = crate::progress::current();
    let catalog_step = progress.step("Reading catalog", "");
    let selected = match extract_selected(&mut *catalog, opts).await {
        Ok(selected) => selected,
        Err(e) => {
            catalog_step.fail(&e.to_string());
            return Err(e);
        }
    };
    catalog_step.finish();
    let mut set = selected.0;
    // An explicit selection that matches no object publishes nothing: no
    // manifest, no description tree, not even the destination directory.
    refuse_empty_selection(opts, &set)?;
    // Prerequisites outside the selection are reported, never auto-added.
    for missing in &selected.1 {
        progress.warn(&format!(
            "{} requires {} (outside the selection)",
            missing.object, missing.requires
        ));
    }
    // Coverage is recorded only for an explicit selection; an unscoped run
    // keeps the legacy full-schema output with no `[coverage]` section.
    if opts.explicit_selection {
        let (include_patterns, exclude_patterns) = opts.selector.patterns();
        let meta = set.meta.get_or_insert_with(MetaDescription::default);
        meta.coverage = Some(SchemaCoverage {
            include: include_patterns.to_vec(),
            exclude: exclude_patterns.to_vec(),
        });
    }
    fs::create_dir_all(dest)?;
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
    let tasks = select_tables(&set, &exclude);

    // Plan first: size every table (rows -> chunk files) so the dashboard
    // has real totals and each table knows its expected chunk count.
    let plan = build_plan(&mut *catalog, &tasks, opts.chunk_rows).await;

    // `--split-tables`: a table larger than `chunk_rows` is cut into
    // contiguous clustered-key ranges from its index statistics, one
    // job each, so one huge table no longer occupies a single worker.
    // Tables that do not qualify (flag off, one worker, no `chunk_rows`,
    // estimate within the limit, no supported key, histogram too small)
    // stay one whole-table job whose stream carries no WHERE.
    let predicates = if opts.split_tables {
        split::split_predicates(&mut *catalog, &plan, opts).await?
    } else {
        vec![Vec::new(); tasks.len()]
    };
    let any_split = predicates.iter().any(|p| p.len() >= 2);

    // The plan becomes the central job queue, ordered
    // largest-estimate-first so a big table never waits behind many
    // small ones: one job per table, or one job per key range of a
    // split table (part 1..N, the estimate apportioned evenly — only
    // ordering and progress totals read it). A job's result still lands
    // in its table's own slot, so the manifest stays identical to a
    // sequential run.
    let mut jobs: Vec<Job> = Vec::new();
    for (i, t) in plan.tables.iter().enumerate() {
        let table_predicates = predicates.get(i).cloned().unwrap_or_default();
        if table_predicates.len() >= 2 {
            let est = t
                .rows
                .unwrap_or(0)
                .div_ceil(table_predicates.len() as u64)
                .max(1);
            for (part, predicate) in table_predicates.iter().enumerate() {
                jobs.push(Job {
                    table: i,
                    part: part + 1,
                    est_rows: est,
                    predicate: Some(predicate.clone()),
                });
            }
        } else {
            jobs.push(Job {
                table: i,
                part: 0,
                est_rows: t.rows.unwrap_or(0),
                predicate: None,
            });
        }
    }
    order_jobs(&mut jobs);
    // Range jobs per table: a split table is assembled and published
    // when its last range job lands (see `queue::finish_job`).
    let mut range_parts = vec![0usize; tasks.len()];
    for job in &jobs {
        if job.predicate.is_some() {
            range_parts[job.table] += 1;
        }
    }

    let shared = Arc::new(Mutex::new(WorkState {
        next: 0,
        first_err: None,
        results: vec![None; tasks.len()],
        range_chunks: HashMap::new(),
        range_pending: range_parts.clone(),
    }));

    // A table's bar starts when its first job starts and finishes when
    // its last one completes; the stage sums them.
    let stage = progress.stage("Dumping table data", "rows");
    let bars: Vec<crate::progress::Task> = plan
        .tables
        .iter()
        .map(|t| stage.task(&t.table, t.rows))
        .collect();
    let ctx = WorkerCtx {
        tasks: &tasks,
        jobs: &jobs,
        bars: &bars,
        dest,
        chunk_rows: opts.chunk_rows,
        range_parts,
        shared: Arc::clone(&shared),
    };
    // Concurrency model: one worker per session drains the queue (see
    // `queue::run_workers`). On a multi-thread runtime each session
    // works on its own OS thread, so decoding, Parquet encoding and
    // hashing run in parallel; a current-thread runtime (or a single
    // session) keeps concurrent futures over disjoint `&mut S`, as
    // before — the sessions are never `tokio::spawn`ed, because native
    // async-fn-in-trait futures of a generic `S` are not provably
    // `Send`, and everything is polled on the current task there.
    // NOTE (unchanged guarantee): unless the caller opened the sessions
    // on one database snapshot, parallel connections give no single
    // point-in-time snapshot; neither did the sequential backup (no
    // snapshot transaction is taken).
    let workers = opts.jobs.max(1).min(sessions.len());
    run_workers(&mut sessions[..workers], &ctx).await;
    drop(ctx);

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

    // A run that read from one database snapshot was one point in time;
    // that takes precedence over the per-range and per-table values.
    let consistency = if opts.from_db_snapshot {
        "snapshot"
    } else if any_split {
        "per-range"
    } else {
        "per-table"
    };
    write_manifest(dest, &manifest, consistency)?;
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

/// Assemble a split table's finished range jobs into its published
/// parts: the chunk files of all ranges in key order, zero-row files
/// dropped (exactly one kept when every range came back empty), then
/// the same publish contract as [`publish_chunks`] — sync each temp
/// file before it takes its final name, renumber the survivors
/// sequentially as `<base>.partNNNNN.parquet` (single-file layout when
/// one chunk survives) and fold the table digest from the file digests.
fn publish_range_chunks(
    dest: &Path,
    task: &TableTask,
    parts: Vec<Vec<parquet::WrittenChunk>>,
) -> Result<TableSnapshot, ToolError> {
    let all: Vec<parquet::WrittenChunk> = parts.into_iter().flatten().collect();
    // Drop the empty files (a zero-row range leaves exactly one); keep a
    // single empty chunk when every range came back empty, so the table
    // still publishes one (empty) data file.
    let mut chunks: Vec<parquet::WrittenChunk> = Vec::with_capacity(all.len());
    let mut one_empty: Option<parquet::WrittenChunk> = None;
    for chunk in all {
        if chunk.rows > 0 {
            chunks.push(chunk);
        } else {
            // Hold one empty chunk as the all-empty fallback; every
            // further empty file goes now.
            let dropped = one_empty.replace(chunk);
            if let Some(dropped) = dropped {
                let _ = fs::remove_file(&dropped.tmp_path);
            }
        }
    }
    match one_empty {
        // Every range was empty: publish exactly one empty file.
        Some(only) if chunks.is_empty() => chunks.push(only),
        Some(unused) => {
            let _ = fs::remove_file(&unused.tmp_path);
        }
        None => {}
    }
    publish_chunks(dest, task, chunks)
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
/// `consistency` records how the table data of this run was read:
/// `per-table` (one job per table), `per-range` (a split table's key
/// ranges, read at different moments) or `snapshot` (every table and
/// every range from one database snapshot).
fn write_manifest(
    dest: &Path,
    manifest: &SnapshotManifest,
    consistency: &str,
) -> Result<(), ToolError> {
    /// Serialized manifest document; `consistency` records how table data
    /// was read: per-table (one job per table), per-range (a split
    /// table's key ranges, read at different moments) or snapshot (one
    /// database snapshot for every table and range).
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
        consistency: consistency.to_string(),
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

/// Bracket-quote one identifier; `]` is escaped as `]]`.
pub(crate) fn quote_ident(name: &str) -> String {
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
