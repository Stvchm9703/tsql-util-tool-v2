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
//! never loaded into memory. A table larger than the configured chunk size
//! is written as a series of chunk files (see [`write_table_parquet`]), so
//! neither memory nor any single file grows with the table.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use futures::{Stream, StreamExt};
use parquet::arrow::ArrowWriter;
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

/// One finished chunk file, still under its temp name.
#[derive(Debug)]
pub(crate) struct WrittenChunk {
    /// Temp path the chunk was written to; the caller renames it.
    pub tmp_path: PathBuf,
    /// Validated row count of the chunk.
    pub rows: u64,
    /// Rows whose text values contained U+FFFD — invalid text the
    /// driver replaced at decode time (see the session's lossy UTF-16
    /// decoding). Counted per row, not per occurrence.
    pub lossy_values: u64,
    /// SHA-256 hex digest of the chunk file.
    pub sha256: String,
}

/// Temp path of chunk `index` (1-based) under the table's `base` path
/// (`<dest>/data/<schema>.<table>`).
pub(crate) fn chunk_tmp_path(base: &Path, index: usize) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".part{index:05}.parquet.tmp"));
    PathBuf::from(os)
}

/// Temp base stem of range job `part` (1-based) of a split table: its
/// chunk files are written as `<base>.rNNNN.partNNNNN.parquet.tmp`, so
/// the parts of one table never collide with each other or with a
/// whole table's own chunk temp names. The caller assembles the parts
/// and publishes them under the table's real part names.
pub(crate) fn range_tmp_base(base: &Path, part: usize) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".r{part:04}"));
    PathBuf::from(os)
}

/// Stream every row of one table into one or more Parquet chunk files.
///
/// Rows are consumed from `stream` in bounded batches and written as one
/// RecordBatch per [`BATCH_ROWS`] rows. When `chunk_rows` is non-zero a
/// chunk is closed after exactly that many rows and the next file is
/// started, so a table of any size becomes a series of bounded files; `0`
/// writes a single file. An empty table yields one empty chunk. Each
/// returned chunk carries its validated row count and SHA-256; the caller
/// renames the temp files only after this succeeds, so a half-written file
/// is never published under its final name. Temp files of a failed run are
/// removed here.
///
/// `on_chunk(index)` is called (1-based) when a chunk file is opened and
/// `on_rows(n)` after every flushed batch, for progress reporting.
pub(crate) async fn write_table_parquet<'a>(
    table_label: &str,
    columns: &[String],
    base: &Path,
    chunk_rows: u64,
    stream: &mut Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>>,
    on_chunk: &(dyn Fn(usize) + Sync),
    on_rows: &(dyn Fn(u64) + Sync),
) -> Result<Vec<WrittenChunk>, ToolError> {
    let mut chunks: Vec<WrittenChunk> = Vec::new();
    let result = write_chunks(
        table_label,
        columns,
        base,
        chunk_rows,
        stream,
        on_chunk,
        on_rows,
        &mut chunks,
    )
    .await;
    if result.is_err() {
        for c in &chunks {
            let _ = std::fs::remove_file(&c.tmp_path);
        }
        // The chunk in flight when the error hit.
        let _ = std::fs::remove_file(chunk_tmp_path(base, chunks.len() + 1));
    }
    result.map(|()| chunks)
}

