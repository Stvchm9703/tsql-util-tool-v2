//! Bounded-memory keyed data-change planning for large snapshots.
//!
//! [`plan_data_change`](crate::data::plan::plan_data_change) stages BOTH
//! input snapshots fully in memory, which is fine for small keyed extracts
//! but impossible for a 50B-row table. [`write_bundle_streaming`] plans
//! and writes the same migration bundle format with memory bounded by
//! constants, not by table size:
//!
//! 1. **Sort** — each input snapshot is streamed in bounded buffers, every
//!    buffer sorted by collation-aware key token and written out as a
//!    temporary Parquet run file; a bounded-fan-in multi-pass merge then
//!    reduces the runs to one sorted stream per input (external merge
//!    sort). Sort keys are computed with the same
//!    [`key_token`](crate::data::plan) function the in-memory planner
//!    uses, so key equality semantics are identical.
//! 2. **Merge-join** — the two sorted streams are joined by key token with
//!    one row from each side in memory at a time, classifying
//!    insert / update / unchanged / soft-delete exactly like the
//!    in-memory planner (shared [`TablePolicy`] rules: mutable-column
//!    comparison, fail-closed removals, collation-aware duplicate keys).
//! 3. **Write** — the classified rows stream into the bundle's sidecar
//!    part files (`upserts.part00001.parquet`, ...) through one open
//!    Parquet writer per stream, rotated at [`SIDECAR_PART_ROWS`]; the
//!    published manifest tags every part with its
//!    [`BundleRole`](crate::data::bundle::BundleRole), and the SQL /
//!    manifest publishing is the SAME shared code the in-memory writer
//!    uses, so both paths produce the same bundle format.
//!
//! The streaming path requires BOTH inputs (after, and before when
//! present) to be complete Parquet snapshots — the large-table case; their
//! columns match the table description, which fixes the sidecar schemas up
//! front. Partial CSV inputs keep the in-memory planner (they are the
//! small keyed-extract case by construction).
//!
//! Determinism: ops are emitted in key-token order (the in-memory planner
//! emits them in file order), so a given input pair always yields the
//! same bundle regardless of worker count, and sidecar row order is
//! irrelevant to the runner (it joins on keys).
//!
//! Temporary sort runs live in a per-bundle system temp directory and are
//! removed on success and on failure alike.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use sha2::{Digest, Sha256};

use crate::data::bundle::{
    BundleFile, BundleRole, BundleSpec, PublishInput, precheck_new_bundle, publish_bundle,
    render_down_sql, render_up_sql, slugify,
};
use crate::data::manifest::{SnapshotFormat, SnapshotMode, TableSnapshot};
use crate::data::plan::{
    Collation, Stamp, TablePolicy, emulated_collation, is_mutable, is_rowversion, key_token,
    read_table_description,
};
use crate::data::snapshot::{RowStream, TypedRow, TypedValue, open_table_rows};
use crate::description::TableDescription;
use crate::error::ToolError;
use crate::migration::{MigrationBundle, MigrationMeta};

/// Rows buffered before one sorted run file is written.
pub const SORT_BUFFER_ROWS: usize = 131_072;
/// Run files merged at once (multi-pass while more remain).
pub const MERGE_FAN_IN: usize = 32;
/// Rows per sidecar part file before the writer rotates to the next part.
pub const SIDECAR_PART_ROWS: u64 = 1_000_000;
/// Rows per RecordBatch flushed into an open Parquet writer.
const BATCH_ROWS: usize = 8_192;

/// Tunables of the streaming planner (production callers use the consts;
/// tests shrink them to exercise run, merge-pass and part-rotation paths
/// with small inputs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLimits {
    /// Rows buffered before one sorted run file is written.
    pub sort_buffer_rows: usize,
    /// Run files merged at once (multi-pass while more remain).
    pub merge_fan_in: usize,
    /// Rows per sidecar part file before the writer rotates.
    pub sidecar_part_rows: u64,
}

impl Default for StreamLimits {
    fn default() -> Self {
        Self {
            sort_buffer_rows: SORT_BUFFER_ROWS,
            merge_fan_in: MERGE_FAN_IN,
            sidecar_part_rows: SIDECAR_PART_ROWS,
        }
    }
}

/// Op counts of a streamed plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamedCounts {
    /// Keys only in the after snapshot.
    pub inserts: u64,
    /// Keys in both with at least one mutable value differing.
    pub updates: u64,
    /// Keys only in the complete before snapshot, stamped.
    pub soft_deletes: u64,
}

// ---------------------------------------------------------------------------
// Key handling (same fail-closed rules as the in-memory planner)
// ---------------------------------------------------------------------------

