//! Bounded-memory Parquet snapshot writing for complete table backups.
//!
//! # Storage decisions (documented per the backup contract)
//!
//! Every value kind arrives as an owned [`DbValue`] from the session layer:
//!
//! - `BIT` -> Boolean, `TINYINT..BIGINT` -> Int64, `FLOAT` -> Float64
//!   (the same f64 bits, lossless).
//! - `NVARCHAR`/`VARCHAR` -> UTF-8 strings. Arrow/Parquet UTF-8 is Unicode,
//!   so every nvarchar value round-trips exactly.
//! - `NUMERIC`/`DECIMAL` arrives as exact text. It is stored as an UTF-8
//!   **string with decimal metadata** (the description tree keeps precision
//!   and scale per column), which is lossless. A decimal text that is not a
//!   canonical decimal literal (for example an overflow marker) cannot
//!   round-trip losslessly and returns `Err`; it is never silently rounded
//!   or coerced to a float.
//! - Date/time values (including `datetimeoffset` and other CLR-like
//!   kinds) arrive as text and are stored as UTF-8 strings, the same choice
//!   the Python `data_dumper` makes.
//! - `BINARY`/`VARBINARY` -> Parquet binary; byte-exact and lossless.
//!
//! A column whose rows would need two different Parquet storage types is an
//! error naming the table and column, never a silent coercion. Columns that
//! are NULL in every buffered row of the first batch default to nullable
//! UTF-8 (all-NULL), documented here.
//!
//! Rows are streamed in bounded batches ([`BATCH_ROWS`]); a whole table is
//! never loaded into memory.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use futures::{Stream, StreamExt};
use parquet::arrow::ArrowWriter;
use tracing_indicatif::span_ext::IndicatifSpanExt;
use sha2::{Digest, Sha256};

use crate::db::{DbRow, DbValue};
use crate::error::ToolError;

/// Upper bound of rows buffered before one RecordBatch is flushed.
const BATCH_ROWS: usize = 10_000;

/// Parquet storage kind of one column, fixed by the first non-null value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Bool,
    Int,
    Float,
    Text,
    Bytes,
}

