//! Validated reading of complete Parquet and partial CSV data snapshots.
//!
//! # Snapshot validation contract (fail closed)
//!
//! [`validate_snapshot`] accepts a snapshot root only when, for EVERY table
//! entry of its `manifest.toml`:
//!
//! - `mode` and `format` agree (`complete` <-> `parquet`, `partial` <-> `csv`);
//! - the data file exists under the root (no absolute paths or `..` escapes);
//! - the file's SHA-256 digest and row count match the manifest entry;
//! - the file's columns match the table description TOML at
//!   `<root>/tables/<schema>.<name>.toml` (complete Parquet: same columns in
//!   the same order; partial CSV: a non-empty, duplicate-free subset).
//!
//! Any missing or mismatched input is an `Err`: a wrongly tagged, truncated
//! or unpublished snapshot can therefore never be treated as an authoritative
//! "all rows deleted" table.
//!
//! # New partial CSV cell contract
//!
//! The legacy `backup/data_dumper` format (see [`crate::data::legacy_csv`])
//! used the `__NULL__` sentinel for NULLs. The NEW partial CSV format does
//! NOT: a literal `__NULL__` text cell is the literal text. The decided and
//! documented contract for the new format is:
//!
//! - a column ABSENT from the header means "leave this column unchanged";
//!   it simply does not appear in the yielded [`TypedRow`];
//! - an EMPTY cell (zero-length text) is an explicit NULL (set NULL);
//! - any non-empty cell is literal text (`__NULL__` included);
//! - binary columns carry base64 text, decoded via the column's
//!   `data_type` from the table description (a `*binary` column type tag).
//!
//! Reading is streamed in bounded batches; a whole file is never loaded.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use arrow::array::{ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::DataType;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use csv::ReaderBuilder;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use sha2::{Digest, Sha256};

use crate::data::manifest::{SnapshotManifest, TableSnapshot, combined_digest};
use crate::description::TableDescription;
use crate::error::ToolError;

/// Upper bound of rows buffered per streamed batch.
const BATCH_ROWS: usize = 1024;

// ---------------------------------------------------------------------------
// Typed rows
// ---------------------------------------------------------------------------

/// One decoded cell of a snapshot row.
#[derive(Debug, Clone, PartialEq)]
pub enum TypedValue {
    /// Explicit SQL NULL (present column, NULL value).
    Null,
    /// BIT.
    Bool(bool),
    /// TINYINT..BIGINT.
    Int(i64),
    /// FLOAT/REAL.
    Float(f64),
    /// Text values (nvarchar/varchar, plus decimal/date-time kept as text,
    /// the same storage choice the complete Parquet backup makes).
    Text(String),
    /// BINARY/VARBINARY bytes.
    Bytes(Vec<u8>),
}

/// One streamed snapshot row: only the columns the file actually carries.
///
/// A column absent from a partial CSV header is NOT present here ("leave
/// unchanged"); a present column with a NULL cell yields [`TypedValue::Null`].
#[derive(Debug, Clone, PartialEq)]
pub struct TypedRow {
    /// `(column, value)` pairs in file-column order.
    pub values: Vec<(String, TypedValue)>,
}

impl TypedRow {
    /// Value of one column, or `None` when the column is absent from the file.
    pub fn get(&self, column: &str) -> Option<&TypedValue> {
        self.values
            .iter()
            .find(|(c, _)| c == column)
            .map(|(_, v)| v)
    }
}

// ---------------------------------------------------------------------------
// Row stream
// ---------------------------------------------------------------------------

/// Streaming typed reader of one table's snapshot rows.
///
/// Yields [`TypedRow`] values buffered in bounded batches; never loads the
/// whole input file.
pub struct RowStream {
    kind: StreamKind,
}

/// Column decoding kind of a new-format partial CSV column, fixed by the
/// table description's `data_type` (the `base64:` tag is a binary type).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CsvKind {
    Bit,
    Int,
    Float,
    Binary,
    Text,
}

enum StreamKind {
    Parquet {
        reader: ParquetRecordBatchReader,
        rows: std::vec::IntoIter<TypedRow>,
        /// Chunk files still to read, in order; the current `reader` is
        /// chained to the next one when it runs dry, so a chunked table
        /// reads as one continuous row stream.
        next_files: std::collections::VecDeque<PathBuf>,
        /// Table label for error messages.
        label: String,
    },
    Csv {
        kinds: Vec<CsvKind>,
        headers: Vec<String>,
        reader: csv::Reader<File>,
    },
}