/// Collation-aware comparison token of one row, or the fail-closed errors
/// the in-memory planner raises for NULL / absent key columns.
fn row_token(
    table: &str,
    row: &TypedRow,
    keys: &[String],
    collation: Collation,
) -> Result<String, ToolError> {
    let mut token = String::new();
    for name in keys {
        let value = row.get(name).ok_or_else(|| {
            ToolError::Validation(format!(
                "table {table}: key column {name} is not explicit in a row"
            ))
        })?;
        if matches!(value, TypedValue::Null) {
            return Err(ToolError::Validation(format!(
                "table {table}: NULL key in column {name}"
            )));
        }
        token.push_str(&key_token(value, collation)?);
        token.push('\u{1f}');
    }
    Ok(token)
}

// ---------------------------------------------------------------------------
// Parquet row writing (run files, merge passes, sidecar parts)
// ---------------------------------------------------------------------------

/// Parquet storage kind of one typed cell (the bundle sidecar mapping;
/// NULL defaults to UTF-8, fixed per run — every run decodes back to the
/// same typed values, and the final sidecar schemas are fixed by the
/// table description).
fn arrow_kind(value: &TypedValue) -> DataType {
    match value {
        TypedValue::Null | TypedValue::Text(_) => DataType::Utf8,
        TypedValue::Bool(_) => DataType::Boolean,
        TypedValue::Int(_) => DataType::Int64,
        TypedValue::Float(_) => DataType::Float64,
        TypedValue::Bytes(_) => DataType::Binary,
    }
}

