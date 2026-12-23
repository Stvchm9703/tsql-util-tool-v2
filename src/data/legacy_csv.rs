//! Explicit, confirmed conversion of legacy complete CSV snapshots into
//! validated complete Parquet with a provenance manifest.
//!
//! # Legacy encoding (from `backup/data_dumper.py`)
//!
//! - the `__NULL__` sentinel means SQL NULL;
//! - BINARY/VARBINARY values are base64 text;
//! - all other values are plain text.
//!
//! The conversion is never implicit: `confirm_complete = false` writes
//! nothing and returns `Err`, because completeness of an old CSV snapshot
//! can never be inferred merely because the older tool wrote one. With
//! `true`, the source header must exactly match the table description, the
//! cells are decoded per the legacy rules above, and the result is written
//! as Parquet (`<dest>/data/<schema>.<name>.parquet`) through a temp file,
//! published with a `manifest.toml` entry recording provenance: the source
//! file name and its SHA-256 digest. Rows stream in bounded batches.

use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use csv::ReaderBuilder;
use parquet::arrow::ArrowWriter;

use crate::data::manifest::{
    SnapshotFormat, SnapshotManifest, SnapshotMode, SnapshotProvenance, TableSnapshot,
};
use crate::data::snapshot::sha256_file;
use crate::description::TableDescription;
use crate::error::ToolError;

/// Upper bound of rows buffered before one RecordBatch is flushed.
const BATCH_ROWS: usize = 1024;

/// Arrow storage kind of one column, fixed by the description `data_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Bool,
    Int,
    Float,
    Text,
    Bytes,
}