impl RowStream {
    /// Decode one record-batch column cell into a [`TypedValue`].
    fn arrow_cell(arr: &ArrayRef, i: usize) -> Result<TypedValue, ToolError> {
        if arr.is_null(i) {
            return Ok(TypedValue::Null);
        }
        let wrong = |t: &str| {
            ToolError::Unsupported(format!("parquet column of unsupported storage kind {t}"))
        };
        match arr.data_type() {
            DataType::Boolean => {
                let a = arr
                    .as_any()
                    .downcast_ref::<BooleanArray>()
                    .ok_or_else(|| wrong("bool"))?;
                Ok(TypedValue::Bool(a.value(i)))
            }
            DataType::Int64 => {
                let a = arr
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .ok_or_else(|| wrong("int"))?;
                Ok(TypedValue::Int(a.value(i)))
            }
            DataType::Float64 => {
                let a = arr
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .ok_or_else(|| wrong("float"))?;
                Ok(TypedValue::Float(a.value(i)))
            }
            DataType::Utf8 => {
                let a = arr
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| wrong("text"))?;
                Ok(TypedValue::Text(a.value(i).to_string()))
            }
            DataType::Binary => {
                let a = arr
                    .as_any()
                    .downcast_ref::<BinaryArray>()
                    .ok_or_else(|| wrong("bytes"))?;
                Ok(TypedValue::Bytes(a.value(i).to_vec()))
            }
            other => Err(wrong(&other.to_string())),
        }
    }

    /// Decode one whole record batch into typed rows.
    fn batch_rows(batch: &arrow::record_batch::RecordBatch) -> Result<Vec<TypedRow>, ToolError> {
        let names: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        let mut rows = Vec::with_capacity(batch.num_rows());
        for i in 0..batch.num_rows() {
            let mut values = Vec::with_capacity(names.len());
            for (j, name) in names.iter().enumerate() {
                let v = Self::arrow_cell(batch.column(j), i)?;
                values.push((name.clone(), v));
            }
            rows.push(TypedRow { values });
        }
        Ok(rows)
    }

    /// Decode one new-format CSV cell under the documented NULL contract.
    fn csv_cell(kind: CsvKind, cell: &str, col: &str) -> Result<TypedValue, ToolError> {
        // Empty cell = explicit NULL; literal `__NULL__` is plain text here.
        if cell.is_empty() {
            return Ok(TypedValue::Null);
        }
        let bad = |why: &str| ToolError::Validation(format!("column {col}: {why}"));
        match kind {
            CsvKind::Binary => {
                let bytes = STANDARD
                    .decode(cell.as_bytes())
                    .map_err(|e| bad(&format!("invalid base64 binary value: {e}")))?;
                Ok(TypedValue::Bytes(bytes))
            }
            CsvKind::Bit => match cell {
                "0" => Ok(TypedValue::Bool(false)),
                "1" => Ok(TypedValue::Bool(true)),
                _ => Err(bad("invalid bit value")),
            },
            CsvKind::Int => cell
                .parse::<i64>()
                .map(TypedValue::Int)
                .map_err(|_| bad("invalid integer value")),
            CsvKind::Float => cell
                .parse::<f64>()
                .map(TypedValue::Float)
                .map_err(|_| bad("invalid float value")),
            CsvKind::Text => Ok(TypedValue::Text(cell.to_string())),
        }
    }
}