#[allow(clippy::too_many_arguments)]
async fn write_chunks<'a>(
    table_label: &str,
    columns: &[String],
    base: &Path,
    chunk_rows: u64,
    stream: &mut Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>>,
    on_chunk: &(dyn Fn(usize) + Sync),
    on_rows: &(dyn Fn(u64) + Sync),
    chunks: &mut Vec<WrittenChunk>,
) -> Result<(), ToolError> {
    // Column storage kinds persist across chunks, so every chunk of one
    // table agrees on its Parquet types once a non-null value fixed them.
    let mut kinds: Vec<Option<ColKind>> = vec![None; columns.len()];
    let mut exhausted = false;

    while !exhausted {
        let index = chunks.len() + 1;
        let tmp_path = chunk_tmp_path(base, index);
        if index == 1 {
            on_chunk(1);
        }
        let mut file_opt: Option<File> = Some(File::create(&tmp_path)?);
        let mut schema: Option<SchemaRef> = None;
        let mut writer: Option<ArrowWriter<File>> = None;
        let mut pending: Vec<Vec<Option<Cell>>> = Vec::new();
        let mut rows_in_chunk: u64 = 0;
        let mut lossy_in_chunk: u64 = 0;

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

        loop {
            // Never buffer past the chunk boundary: the chunk closes after
            // exactly `chunk_rows` rows.
            if chunk_rows != 0 && rows_in_chunk >= chunk_rows {
                break;
            }
            let Some(item) = stream.next().await else {
                exhausted = true;
                break;
            };
            let row = item?;
            if row.values.len() != columns.len() {
                return Err(ToolError::Validation(format!(
                    "table {table_label}: row has {} values for {} columns",
                    row.values.len(),
                    columns.len()
                )));
            }
            let mut cells: Vec<Option<Cell>> = Vec::with_capacity(columns.len());
            let mut row_lossy = false;
            for (i, value) in row.values.iter().enumerate() {
                let label = format!("{table_label}.{}", columns[i]);
                let cell = value_cell(&label, value)?;
                // Invalid UTF-16 was already replaced by the driver at
                // decode time; count the row (once, never the value) so
                // the caller can warn about replaced text without ever
                // logging a value.
                if !row_lossy && matches!(&cell, Some(Cell::Text(s)) if s.contains('\u{FFFD}')) {
                    row_lossy = true;
                }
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
            if row_lossy {
                lossy_in_chunk += 1;
            }
            pending.push(cells);
            rows_in_chunk += 1;
            if rows_in_chunk == 1 && index > 1 {
                // Announce a later chunk only once it holds a row, so a
                // trailing empty file never shows up in progress.
                on_chunk(index);
            }
            if pending.len() >= BATCH_ROWS {
                ensure_writer!();
                write_batch(
                    writer.as_mut().expect("writer"),
                    schema.as_ref().expect("schema"),
                    &kinds,
                    &pending,
                )?;
                on_rows(pending.len() as u64);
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
            on_rows(pending.len() as u64);
        }
        writer
            .take()
            .expect("writer")
            .close()
            .map_err(|e| ToolError::Other(format!("parquet close: {e}")))?;

        // A chunk that closed exactly on the boundary of an exhausted
        // stream leaves one empty trailing file; drop it instead of
        // publishing it, unless it is the table's only file.
        if rows_in_chunk == 0 && !chunks.is_empty() {
            let _ = std::fs::remove_file(&tmp_path);
            break;
        }

        // Validation: digest the candidate file before the caller renames
        // it into place.
        let sha256 = sha256_file(&tmp_path)?;
        chunks.push(WrittenChunk {
            tmp_path,
            rows: rows_in_chunk,
            lossy_values: lossy_in_chunk,
            sha256,
        });
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    /// Write `rows` of one table through [`write_table_parquet`] into a
    /// fresh scratch directory; the chunk temp files are removed after.
    async fn write_rows(columns: &[&str], rows: Vec<DbRow>) -> Vec<WrittenChunk> {
        let dir = std::env::temp_dir().join(format!("tsql_parquet_lossy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let names: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
        let items = rows.into_iter().map(Ok::<DbRow, ToolError>);
        let mut stream: Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send>> =
            Box::pin(stream::iter(items));
        let chunks = write_table_parquet(
            "dbo.items",
            &names,
            &dir.join("dbo.items"),
            0,
            &mut stream,
            &|_| {},
            &|_| {},
        )
        .await
        .unwrap();
        for chunk in &chunks {
            let _ = std::fs::remove_file(&chunk.tmp_path);
        }
        chunks
    }

    /// One `(id, name)` text row.
    fn text_row(id: i64, name: &str) -> DbRow {
        DbRow {
            columns: vec!["id".into(), "name".into()],
            values: vec![DbValue::I64(id), DbValue::Text(name.into())],
        }
    }

    #[tokio::test]
    async fn replaced_characters_are_counted() {
        // One row with a replaced character, one clean row, and one row
        // whose text carries two replacement characters: rows are
        // counted, not occurrences.
        let chunks = write_rows(
            &["id", "name"],
            vec![
                text_row(1, "a\u{FFFD}"),
                text_row(2, "clean"),
                text_row(3, "x\u{FFFD}y\u{FFFD}"),
            ],
        )
        .await;
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].lossy_values, 2);

        // Clean text counts nothing.
        let clean = write_rows(&["id", "name"], vec![text_row(1, "a"), text_row(2, "b")]).await;
        assert_eq!(clean[0].lossy_values, 0);
    }
}