/// One typed column array.
fn typed_array(dtype: &DataType, cells: &[Option<&TypedValue>]) -> ArrayRef {
    match dtype {
        DataType::Boolean => {
            let v: Vec<Option<bool>> = cells
                .iter()
                .map(|c| {
                    c.and_then(|v| match v {
                        TypedValue::Bool(b) => Some(*b),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(BooleanArray::from(v))
        }
        DataType::Int64 => {
            let v: Vec<Option<i64>> = cells
                .iter()
                .map(|c| {
                    c.and_then(|v| match v {
                        TypedValue::Int(i) => Some(*i),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(Int64Array::from(v))
        }
        DataType::Float64 => {
            let v: Vec<Option<f64>> = cells
                .iter()
                .map(|c| {
                    c.and_then(|v| match v {
                        TypedValue::Float(f) => Some(*f),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(Float64Array::from(v))
        }
        DataType::Binary => {
            let v: Vec<Option<&[u8]>> = cells
                .iter()
                .map(|c| {
                    c.and_then(|v| match v {
                        TypedValue::Bytes(b) => Some(b.as_slice()),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(BinaryArray::from(v))
        }
        _ => {
            let v: Vec<Option<&str>> = cells
                .iter()
                .map(|c| {
                    c.and_then(|v| match v {
                        TypedValue::Text(s) => Some(s.as_str()),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(StringArray::from(v))
        }
    }
}

/// Incremental Parquet writer over a FIXED schema: rows buffer into
/// RecordBatches of [`BATCH_ROWS`] and flush into one open file. Used for
/// merge-pass run files and (with part rotation) sidecar parts.
struct RowBatchWriter {
    path: PathBuf,
    schema: Vec<(String, DataType)>,
    writer: Option<ArrowWriter<File>>,
    buffer: Vec<Vec<Option<TypedValue>>>,
    rows: u64,
}

impl RowBatchWriter {
    fn new(path: &Path, schema: Vec<(String, DataType)>) -> Self {
        Self {
            path: path.to_path_buf(),
            schema,
            writer: None,
            buffer: Vec::new(),
            rows: 0,
        }
    }

    fn fields(&self) -> Vec<Field> {
        self.schema
            .iter()
            .map(|(name, dtype)| Field::new(name.clone(), dtype.clone(), true))
            .collect()
    }

    /// One row aligned by name; a missing column is a NULL cell, a value
    /// of the wrong kind fails closed (never a silent coercion).
    fn push(&mut self, values: &[(String, TypedValue)]) -> Result<(), ToolError> {
        let mut cells = Vec::with_capacity(self.schema.len());
        for (name, dtype) in &self.schema {
            let value = values.iter().find(|(c, _)| c == name).map(|(_, v)| v);
            if let Some(value) = value
                && !kind_fits(value, dtype)
            {
                return Err(ToolError::Validation(format!(
                    "column {name}: value kind does not match the schema"
                )));
            }
            cells.push(value.cloned());
        }
        self.buffer.push(cells);
        if self.buffer.len() >= BATCH_ROWS {
            self.flush()?;
        }
        Ok(())
    }

    fn ensure_writer(&mut self) -> Result<(), ToolError> {
        if self.writer.is_none() {
            let schema: SchemaRef = Arc::new(Schema::new(self.fields()));
            let file = File::create(&self.path)?;
            self.writer =
                Some(ArrowWriter::try_new(file, schema, None).map_err(|e| {
                    ToolError::Validation(format!("parquet writer open failed: {e}"))
                })?);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ToolError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.ensure_writer()?;
        let rows = std::mem::take(&mut self.buffer);
        let arrays: Vec<ArrayRef> = (0..self.schema.len())
            .map(|index| {
                let cells: Vec<Option<&TypedValue>> =
                    rows.iter().map(|row| row[index].as_ref()).collect();
                typed_array(&self.schema[index].1, &cells)
            })
            .collect();
        let schema: SchemaRef = Arc::new(Schema::new(self.fields()));
        let batch = RecordBatch::try_new(schema, arrays)
            .map_err(|e| ToolError::Validation(format!("record batch build failed: {e}")))?;
        self.writer
            .as_mut()
            .expect("writer")
            .write(&batch)
            .map_err(|e| ToolError::Validation(format!("parquet write failed: {e}")))?;
        self.rows += rows.len() as u64;
        Ok(())
    }

    /// Close the file (writing an empty one even when no row arrived, so
    /// every declared file exists on disk) and return the row count.
    fn close(mut self) -> Result<u64, ToolError> {
        self.flush()?;
        if self.writer.is_none() {
            self.ensure_writer()?;
        }
        if let Some(writer) = self.writer.take() {
            writer
                .close()
                .map_err(|e| ToolError::Validation(format!("parquet close failed: {e}")))?;
        }
        Ok(self.rows)
    }
}

/// Whether a typed value fits a fixed schema column (NULL fits anywhere).
fn kind_fits(value: &TypedValue, dtype: &DataType) -> bool {
    matches!(
        (value, dtype),
        (TypedValue::Bool(_), DataType::Boolean)
            | (TypedValue::Int(_), DataType::Int64)
            | (TypedValue::Float(_), DataType::Float64)
            | (TypedValue::Text(_), DataType::Utf8)
            | (TypedValue::Bytes(_), DataType::Binary)
            | (TypedValue::Null, _)
    )
}

fn sha256_hex(path: &Path) -> Result<String, ToolError> {
    let bytes = fs::read(path)?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

// ---------------------------------------------------------------------------
// External sort: bounded buffers -> sorted run files -> multi-pass merge
// ---------------------------------------------------------------------------

/// Manifest entry view of one run file for streaming reads (complete
/// Parquet; no description needed on read).
fn run_entry(name: &str) -> TableSnapshot {
    TableSnapshot {
        table: String::new(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        path: name.to_string(),
        row_count: 0,
        sha256: String::new(),
        provenance: None,
        files: Vec::new(),
    }
}

fn open_run(dir: &Path, name: &str) -> Result<RowStream, ToolError> {
    open_table_rows(dir, &run_entry(name))
}

/// Columns and storage kinds of one run file (schema from its first row).
fn run_schema(dir: &Path, name: &str) -> Result<Vec<(String, DataType)>, ToolError> {
    if let Some(row) = open_run(dir, name)?.next() {
        let row = row?;
        return Ok(row
            .values
            .iter()
            .map(|(n, v)| (n.clone(), arrow_kind(v)))
            .collect());
    }
    Ok(Vec::new())
}

/// Write sorted run files of one input snapshot: rows stream in buffers of
/// [`SORT_BUFFER_ROWS`], each buffer sorted by key token and written as
/// one Parquet run. Returns the run file names (relative to `dir`).
/// `on_rows` receives the raw input rows read (once per row).
#[allow(clippy::too_many_arguments)]
fn sorted_runs(
    root: &Path,
    entry: &TableSnapshot,
    dir: &Path,
    tag: &str,
    keys: &[String],
    collation: Collation,
    buffer_rows: usize,
    on_rows: &dyn Fn(u64),
) -> Result<Vec<String>, ToolError> {
    fs::create_dir_all(dir)?;
    let mut runs: Vec<String> = Vec::new();
    let mut buffer: Vec<(String, TypedRow)> = Vec::with_capacity(buffer_rows);
    let mut schema: Option<Vec<(String, DataType)>> = None;
    for row in open_table_rows(root, entry)? {
        let row = row.map_err(|e| {
            ToolError::Validation(format!("table {}: row read failed: {e}", entry.table))
        })?;
        let token = row_token(&entry.table, &row, keys, collation)?;
        if schema.is_none() {
            schema = Some(
                row.values
                    .iter()
                    .map(|(name, value)| (name.clone(), arrow_kind(value)))
                    .collect(),
            );
        }
        buffer.push((token, row));
        on_rows(1);
        if buffer.len() >= buffer_rows {
            runs.push(flush_sorted_run(
                dir,
                tag,
                runs.len() + 1,
                &mut buffer,
                schema.as_ref().expect("columns"),
            )?);
        }
    }
    if !buffer.is_empty() {
        runs.push(flush_sorted_run(
            dir,
            tag,
            runs.len() + 1,
            &mut buffer,
            schema.as_ref().expect("columns"),
        )?);
    }
    Ok(runs)
}

/// Sort the buffer by token and write it as one bounded run file.
fn flush_sorted_run(
    dir: &Path,
    tag: &str,
    index: usize,
    buffer: &mut Vec<(String, TypedRow)>,
    schema: &[(String, DataType)],
) -> Result<String, ToolError> {
    buffer.sort_by(|a, b| a.0.cmp(&b.0));
    let name = format!("{tag}_run_{index:05}.parquet");
    let mut writer = RowBatchWriter::new(&dir.join(&name), schema.to_vec());
    for (_, row) in buffer.iter() {
        writer.push(&row.values)?;
    }
    writer.close()?;
    buffer.clear();
    Ok(name)
}

/// One sorted input stream: at most [`MERGE_FAN_IN`] open run readers
/// merged by key token, with duplicate keys failing closed (the same rule
/// the in-memory planner enforces per input).
pub struct SortedInput {
    streams: Vec<RowStream>,
    heads: Vec<Option<(String, TypedRow)>>,
    prev_token: Option<String>,
    table: String,
    collation_name: String,
    which: &'static str,
}

impl SortedInput {
    /// Sort one input into runs and open the merged stream.
    #[allow(clippy::too_many_arguments)]
    fn open(
        root: &Path,
        entry: &TableSnapshot,
        dir: &Path,
        tag: &str,
        keys: &[String],
        collation: Collation,
        collation_name: &str,
        which: &'static str,
        buffer_rows: usize,
        fan_in: usize,
        on_rows: &dyn Fn(u64),
    ) -> Result<Self, ToolError> {
        let runs = sorted_runs(root, entry, dir, tag, keys, collation, buffer_rows, on_rows)?;
        let runs = reduce_runs(dir, tag, runs, keys, collation, &entry.table, fan_in)?;
        Self::from_runs(
            dir,
            runs,
            keys,
            collation,
            collation_name,
            &entry.table,
            which,
        )
    }

    /// Open already-reduced runs as one merged stream.
    fn from_runs(
        dir: &Path,
        runs: Vec<String>,
        keys: &[String],
        collation: Collation,
        collation_name: &str,
        table: &str,
        which: &'static str,
    ) -> Result<Self, ToolError> {
        let streams: Vec<RowStream> = runs
            .iter()
            .map(|name| open_run(dir, name))
            .collect::<Result<_, _>>()?;
        let mut input = Self {
            streams,
            heads: Vec::new(),
            prev_token: None,
            table: table.to_string(),
            collation_name: collation_name.to_string(),
            which,
        };
        input.refill(keys, collation)?;
        Ok(input)
    }

    fn refill(&mut self, keys: &[String], collation: Collation) -> Result<(), ToolError> {
        self.heads.clear();
        for stream in &mut self.streams {
            let head = match stream.next() {
                None => None,
                Some(Err(e)) => return Err(e),
                Some(Ok(row)) => Some((row_token(&self.table, &row, keys, collation)?, row)),
            };
            self.heads.push(head);
        }
        Ok(())
    }

    /// Next row of the merged stream in token order, or `None` at the
    /// end. A duplicate token (two rows of ONE input equal under the
    /// collation) fails closed.
    fn next(
        &mut self,
        keys: &[String],
        collation: Collation,
    ) -> Result<Option<TypedRow>, ToolError> {
        let Some((index, token)) = self
            .heads
            .iter()
            .enumerate()
            .filter_map(|(i, head)| head.as_ref().map(|(token, _)| (i, token.clone())))
            .min_by(|a, b| a.1.cmp(&b.1))
        else {
            return Ok(None);
        };
        let (_, row) = self.heads[index].take().expect("head exists");
        let stream = &mut self.streams[index];
        let head = match stream.next() {
            None => None,
            Some(Err(e)) => return Err(e),
            Some(Ok(next_row)) => Some((
                row_token(&self.table, &next_row, keys, collation)?,
                next_row,
            )),
        };
        self.heads[index] = head;
        if self.prev_token.take().is_some_and(|prev| prev == token) {
            return Err(ToolError::Validation(format!(
                "table {}: duplicate key (equal under collation {}) in the {} snapshot",
                self.table, self.collation_name, self.which
            )));
        }
        self.prev_token = Some(token);
        Ok(Some(row))
    }
}

/// Multi-pass merge: while more than [`MERGE_FAN_IN`] runs remain, merge
/// consecutive groups into one run each, streaming row by row. Returns at
/// most [`MERGE_FAN_IN`] run names, leaving the superseded files removed.
fn reduce_runs(
    dir: &Path,
    tag: &str,
    runs: Vec<String>,
    keys: &[String],
    collation: Collation,
    table: &str,
    fan_in: usize,
) -> Result<Vec<String>, ToolError> {
    let fan_in = fan_in.max(2);
    let mut runs = runs;
    let mut pass = 0u32;
    while runs.len() > fan_in {
        pass += 1;
        let mut merged: Vec<String> = Vec::with_capacity(runs.len().div_ceil(fan_in));
        for group in runs.chunks(fan_in) {
            let name = format!("{tag}_pass{pass}_{:05}.parquet", merged.len() + 1);
            let schema = run_schema(dir, &group[0])?;
            let mut input =
                SortedInput::from_runs(dir, group.to_vec(), keys, collation, "", table, "input")?;
            let mut writer = RowBatchWriter::new(&dir.join(&name), schema);
            while let Some(row) = input.next(keys, collation)? {
                writer.push(&row.values)?;
            }
            writer.close()?;
            merged.push(name);
        }
        for name in &runs {
            let _ = fs::remove_file(dir.join(name));
        }
        runs = merged;
    }
    Ok(runs)
}

// ---------------------------------------------------------------------------
// Streaming sidecar writer (fixed schema, rotating part files)
// ---------------------------------------------------------------------------

/// Parquet storage type of a description `data_type` (the same families
/// the partial CSV decoder maps to kinds).
fn desc_arrow_type(data_type: &str) -> DataType {
    let dt = data_type.to_ascii_lowercase();
    if dt.contains("binary") {
        DataType::Binary
    } else if dt.contains("bit") {
        DataType::Boolean
    } else if matches!(dt.as_str(), "tinyint" | "smallint" | "int" | "bigint") {
        DataType::Int64
    } else if dt == "float" || dt == "real" {
        DataType::Float64
    } else {
        DataType::Utf8
    }
}

/// One staging stream written incrementally: rows flush into the open part
/// file, which rotates to the next part at [`SIDECAR_PART_ROWS`] rows.
struct SidecarStream {
    /// Part-file stem, e.g. `upserts`.
    base: &'static str,
    role: BundleRole,
    dir: PathBuf,
    schema: Vec<(String, DataType)>,
    writer: Option<RowBatchWriter>,
    part: u32,
    file_rows: u64,
    /// Rows per part file before rotating (tunable for tests).
    part_rows: u64,
    entries: Vec<(String, u64)>,
}

impl SidecarStream {
    fn new(
        base: &'static str,
        role: BundleRole,
        dir: &Path,
        schema: Vec<(String, DataType)>,
        part_rows: u64,
    ) -> Self {
        Self {
            base,
            role,
            dir: dir.to_path_buf(),
            schema,
            writer: None,
            part: 0,
            file_rows: 0,
            part_rows,
            entries: Vec::new(),
        }
    }

    fn part_name(&self, part: u32) -> String {
        format!("{}.part{:05}.parquet", self.base, part)
    }

    /// One row; opens the first part file lazily so an empty stream still
    /// publishes one (empty) part.
    fn push(&mut self, values: &[(String, TypedValue)]) -> Result<(), ToolError> {
        if self.writer.is_none() {
            self.part += 1;
            self.file_rows = 0;
            self.writer = Some(RowBatchWriter::new(
                &self.dir.join(self.part_name(self.part)),
                self.schema.clone(),
            ));
        }
        self.writer.as_mut().expect("writer").push(values)?;
        self.file_rows += 1;
        if self.file_rows >= self.part_rows {
            self.rotate()?;
        }
        Ok(())
    }

    /// Close the current part file and record its entry.
    fn rotate(&mut self) -> Result<(), ToolError> {
        if let Some(writer) = self.writer.take() {
            let rows = writer.close()?;
            self.entries.push((self.part_name(self.part), rows));
            self.file_rows = 0;
        }
        Ok(())
    }

    /// Finish the stream: close the open part and return the manifest
    /// entries. A stream that never saw a row still publishes one empty
    /// part so every declared sidecar exists on disk.
    fn close(mut self) -> Result<Vec<BundleFile>, ToolError> {
        self.rotate()?;
        if self.entries.is_empty() {
            self.part += 1;
            let writer = RowBatchWriter::new(
                &self.dir.join(self.part_name(self.part)),
                self.schema.clone(),
            );
            writer.close()?;
            self.entries.push((self.part_name(self.part), 0));
        }
        let mut files = Vec::with_capacity(self.entries.len());
        for (name, rows) in &self.entries {
            let sha256 = sha256_hex(&self.dir.join(name))?;
            files.push(BundleFile {
                path: name.clone(),
                sha256,
                row_count: *rows,
                role: Some(self.role),
            });
        }
        Ok(files)
    }
}

// ---------------------------------------------------------------------------
// Streaming plan + bundle write
// ---------------------------------------------------------------------------

/// Plan the keyed change between two complete Parquet snapshots and write
/// it as one migration bundle, all in bounded memory (see the module
/// documentation). Requires both inputs to be `complete` Parquet
/// snapshots; anything else fails closed. The emitted bundle is the same
/// format-2 bundle [`write_bundle`](crate::data::bundle::write_bundle)
/// writes, with chunked sidecar part files.
pub fn write_bundle_streaming(
    before: Option<(&Path, &TableSnapshot)>,
    after: (&Path, &TableSnapshot),
    policy: &TablePolicy,
    root: &Path,
    meta: &MigrationMeta,
    on_rows: &dyn Fn(u64),
) -> Result<(MigrationBundle, StreamedCounts), ToolError> {
    write_bundle_streaming_with_limits(
        before,
        after,
        policy,
        root,
        meta,
        on_rows,
        StreamLimits::default(),
    )
}

/// [`write_bundle_streaming`] with explicit limits (see [`StreamLimits`]).
pub fn write_bundle_streaming_with_limits(
    before: Option<(&Path, &TableSnapshot)>,
    after: (&Path, &TableSnapshot),
    policy: &TablePolicy,
    root: &Path,
    meta: &MigrationMeta,
    on_rows: &dyn Fn(u64),
    limits: StreamLimits,
) -> Result<(MigrationBundle, StreamedCounts), ToolError> {
    let (after_root, after_entry) = after;
    if policy.table != after_entry.table {
        return Err(ToolError::Validation(format!(
            "policy names table {} but the after snapshot is {}",
            policy.table, after_entry.table
        )));
    }
    if policy.key_columns.is_empty() {
        return Err(ToolError::Validation(format!(
            "table {}: key columns must be explicit",
            policy.table
        )));
    }
    let complete_parquet = |entry: &TableSnapshot| {
        matches!(
            (entry.mode, entry.format),
            (SnapshotMode::Complete, SnapshotFormat::Parquet)
        )
    };
    if !complete_parquet(after_entry) {
        return Err(ToolError::Validation(format!(
            "table {}: streaming planning requires a complete Parquet after snapshot",
            policy.table
        )));
    }
    if let Some((_, entry)) = before {
        if entry.table != policy.table {
            return Err(ToolError::Validation(format!(
                "table {}: before snapshot names table {}",
                policy.table, entry.table
            )));
        }
        if !complete_parquet(entry) {
            return Err(ToolError::Validation(format!(
                "table {}: streaming planning requires a complete Parquet before snapshot",
                policy.table
            )));
        }
    }
    let collation = emulated_collation(&policy.collation)?;
    let desc = read_table_description(after_root, &policy.table)?;
    for name in &policy.key_columns {
        if !desc.columns.iter().any(|c| &c.name == name) {
            return Err(ToolError::Validation(format!(
                "table {}: key column {name} is not in the table description",
                policy.table
            )));
        }
    }

    // Up-front checks (version format, root, duplicate versions) and the
    // fixed sidecar schemas from the description, so nothing is written
    // into a doomed bundle. Rowversion (`timestamp`) columns are never
    // staged: the server regenerates them and rejects writes to them.
    precheck_new_bundle(root, &meta.version)?;
    let upserts_schema: Vec<(String, DataType)> = desc
        .columns
        .iter()
        .filter(|c| !is_rowversion(c))
        .map(|c| (c.name.clone(), desc_arrow_type(&c.data_type)))
        .collect();
    let before_schema = upserts_schema.clone();
    let removed_schema: Vec<(String, DataType)> = policy
        .key_columns
        .iter()
        .map(|name| {
            let column = desc
                .columns
                .iter()
                .find(|c| &c.name == name)
                .expect("key validated above");
            (name.clone(), desc_arrow_type(&column.data_type))
        })
        .collect();

    // The sidecar part files go into the bundle's temp data directory
    // (renamed into place by the publish); the sort runs into a per-bundle
    // system temp directory removed below.
    let stem = format!("{}_{}", meta.version, slugify(&policy.table));
    let data_tmp = root.join(format!("{stem}.data.tmp"));
    let _ = fs::remove_dir_all(&data_tmp);
    fs::create_dir_all(&data_tmp)?;
    let sort_dir = std::env::temp_dir().join(format!("tsql-datasync-sort-{}", stem));
    let _ = fs::remove_dir_all(&sort_dir);
    fs::create_dir_all(&sort_dir)?;

    let outcome = plan_join_and_write(
        before,
        after,
        policy,
        &desc,
        collation,
        &data_tmp,
        &sort_dir,
        on_rows,
        &limits,
        upserts_schema,
        before_schema,
        removed_schema,
    );
    match outcome {
        Ok((files, up_sql, down_sql, counts)) => {
            let _ = fs::remove_dir_all(&sort_dir);
            let bundle = publish_bundle(PublishInput {
                root,
                meta,
                table: &policy.table,
                after_sha256: &after_entry.sha256,
                before_sha256: before.map(|(_, e)| e.sha256.as_str()),
                files,
                data_tmp: &data_tmp,
                up_sql,
                down_sql,
            })?;
            Ok((bundle, counts))
        }
        Err(e) => {
            // Never leave a half-written temp bundle or sort runs behind.
            let _ = fs::remove_dir_all(&data_tmp);
            let _ = fs::remove_dir_all(&sort_dir);
            Err(e)
        }
    }
}

/// Sort both inputs, merge-join them by key token, and stream the
/// classified rows into the sidecar part files. Emits ops in key-token
/// order; the SQL is rendered from the fixed schemas once the counts (and
/// with them the presence of soft deletes) are known.
#[allow(clippy::too_many_arguments)]
fn plan_join_and_write(
    before: Option<(&Path, &TableSnapshot)>,
    after: (&Path, &TableSnapshot),
    policy: &TablePolicy,
    desc: &TableDescription,
    collation: Collation,
    data_tmp: &Path,
    sort_dir: &Path,
    on_rows: &dyn Fn(u64),
    limits: &StreamLimits,
    upserts_schema: Vec<(String, DataType)>,
    before_schema: Vec<(String, DataType)>,
    removed_schema: Vec<(String, DataType)>,
) -> Result<(Vec<BundleFile>, String, String, StreamedCounts), ToolError> {
    let (after_root, after_entry) = after;
    let keys = &policy.key_columns;
    let mut after_input = SortedInput::open(
        after_root,
        after_entry,
        sort_dir,
        "after",
        keys,
        collation,
        &policy.collation,
        "after",
        limits.sort_buffer_rows,
        limits.merge_fan_in,
        on_rows,
    )?;
    let mut before_input = match before {
        Some((root, entry)) => Some(SortedInput::open(
            root,
            entry,
            sort_dir,
            "before",
            keys,
            collation,
            &policy.collation,
            "before",
            limits.sort_buffer_rows,
            limits.merge_fan_in,
            on_rows,
        )?),
        None => None,
    };

    let mut upserts = SidecarStream::new(
        "upserts",
        BundleRole::Upserts,
        data_tmp,
        upserts_schema.clone(),
        limits.sidecar_part_rows,
    );
    let mut removed = SidecarStream::new(
        "removed_keys",
        BundleRole::RemovedKeys,
        data_tmp,
        removed_schema.clone(),
        limits.sidecar_part_rows,
    );
    let mut before_out = SidecarStream::new(
        "before",
        BundleRole::Before,
        data_tmp,
        before_schema.clone(),
        limits.sidecar_part_rows,
    );
    let mut counts = StreamedCounts::default();

    // Soft-delete stamps come from the policy configuration, never from
    // row data; rendered only when at least one delete was planned.
    let soft_stamps: Option<Vec<(String, Stamp)>> = policy.soft_delete.as_ref().map(|soft| {
        vec![
            (
                soft.status_column.clone(),
                Stamp::Literal(TypedValue::Text(soft.deleted_value.clone())),
            ),
            (
                soft.modified_by.clone(),
                Stamp::Literal(TypedValue::Text(soft.actor.clone())),
            ),
            (
                soft.modified_on.clone(),
                Stamp::ServerClock(soft.audit_clock),
            ),
        ]
    });

    // Classic merge join: advance only the side with the smaller token.
    let mut after_head = after_input.next(keys, collation)?;
    let mut before_head = match &mut before_input {
        Some(input) => input.next(keys, collation)?,
        None => None,
    };
    loop {
        match (&after_head, &before_head) {
            (None, None) => break,
            (Some(_), None) => {
                // No before snapshot: every remaining after key is an insert.
                let row = after_head.take().expect("checked Some");
                upserts.push(&row.values)?;
                counts.inserts += 1;
                after_head = after_input.next(keys, collation)?;
            }
            (None, Some(_)) => {
                // Both inputs are complete (validated up front), so a
                // before-only key either soft-deletes or fails closed.
                let row = before_head.take().expect("checked Some");
                soft_delete_row(
                    &policy.table,
                    &row,
                    soft_stamps.as_deref(),
                    &mut removed,
                    &mut before_out,
                )?;
                counts.soft_deletes += 1;
                before_head = match &mut before_input {
                    Some(input) => input.next(keys, collation)?,
                    None => None,
                };
            }
            (Some(after_row), Some(before_row)) => {
                let after_token = row_token(&policy.table, after_row, keys, collation)?;
                let before_token = row_token(&policy.table, before_row, keys, collation)?;
                match before_token.cmp(&after_token) {
                    std::cmp::Ordering::Less => {
                        let row = before_head.take().expect("checked Some");
                        soft_delete_row(
                            &policy.table,
                            &row,
                            soft_stamps.as_deref(),
                            &mut removed,
                            &mut before_out,
                        )?;
                        counts.soft_deletes += 1;
                        before_head = match &mut before_input {
                            Some(input) => input.next(keys, collation)?,
                            None => None,
                        };
                    }
                    std::cmp::Ordering::Equal => {
                        if let Some(changes) =
                            changed_columns(&policy.table, after_row, before_row, desc, keys)?
                        {
                            // The staged upsert image is the before image
                            // overlaid with the changes.
                            upserts.push(&overlay(before_row, &changes).values)?;
                            before_out.push(&before_row.values)?;
                            counts.updates += 1;
                        }
                        after_head = after_input.next(keys, collation)?;
                        before_head = match &mut before_input {
                            Some(input) => input.next(keys, collation)?,
                            None => None,
                        };
                    }
                    std::cmp::Ordering::Greater => {
                        let row = after_head.take().expect("checked Some");
                        upserts.push(&row.values)?;
                        counts.inserts += 1;
                        after_head = after_input.next(keys, collation)?;
                    }
                }
            }
        }
    }

    let mut files = upserts.close()?;
    files.extend(removed.close()?);
    files.extend(before_out.close()?);

    let spec = BundleSpec {
        table: &policy.table,
        keys: Some(keys),
        upserts: &upserts_schema,
        removed: &removed_schema,
        before: &before_schema,
        soft_stamps: (counts.soft_deletes > 0)
            .then_some(soft_stamps.as_deref())
            .flatten(),
    };
    let up_sql = render_up_sql(&spec)?;
    let down_sql = render_down_sql(&spec)?;
    Ok((files, up_sql, down_sql, counts))
}

/// Soft-delete one before-only row, or fail closed without a policy (the
/// same rule as the in-memory planner; the error is raised on the first
/// removal instead of after counting all of them).
fn soft_delete_row(
    table: &str,
    row: &TypedRow,
    soft_stamps: Option<&[(String, Stamp)]>,
    removed: &mut SidecarStream,
    before_out: &mut SidecarStream,
) -> Result<(), ToolError> {
    if soft_stamps.is_none() {
        return Err(ToolError::Validation(format!(
            "table {table}: a key is absent from the complete after snapshot but no \
             soft-delete policy is configured; hard delete is never planned"
        )));
    }
    removed.push(&row.values)?;
    before_out.push(&row.values)?;
    Ok(())
}

/// Mutable-column comparison of one (after, before) pair: `Some(changes)`
/// when at least one mutable value differs (an update), `None` when the
/// row is unchanged. Key columns never change (the join proved key
/// equality); generated / identity / rowversion columns are never updated.
fn changed_columns(
    table: &str,
    after_row: &TypedRow,
    before_row: &TypedRow,
    desc: &TableDescription,
    keys: &[String],
) -> Result<Option<Vec<(String, TypedValue)>>, ToolError> {
    let mut changes = Vec::new();
    for (column, value) in &after_row.values {
        if keys.iter().any(|k| k == column) {
            continue;
        }
        let dcol = desc
            .columns
            .iter()
            .find(|c| &c.name == column)
            .ok_or_else(|| {
                ToolError::Validation(format!(
                    "table {table}: column {column} is not in the table description"
                ))
            })?;
        if !is_mutable(dcol) {
            continue;
        }
        if before_row.get(column) != Some(value) {
            changes.push((column.clone(), value.clone()));
        }
    }
    Ok((!changes.is_empty()).then_some(changes))
}

/// Before image overlaid with the planned changes (the same cell rule the
/// in-memory writer uses: the change wins over the before value).
fn overlay(before: &TypedRow, changes: &[(String, TypedValue)]) -> TypedRow {
    let mut values = before.values.clone();
    for (column, value) in changes {
        if let Some(slot) = values.iter_mut().find(|(c, _)| c == column) {
            slot.1 = value.clone();
        } else {
            values.push((column.clone(), value.clone()));
        }
    }
    TypedRow { values }
}