/// One buffered cell of the current batch; `None` is SQL NULL.
#[derive(Debug, Clone)]
enum Cell {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

fn col_kind(data_type: &str) -> ColKind {
    let dt = data_type.to_ascii_lowercase();
    if dt.contains("binary") {
        ColKind::Bytes
    } else if dt.contains("bit") {
        ColKind::Bool
    } else if matches!(dt.as_str(), "tinyint" | "smallint" | "int" | "bigint") {
        ColKind::Int
    } else if dt == "float" || dt == "real" {
        ColKind::Float
    } else {
        // Decimal/date-time and all text kinds stay exact text, the same
        // storage choice the complete Parquet backup makes.
        ColKind::Text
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

/// Decode one legacy CSV cell; `__NULL__` is NULL, binary is base64 text.
fn legacy_cell(kind: ColKind, cell: &str, col: &str) -> Result<Option<Cell>, ToolError> {
    if cell == "__NULL__" {
        return Ok(None);
    }
    let bad = |why: &str| ToolError::Validation(format!("column {col}: {why}"));
    match kind {
        ColKind::Bool => match cell {
            "0" => Ok(Some(Cell::Bool(false))),
            "1" => Ok(Some(Cell::Bool(true))),
            _ => Err(bad("invalid bit value")),
        },
        ColKind::Int => cell
            .parse::<i64>()
            .map(|v| Some(Cell::Int(v)))
            .map_err(|_| bad("invalid integer value")),
        ColKind::Float => cell
            .parse::<f64>()
            .map(|v| Some(Cell::Float(v)))
            .map_err(|_| bad("invalid float value")),
        ColKind::Bytes => {
            let bytes = STANDARD
                .decode(cell.as_bytes())
                .map_err(|e| bad(&format!("invalid base64 binary value: {e}")))?;
            Ok(Some(Cell::Bytes(bytes)))
        }
        ColKind::Text => Ok(Some(Cell::Text(cell.to_string()))),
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

/// Flush the buffered rows as one bounded RecordBatch.
fn flush_batch(
    writer: &mut ArrowWriter<File>,
    schema: &SchemaRef,
    kinds: &[ColKind],
    cells: &mut Vec<Vec<Option<Cell>>>,
) -> Result<(), ToolError> {
    if cells.is_empty() {
        return Ok(());
    }
    let cols: Vec<ArrayRef> = (0..kinds.len())
        .map(|j| cells_to_array(kinds[j], cells, j))
        .collect();
    let batch = RecordBatch::try_new(schema.clone(), cols)
        .map_err(|e| ToolError::Other(format!("parquet batch: {e}")))?;
    writer
        .write(&batch)
        .map_err(|e| ToolError::Other(format!("parquet write: {e}")))?;
    cells.clear();
    Ok(())
}

/// Write `manifest.toml` atomically: content to a temp file, then rename.
fn write_manifest_atomic(dest: &Path, manifest: &SnapshotManifest) -> Result<(), ToolError> {
    let text = toml::to_string_pretty(manifest).map_err(|e| ToolError::Toml(e.to_string()))?;
    let tmp = dest.join("manifest.toml.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, dest.join("manifest.toml"))?;
    Ok(())
}

/// Convert a legacy complete CSV snapshot into a validated complete Parquet
/// snapshot with a provenance manifest entry.
///
/// `confirm_complete = false` writes nothing and returns `Err`. See the
/// module documentation for the encoding rules and publication order.
pub fn convert_legacy_csv(
    source: &Path,
    table: &TableDescription,
    dest: &Path,
    confirm_complete: bool,
) -> Result<TableSnapshot, ToolError> {
    if !confirm_complete {
        return Err(ToolError::Validation(
            "legacy csv conversion requires explicit confirmation that the \
             source is a complete snapshot; refusing to write anything"
                .into(),
        ));
    }

    // Header must match the table description exactly, in order.
    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .from_path(source)
        .map_err(|e| ToolError::Validation(format!("legacy csv open failed: {e}")))?;
    let headers: Vec<String> = reader
        .headers()
        .map_err(|e| ToolError::Validation(format!("legacy csv header read failed: {e}")))?
        .iter()
        .map(|h| h.to_string())
        .collect();
    let want: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    if headers != want {
        return Err(ToolError::Validation(
            "legacy csv header does not match the table description".into(),
        ));
    }
    let kinds: Vec<ColKind> = table
        .columns
        .iter()
        .map(|c| col_kind(&c.data_type))
        .collect();

    // Publish through a temp file; the final path appears only after the
    // whole conversion succeeded.
    let label = format!("{}.{}", table.schema, table.name);
    fs::create_dir_all(dest.join("data"))?;
    let rel = format!("data/{label}.parquet");
    let final_path = dest.join(&rel);
    let tmp_path = dest.join(format!("{rel}.tmp"));
    let fields: Vec<Field> = table
        .columns
        .iter()
        .zip(&kinds)
        .map(|(c, k)| Field::new(c.name.clone(), kind_dtype(*k), true))
        .collect();
    let schema: SchemaRef = Arc::new(Schema::new(fields));
    let mut writer = ArrowWriter::try_new(File::create(&tmp_path)?, schema.clone(), None)
        .map_err(|e| ToolError::Other(format!("parquet writer: {e}")))?;

    let mut cells: Vec<Vec<Option<Cell>>> = Vec::new();
    let mut row_count: u64 = 0;
    for record in reader.records() {
        let record =
            record.map_err(|e| ToolError::Validation(format!("legacy csv read failed: {e}")))?;
        if record.len() != headers.len() {
            return Err(ToolError::Validation(format!(
                "legacy csv row has {} cells for {} columns",
                record.len(),
                headers.len()
            )));
        }
        let mut row = Vec::with_capacity(kinds.len());
        for (i, kind) in kinds.iter().enumerate() {
            let cell = record.get(i).unwrap_or_default();
            row.push(legacy_cell(*kind, cell, &table.columns[i].name)?);
        }
        cells.push(row);
        row_count += 1;
        if cells.len() >= BATCH_ROWS {
            flush_batch(&mut writer, &schema, &kinds, &mut cells)?;
        }
    }
    flush_batch(&mut writer, &schema, &kinds, &mut cells)?;
    writer
        .close()
        .map_err(|e| ToolError::Other(format!("parquet close: {e}")))?;

    let sha256 = sha256_file(&tmp_path)?;
    fs::rename(&tmp_path, &final_path)?;

    // Manifest entry with provenance: source file name and its digest.
    let source_name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let source_sha256 = sha256_file(source)?;
    let mut manifest = match std::fs::read_to_string(dest.join("manifest.toml")) {
        Ok(text) => toml::from_str(&text).map_err(|e| ToolError::Toml(e.to_string()))?,
        Err(_) => SnapshotManifest {
            snapshot_format_version: 1,
            engine: "sqlserver".to_string(),
            dialect: "tsql".to_string(),
            tables: Vec::new(),
        },
    };
    manifest.tables.retain(|t| t.table != label);
    let entry = TableSnapshot {
        table: label,
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        path: rel,
        row_count,
        sha256,
        provenance: Some(SnapshotProvenance {
            source_file: source_name,
            source_sha256,
        }),
        files: Vec::new(),
    };
    manifest.tables.push(entry.clone());
    write_manifest_atomic(dest, &manifest)?;
    Ok(entry)
}