impl Iterator for RowStream {
    type Item = Result<TypedRow, ToolError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &mut self.kind {
                StreamKind::Parquet {
                    reader,
                    rows,
                    next_files,
                    label,
                } => {
                    if let Some(row) = rows.next() {
                        return Some(Ok(row));
                    }
                    match reader.next() {
                        Some(Ok(batch)) => match Self::batch_rows(&batch) {
                            Ok(batch_rows) => {
                                // Rows of one bounded batch become the next
                                // buffered chunk; nothing is fully loaded.
                                *rows = batch_rows.into_iter();
                            }
                            Err(e) => return Some(Err(e)),
                        },
                        Some(Err(e)) => {
                            return Some(Err(ToolError::Validation(format!("parquet read: {e}"))));
                        }
                        None => {
                            // Current file exhausted: continue with the
                            // next chunk file, or end the stream.
                            let next = next_files.pop_front()?;
                            match open_parquet(&next, label) {
                                Ok(r) => *reader = r,
                                Err(e) => return Some(Err(e)),
                            }
                        }
                    }
                }
                StreamKind::Csv {
                    kinds,
                    headers,
                    reader,
                } => {
                    // The records iterator borrows the reader only inside
                    // this call, so rows stream one bounded batch at a time.
                    let mut records = reader.records();
                    let record = match records.next() {
                        None => return None,
                        Some(Err(e)) => {
                            return Some(Err(ToolError::Validation(format!("csv read: {e}"))));
                        }
                        Some(Ok(record)) => record,
                    };
                    let mut values = Vec::with_capacity(kinds.len());
                    for (i, kind) in kinds.iter().enumerate() {
                        let cell = record.get(i).unwrap_or_default();
                        let name = headers
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("column {i}"));
                        match Self::csv_cell(*kind, cell, &name) {
                            Ok(v) => values.push((name, v)),
                            Err(e) => return Some(Err(e)),
                        }
                    }
                    return Some(Ok(TypedRow { values }));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Resolve a manifest-relative data path, rejecting escapes from the root.
fn resolve_under(root: &Path, rel: &str) -> Result<PathBuf, ToolError> {
    if rel.is_empty() {
        return Err(ToolError::PathEscape("empty data file path".into()));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(ToolError::PathEscape(format!(
            "absolute data file path {rel}"
        )));
    }
    for c in p.components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(ToolError::PathEscape(format!(
                "data file path escapes root: {rel}"
            )));
        }
    }
    Ok(root.join(p))
}

/// SHA-256 hex digest of a file's bytes, streamed.
pub(crate) fn sha256_file(path: &Path) -> Result<String, ToolError> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Read and check the table description of one manifest entry.
fn read_table_description(root: &Path, label: &str) -> Result<TableDescription, ToolError> {
    let path = root.join("tables").join(format!("{label}.toml"));
    let text = std::fs::read_to_string(&path)
        .map_err(|_| ToolError::Validation(format!("table {label}: missing description file")))?;
    let desc: TableDescription =
        toml::from_str(&text).map_err(|e| ToolError::Toml(e.to_string()))?;
    if format!("{}.{}", desc.schema, desc.name) != label {
        return Err(ToolError::Validation(format!(
            "table {label}: description file names {schema}.{name}",
            schema = desc.schema,
            name = desc.name
        )));
    }
    Ok(desc)
}

/// Validate a complete Parquet entry: every chunk file readable Parquet
/// with matching columns and its own recorded row count, and the chunk
/// counts adding up to the entry's total.
fn validate_parquet(
    root: &Path,
    t: &TableSnapshot,
    desc: &TableDescription,
) -> Result<(), ToolError> {
    let want: Vec<String> = desc.columns.iter().map(|c| c.name.clone()).collect();
    let mut total: u64 = 0;
    for file_entry in t.data_files() {
        let path = resolve_under(root, &file_entry.path)?;
        let mut reader = open_parquet(&path, &t.table)?;
        let mut count: u64 = 0;
        let mut checked_columns = false;
        for batch in reader.by_ref() {
            let batch = batch.map_err(|e| {
                ToolError::Validation(format!("table {}: parquet read failed: {e}", t.table))
            })?;
            if !checked_columns {
                let names: Vec<String> = batch
                    .schema()
                    .fields()
                    .iter()
                    .map(|f| f.name().as_str().to_string())
                    .collect();
                if names != want {
                    return Err(ToolError::Validation(format!(
                        "table {}: parquet columns do not match the table description",
                        t.table
                    )));
                }
                checked_columns = true;
            }
            count += batch.num_rows() as u64;
        }
        if count != file_entry.row_count {
            return Err(ToolError::Validation(format!(
                "table {}: {} holds {} rows, the manifest declares {}",
                t.table, file_entry.path, count, file_entry.row_count
            )));
        }
        total += count;
    }
    if total != t.row_count {
        return Err(ToolError::Validation(format!(
            "table {}: row count {} does not match the manifest's {}",
            t.table, total, t.row_count
        )));
    }
    Ok(())
}

