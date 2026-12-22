//! Live SQL Server backup: catalog extraction into a [`DescriptionSet`] and
//! complete, validated Parquet snapshots published atomically.

mod extract;
mod parquet;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::{StreamExt, stream::FuturesUnordered};
use serde::Serialize;

use crate::data::{SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot};
use crate::db::DbSession;
use crate::description::{DescriptionSet, Engine, write_description};
use crate::error::ToolError;
use crate::sql::format::format_sql_or_original;
use crate::table_filter::TableFilter;
use tracing_indicatif::span_ext::IndicatifSpanExt;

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
}

/// Back up the live database behind `sessions[0]` (the catalog session)
/// into `dest`; `sessions.len()` equals [`BackupOptions::jobs`].
///
/// The canonical TOML description tree is written first. Unless
/// [`BackupOptions::skip_data`] is set, every selected table is then
/// streamed to `<dest>/data/<schema>.<table>.parquet` through a temp
/// file, validated (row count + SHA-256), renamed into place, and
/// recorded as a `complete` manifest entry. Table data is pulled
/// concurrently: up to `sessions.len()` tables stream at a time, one per
/// session, each session taking the next pending table from a shared
/// work queue; a single session reproduces the old sequential dump
/// exactly. The manifest is written — atomically, after a temp+rename —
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
    let Some(catalog) = sessions.first_mut() else {
        return Err(ToolError::Validation(
            "backup requires at least one database session".into(),
        ));
    };
    let exclude = TableFilter::new(&opts.exclude_tables)?;
    fs::create_dir_all(dest)?;
    let catalog_span = tracing::info_span!("extract_catalog");
    catalog_span.pb_set_style(&crate::progress::rows_style());
    catalog_span.pb_set_message("reading catalog");
    let set = {
        let _guard = catalog_span.enter();
        extract_descriptions(&mut *catalog).await?
    };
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
    struct TableTask {
        label: String,
        rel: String,
        columns: Vec<String>,
        sql: String,
    }
    let tasks: Vec<TableTask> = set
        .tables
        .iter()
        .filter(|t| matches_table_prefix(&opts.table_prefix, &t.schema, &t.name))
        .filter(|t| !exclude.is_excluded(&t.schema, &t.name))
        .map(|t| {
            let label = format!("{}.{}", t.schema, t.name);
            let rel = format!(
                "data/{}.{}.parquet",
                crate::description::safe_file_component(&t.schema),
                crate::description::safe_file_component(&t.name)
            );
            let columns: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
            TableTask {
                sql: select_sql(&t.schema, &t.name, &columns),
                label,
                rel,
                columns,
            }
        })
        .collect();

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
    let data_span = tracing::info_span!("backup_data");
    data_span.pb_set_message("tables");
    data_span.pb_set_style(&crate::progress::counted_style());
    let entered_span = data_span.clone();
    let _data_guard = entered_span.enter();
    data_span.pb_set_length(tasks.len() as u64);
    let mut workers = FuturesUnordered::new();
    for session in sessions.iter_mut().take(opts.jobs.max(1)) {
        let shared = Arc::clone(&shared);
        let tasks = &tasks;
        let data_bar = data_span.clone();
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
                let tmp_path = dest.join(format!("{}.tmp", task.rel));
                let final_path = dest.join(&task.rel);
                // Bounded streaming is per table: at most one BATCH_ROWS
                // buffer per in-flight table, so peak memory stays
                // proportional to the number of workers.
                let mut stream = session.stream_rows(&task.sql);
                let dumped = parquet::write_table_parquet(
                    &task.label,
                    &task.columns,
                    &tmp_path,
                    &mut stream,
                )
                .await;
                let outcome: Result<TableSnapshot, ToolError> = match dumped {
                    Ok((row_count, sha256)) => match fs::rename(&tmp_path, &final_path) {
                        Ok(()) => Ok(TableSnapshot {
                            table: task.label.clone(),
                            mode: SnapshotMode::Complete,
                            format: SnapshotFormat::Parquet,
                            path: task.rel.clone(),
                            row_count,
                            sha256,
                            provenance: None,
                        }),
                        Err(e) => Err(ToolError::from(e)),
                    },
                    Err(e) => {
                        // Never leave a half-written temp file behind.
                        let _ = fs::remove_file(&tmp_path);
                        Err(e)
                    }
                };
                data_bar.pb_inc(1);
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

    let state = Arc::try_unwrap(shared)
        .expect("all backup workers finished")
        .into_inner()
        .expect("backup work queue");

    if let Some(err) = state.first_err {
        // Fail-fast: write no manifest and remove every temp file of this
        // run; without a manifest no partial backup is published.
        remove_tmp_files(dest);
        return Err(err);
    }

    // Description order again: slot `i` belongs to task `i`.
    manifest.tables = state
        .results
        .into_iter()
        .map(|slot| slot.expect("every pulled table completed"))
        .collect();

    write_manifest(dest, &manifest)?;
    Ok(manifest)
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
    let span = tracing::info_span!("emit_sql");
    span.pb_set_message("sql sidecars");
    span.pb_set_style(&crate::progress::counted_style());
    let _span_guard = span.enter();
    span.pb_set_length(objects.len() as u64);
    for (schema, name, body) in objects {
        let formatted = format_sql_or_original(body, engine)?;
        if let Some(warning) = &formatted.warning {
            eprintln!("warning: {schema}.{name}: {warning}");
        }
        fs::write(
            sql_dir.join(format!(
                "{}.{}.sql",
                crate::description::safe_file_component(schema),
                crate::description::safe_file_component(name)
            )),
            &formatted.sql,
        )?;
        span.pb_inc(1);
    }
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

/// Read-only column selection for one table.
fn select_sql(schema: &str, name: &str, columns: &[String]) -> String {
    let list = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT {list} FROM {}.{}",
        quote_ident(schema),
        quote_ident(name)
    )
}