/// One buffered cell of the current batch.
#[derive(Debug, Clone)]
enum Cell {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

/// True when `s` is a canonical decimal literal (`-?[0-9]+(\.[0-9]+)?`).
///
/// Values like overflow markers or partial parses cannot round-trip
/// losslessly and are rejected instead of coerced.
fn is_canonical_decimal(s: &str) -> bool {
    let body = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('+'))
        .unwrap_or(s);
    let mut parts = body.split('.');
    let int_part = parts.next().unwrap_or_default();
    let frac = parts.next();
    if parts.next().is_some() || int_part.is_empty() {
        return false;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match frac {
        None => true,
        Some(f) => !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// Convert one value, rejecting anything that cannot be stored losslessly.
fn value_cell(label: &str, value: &DbValue) -> Result<Option<Cell>, ToolError> {
    match value {
        DbValue::Null => Ok(None),
        DbValue::Bool(b) => Ok(Some(Cell::Bool(*b))),
        DbValue::I64(v) => Ok(Some(Cell::Int(*v))),
        DbValue::F64(v) => Ok(Some(Cell::Float(*v))),
        // Row values are never logged; the error names the column only.
        DbValue::Decimal(s) => {
            if !is_canonical_decimal(s) {
                return Err(ToolError::Unsupported(format!(
                    "column {label}: decimal value cannot be stored losslessly in Parquet"
                )));
            }
            Ok(Some(Cell::Text(s.clone())))
        }
        DbValue::DateTime(s) | DbValue::Text(s) => Ok(Some(Cell::Text(s.clone()))),
        DbValue::Bytes(b) => Ok(Some(Cell::Bytes(b.clone()))),
    }
}

fn cell_kind(cell: &Cell) -> ColKind {
    match cell {
        Cell::Bool(_) => ColKind::Bool,
        Cell::Int(_) => ColKind::Int,
        Cell::Float(_) => ColKind::Float,
        Cell::Text(_) => ColKind::Text,
        Cell::Bytes(_) => ColKind::Bytes,
    }
}

fn kind_dtype(kind: ColKind) -> DataType {
    match kind {
        ColKind::Bool => DataType::Boolean,
        ColKind::Int => DataType::Int64,
        ColKind::Float => DataType::Float64,
        ColKind::Text => DataType::Utf8,
        ColKind::Bytes => DataType::Binary,
    }
}

/// Build one column array from the buffered rows of the current batch.
fn cells_to_array(kind: ColKind, rows: &[Vec<Option<Cell>>], i: usize) -> ArrayRef {
    match kind {
        ColKind::Bool => {
            let v: Vec<Option<bool>> = rows
                .iter()
                .map(|r| match r[i].as_ref() {
                    Some(Cell::Bool(b)) => Some(*b),
                    _ => None,
                })
                .collect();
            Arc::new(BooleanArray::from(v))
        }
        ColKind::Int => {
            let v: Vec<Option<i64>> = rows
                .iter()
                .map(|r| match r[i].as_ref() {
                    Some(Cell::Int(n)) => Some(*n),
                    _ => None,
                })
                .collect();
            Arc::new(Int64Array::from(v))
        }
        ColKind::Float => {
            let v: Vec<Option<f64>> = rows
                .iter()
                .map(|r| match r[i].as_ref() {
                    Some(Cell::Float(f)) => Some(*f),
                    _ => None,
                })
                .collect();
            Arc::new(Float64Array::from(v))
        }
        ColKind::Text => {
            let v: Vec<Option<&str>> = rows
                .iter()
                .map(|r| match r[i].as_ref() {
                    Some(Cell::Text(s)) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            Arc::new(StringArray::from(v))
        }
        ColKind::Bytes => {
            let v: Vec<Option<&[u8]>> = rows
                .iter()
                .map(|r| match r[i].as_ref() {
                    Some(Cell::Bytes(b)) => Some(b.as_slice()),
                    _ => None,
                })
                .collect();
            Arc::new(BinaryArray::from(v))
        }
    }
}

/// Stream every row of one table into a Parquet file at `tmp_path`.
///
/// Rows are consumed from `stream` in bounded batches and written as one
/// RecordBatch per [`BATCH_ROWS`] rows. The returned pair is the validated
/// row count and the SHA-256 hex digest of the written file; the caller
/// renames the temp file only after this succeeds, so a half-written file
/// is never published under its final name.
#[tracing::instrument(level = "info", skip_all, fields(table = table_label))]
pub(crate) async fn write_table_parquet<'a>(
    table_label: &str,
    columns: &[String],
    tmp_path: &Path,
    stream: &mut Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>>,
) -> Result<(u64, String), ToolError> {
    // Progress: one bar per table, counting streamed rows. The total row
    // count is not known up front, so this stays a spinner until done.
    let span = tracing::Span::current();
    span.pb_set_message(table_label);
    span.pb_set_style(&crate::progress::rows_style());
    let mut file_opt: Option<File> = Some(File::create(tmp_path)?);
    let mut kinds: Vec<Option<ColKind>> = vec![None; columns.len()];
    let mut schema: Option<SchemaRef> = None;
    let mut writer: Option<ArrowWriter<File>> = None;
    let mut pending: Vec<Vec<Option<Cell>>> = Vec::new();
    let mut rows_total: u64 = 0;

    // Create the writer (and fix the schema) from the kinds seen so far.
    macro_rules! ensure_writer {
        () => {
            if writer.is_none() {
                let fields = columns
                    .iter()
                    .zip(&kinds)
                    .map(|(name, k)| {
                        Field::new(name.clone(), kind_dtype(k.unwrap_or(ColKind::Text)), true)
                    })
                    .collect::<Vec<_>>();
                let s: SchemaRef = Arc::new(Schema::new(fields));
                let f = file_opt
                    .take()
                    .ok_or_else(|| ToolError::Other("parquet writer already created".into()))?;
                writer = Some(
                    ArrowWriter::try_new(f, s.clone(), None)
                        .map_err(|e| ToolError::Other(format!("parquet writer: {e}")))?,
                );
                schema = Some(s);
            }
        };
    }

    while let Some(item) = stream.next().await {
        let row = item?;
        if row.values.len() != columns.len() {
            return Err(ToolError::Validation(format!(
                "table {table_label}: row has {} values for {} columns",
                row.values.len(),
                columns.len()
            )));
        }
        let mut cells: Vec<Option<Cell>> = Vec::with_capacity(columns.len());
        for (i, value) in row.values.iter().enumerate() {
            let label = format!("{table_label}.{}", columns[i]);
            let cell = value_cell(&label, value)?;
            if let Some(c) = &cell {
                let k = cell_kind(c);
                match kinds[i] {
                    Some(fixed) if fixed != k => {
                        return Err(ToolError::Unsupported(format!(
                            "column {label}: value kind cannot be stored losslessly in the \
                             column's Parquet type"
                        )));
                    }
                    None => kinds[i] = Some(k),
                    _ => {}
                }
            }
            cells.push(cell);
        }
        pending.push(cells);
        rows_total += 1;
        if pending.len() >= BATCH_ROWS {
            ensure_writer!();
            write_batch(
                writer.as_mut().expect("writer"),
                schema.as_ref().expect("schema"),
                &kinds,
                &pending,
            )?;
            span.pb_inc(pending.len() as u64);
            pending.clear();
        }
    }

    ensure_writer!();
    if !pending.is_empty() {
        write_batch(
            writer.as_mut().expect("writer"),
            schema.as_ref().expect("schema"),
            &kinds,
            &pending,
        )?;
    }
    writer
        .take()
        .expect("writer")
        .close()
        .map_err(|e| ToolError::Other(format!("parquet close: {e}")))?;

    // Validation: digest the published candidate file before the caller
    // renames it into place.
    let sha = sha256_file(tmp_path)?;
    Ok((rows_total, sha))
}

/// Flush one bounded batch as a RecordBatch.
fn write_batch(
    writer: &mut ArrowWriter<File>,
    schema: &SchemaRef,
    kinds: &[Option<ColKind>],
    rows: &[Vec<Option<Cell>>],
) -> Result<(), ToolError> {
    let arrays: Vec<ArrayRef> = (0..kinds.len())
        .map(|i| cells_to_array(kinds[i].unwrap_or(ColKind::Text), rows, i))
        .collect();
    let batch = RecordBatch::try_new(schema.clone(), arrays)
        .map_err(|e| ToolError::Other(format!("record batch: {e}")))?;
    writer
        .write(&batch)
        .map_err(|e| ToolError::Other(format!("parquet write: {e}")))?;
    Ok(())
}

/// SHA-256 hex digest of a file, read in bounded chunks.
fn sha256_file(path: &Path) -> Result<String, ToolError> {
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