/// Validate a partial CSV entry: header subset of the description and row
/// count match.
fn validate_csv(root: &Path, t: &TableSnapshot, desc: &TableDescription) -> Result<(), ToolError> {
    let path = resolve_under(root, &t.path)?;
    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .from_path(&path)
        .map_err(|e| ToolError::Validation(format!("table {}: csv open failed: {e}", t.table)))?;
    let headers = reader.headers().map_err(|e| {
        ToolError::Validation(format!("table {}: csv header read failed: {e}", t.table))
    })?;
    if headers.is_empty() {
        return Err(ToolError::Validation(format!(
            "table {}: partial csv has no header columns",
            t.table
        )));
    }
    let desc_cols: Vec<&str> = desc.columns.iter().map(|c| c.name.as_str()).collect();
    let mut seen: Vec<&str> = Vec::new();
    for name in headers.iter() {
        if !desc_cols.contains(&name) {
            return Err(ToolError::Validation(format!(
                "table {}: csv column {name} is not in the table description",
                t.table
            )));
        }
        if seen.contains(&name) {
            return Err(ToolError::Validation(format!(
                "table {}: duplicate csv column {name}",
                t.table
            )));
        }
        seen.push(name);
    }
    let mut count: u64 = 0;
    for record in reader.records() {
        record.map_err(|e| {
            ToolError::Validation(format!("table {}: csv read failed: {e}", t.table))
        })?;
        count += 1;
    }
    if count != t.row_count {
        return Err(ToolError::Validation(format!(
            "table {}: row count {} does not match the manifest's {}",
            t.table, count, t.row_count
        )));
    }
    Ok(())
}

/// Validate a snapshot directory against its manifest; fail closed on any
/// wrongly tagged, missing, truncated or unpublished input.
///
/// See the module documentation for the full checked contract. A missing
/// `manifest.toml` (including an empty data-only directory) is an `Err`.
pub fn validate_snapshot(root: &Path) -> Result<SnapshotManifest, ToolError> {
    let manifest_path = root.join("manifest.toml");
    let text = std::fs::read_to_string(&manifest_path).map_err(|_| {
        ToolError::Validation(format!("missing or unreadable {}", manifest_path.display()))
    })?;
    let manifest: SnapshotManifest =
        toml::from_str(&text).map_err(|e| ToolError::Toml(e.to_string()))?;
    if manifest.snapshot_format_version != 1 {
        return Err(ToolError::Validation(format!(
            "unsupported snapshot format version {}",
            manifest.snapshot_format_version
        )));
    }
    for entry in &manifest.tables {
        let tagged = matches!(
            (entry.mode, entry.format),
            (
                crate::data::manifest::SnapshotMode::Complete,
                crate::data::manifest::SnapshotFormat::Parquet
            ) | (
                crate::data::manifest::SnapshotMode::Partial,
                crate::data::manifest::SnapshotFormat::Csv
            )
        );
        if !tagged {
            return Err(ToolError::Validation(format!(
                "table {}: mode {:?} disagrees with format {:?}",
                entry.table, entry.mode, entry.format
            )));
        }
        let files = entry.data_files();
        for file_entry in &files {
            let path = resolve_under(root, &file_entry.path)?;
            if !path.is_file() {
                return Err(ToolError::Validation(format!(
                    "table {}: data file missing",
                    entry.table
                )));
            }
            let digest = sha256_file(&path)?;
            if digest != file_entry.sha256 {
                return Err(ToolError::Validation(format!(
                    "table {}: SHA-256 mismatch",
                    entry.table
                )));
            }
        }
        if entry.is_chunked() && combined_digest(&files) != entry.sha256 {
            return Err(ToolError::Validation(format!(
                "table {}: chunk list digest does not match the manifest",
                entry.table
            )));
        }
        let desc = read_table_description(root, &entry.table)?;
        match (entry.mode, entry.format) {
            (
                crate::data::manifest::SnapshotMode::Complete,
                crate::data::manifest::SnapshotFormat::Parquet,
            ) => validate_parquet(root, entry, &desc)?,
            (
                crate::data::manifest::SnapshotMode::Partial,
                crate::data::manifest::SnapshotFormat::Csv,
            ) => validate_csv(root, entry, &desc)?,
            _ => unreachable!("mode/format agreement was checked above"),
        }
    }
    Ok(manifest)
}

// ---------------------------------------------------------------------------
// Streaming reader
// ---------------------------------------------------------------------------

/// CSV column decoding kind from a description `data_type`.
fn csv_kind(data_type: &str) -> CsvKind {
    let dt = data_type.to_ascii_lowercase();
    if dt.contains("binary") {
        CsvKind::Binary
    } else if dt.contains("bit") {
        CsvKind::Bit
    } else if matches!(dt.as_str(), "tinyint" | "smallint" | "int" | "bigint") {
        CsvKind::Int
    } else if dt == "float" || dt == "real" {
        CsvKind::Float
    } else {
        CsvKind::Text
    }
}

/// Open one Parquet data file as a bounded-batch record reader.
fn open_parquet(path: &Path, label: &str) -> Result<ParquetRecordBatchReader, ToolError> {
    let file = File::open(path)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| ToolError::Validation(format!("table {label}: parquet open failed: {e}")))?;
    builder
        .with_batch_size(BATCH_ROWS)
        .build()
        .map_err(|e| ToolError::Validation(format!("table {label}: parquet reader failed: {e}")))
}

/// Open one published table snapshot for streaming typed reads.
///
/// For a partial CSV the column decoding kinds come from the table
/// description (`<root>/tables/<schema>.<name>.toml`), which must exist so
/// binary base64 columns are decoded, not left as text.
pub fn open_table_rows(root: &Path, table: &TableSnapshot) -> Result<RowStream, ToolError> {
    let path = resolve_under(root, &table.path)?;
    use crate::data::manifest::{SnapshotFormat, SnapshotMode};
    match (table.mode, table.format) {
        (SnapshotMode::Complete, SnapshotFormat::Parquet) => {
            // Chunk files are resolved up front (a path escape fails
            // closed before any row is read); the first opens now so an
            // unreadable file surfaces here, the rest open lazily.
            let mut files = table
                .data_files()
                .into_iter()
                .map(|f| resolve_under(root, &f.path))
                .collect::<Result<std::collections::VecDeque<_>, _>>()?;
            let first = files.pop_front().unwrap_or(path);
            let reader = open_parquet(&first, &table.table)?;
            Ok(RowStream {
                kind: StreamKind::Parquet {
                    reader,
                    rows: Vec::new().into_iter(),
                    next_files: files,
                    label: table.table.clone(),
                },
            })
        }
        (SnapshotMode::Partial, SnapshotFormat::Csv) => {
            if table.is_chunked() {
                return Err(ToolError::Validation(format!(
                    "table {}: chunked partial CSV snapshots are not supported",
                    table.table
                )));
            }
            let desc = read_table_description(root, &table.table)?;
            let mut reader = ReaderBuilder::new()
                .has_headers(true)
                .from_path(&path)
                .map_err(|e| {
                    ToolError::Validation(format!("table {}: csv open failed: {e}", table.table))
                })?;
            let headers: Vec<String> = reader
                .headers()
                .map_err(|e| {
                    ToolError::Validation(format!(
                        "table {}: csv header read failed: {e}",
                        table.table
                    ))
                })?
                .iter()
                .map(|h| h.to_string())
                .collect();
            let mut kinds = Vec::with_capacity(headers.len());
            for name in &headers {
                let col = desc
                    .columns
                    .iter()
                    .find(|c| &c.name == name)
                    .ok_or_else(|| {
                        ToolError::Validation(format!(
                            "table {}: csv column {name} is not in the table description",
                            table.table
                        ))
                    })?;
                kinds.push(csv_kind(&col.data_type));
            }
            // Header names ride along with the kinds so rows stay keyed by
            // the file's columns (an absent column simply never appears).
            Ok(RowStream {
                kind: StreamKind::Csv {
                    kinds,
                    headers,
                    reader,
                },
            })
        }
        (mode, format) => Err(ToolError::Validation(format!(
            "table {}: mode {mode:?} disagrees with format {format:?}",
            table.table
        ))),
    }
}
