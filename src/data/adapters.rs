//! Excel/JSON data interchange adapters for table snapshots.
//!
//! Excel crate choice (verified against the pinned crate sources): reading
//! uses `calamine 0.26`, whose `Data` enum distinguishes Int, Float, String,
//! Bool, DateTime and Empty cells; writing uses `rust_xlsxwriter 0.64`,
//! which writes string, number, boolean and datetime cells. Together they
//! round-trip int, decimal-as-text, datetime-as-text, bool, text and
//! binary-as-base64-text values.
//!
//! Safety contract:
//!
//! - Imported data is ALWAYS a partial snapshot: [`import_patch`] publishes
//!   a partial CSV snapshot entry (`mode = Partial`); no file extension or
//!   row count can ever promote it to complete.
//! - Excel blank cells follow the caller's explicit [`NullPolicy`]; there is
//!   no default policy.
//! - A cell whose type cannot be represented losslessly in the column's SQL
//!   type (for example a float cell for `decimal(38,10)`, or a typed date
//!   cell whose float-backed Excel storage could lose precision) is an
//!   explicit error naming sheet/row/column; never a silent loss.
//! - The adapters never touch the canonical description tree: an imported
//!   patch publishes its own table description copy inside the destination
//!   snapshot root, the same `tables/<schema>.<name>.toml` contract that
//!   `open_table_rows` reads.

use std::fs::File;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use calamine::{Data as Cell, Reader, Xlsx};
use rust_xlsxwriter::Workbook;
use serde_json::{Map, Number as JsonNumber, Value};

use crate::data::manifest::{SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot};
use crate::data::snapshot::{TypedRow, TypedValue, open_table_rows, sha256_file};
use crate::description::TableDescription;
use crate::error::ToolError;

/// Interchange format of imported/exported table data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataInterchange {
    /// JSON object document with `columns` and `rows`.
    Json,
    /// Excel workbook: header row plus one row per record.
    Excel,
}

/// Explicit policy for blank (absent/empty) Excel or null JSON cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullPolicy {
    /// A blank cell means an explicit SQL NULL.
    BlankIsNull,
    /// A blank cell means the empty string; rejected for non-text columns.
    BlankIsEmptyString,
    /// A blank cell is an error naming sheet/row/column.
    BlankIsError,
}

// ---------------------------------------------------------------------------
// Column typing (mirrors the partial CSV decoding kinds)
// ---------------------------------------------------------------------------

/// SQL storage kind a cell must fit into, from the description `data_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Bit,
    Int,
    Float,
    Binary,
    Text,
}

fn col_kind(data_type: &str) -> ColKind {
    let dt = data_type.to_ascii_lowercase();
    if dt.contains("binary") {
        ColKind::Binary
    } else if dt.contains("bit") {
        ColKind::Bit
    } else if matches!(dt.as_str(), "tinyint" | "smallint" | "int" | "bigint") {
        ColKind::Int
    } else if dt == "float" || dt == "real" {
        ColKind::Float
    } else {
        // decimal/money/date-time/varchar etc. are carried as text, the
        // same storage choice the complete Parquet backup makes.
        ColKind::Text
    }
}

/// Resolve the column list of a table description and its kinds.
fn describe_columns(
    table: &TableDescription,
    columns: &[String],
) -> Result<Vec<ColKind>, ToolError> {
    let mut kinds = Vec::with_capacity(columns.len());
    for name in columns {
        let col = table
            .columns
            .iter()
            .find(|c| &c.name == name)
            .ok_or_else(|| {
                ToolError::Validation(format!("column {name} is not in the table description"))
            })?;
        kinds.push(col_kind(&col.data_type));
    }
    Ok(kinds)
}

fn reject_duplicates(columns: &[String]) -> Result<(), ToolError> {
    for (i, name) in columns.iter().enumerate() {
        if columns[..i].contains(name) {
            return Err(ToolError::Validation(format!("duplicate column {name}")));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON patch reading
// ---------------------------------------------------------------------------

/// Decode one JSON cell under the column kind and the null policy.
fn json_cell(
    value: &Value,
    kind: ColKind,
    col: &str,
    row_no: usize,
    policy: NullPolicy,
) -> Result<TypedValue, ToolError> {
    let bad =
        |why: &str| ToolError::Validation(format!("json patch: row {row_no} column {col}: {why}"));
    if value.is_null() {
        return match policy {
            NullPolicy::BlankIsNull => Ok(TypedValue::Null),
            NullPolicy::BlankIsEmptyString => match kind {
                ColKind::Text => Ok(TypedValue::Text(String::new())),
                _ => Err(bad(
                    "null cannot become an empty string of a non-text column",
                )),
            },
            NullPolicy::BlankIsError => Err(bad("null value rejected by BlankIsError policy")),
        };
    }
    match (kind, value) {
        (ColKind::Bit, Value::Bool(b)) => Ok(TypedValue::Bool(*b)),
        (ColKind::Int, Value::Number(n)) => n
            .as_i64()
            .map(TypedValue::Int)
            .ok_or_else(|| bad("float value is not losslessly representable as an integer")),
        (ColKind::Float, Value::Number(n)) => n
            .as_f64()
            .map(TypedValue::Float)
            .ok_or_else(|| bad("value is not a float")),
        (ColKind::Binary, Value::Object(m)) if m.len() == 1 && m.contains_key("base64") => {
            match &m["base64"] {
                Value::String(s) => STANDARD
                    .decode(s.as_bytes())
                    .map(TypedValue::Bytes)
                    .map_err(|_| bad("invalid base64 binary value")),
                _ => Err(bad("base64 value must be a string")),
            }
        }
        (ColKind::Text, Value::String(s)) => Ok(TypedValue::Text(s.clone())),
        _ => Err(bad(
            "value type is not losslessly representable in the column's SQL type",
        )),
    }
}

/// Read a JSON patch document: `{"table": ..., "columns": [...], "rows": [...]}`.
fn read_json_patch(
    input: &Path,
    table: &TableDescription,
    policy: NullPolicy,
) -> Result<(Vec<String>, Vec<Vec<TypedValue>>), ToolError> {
    let bytes = std::fs::read(input)?;
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|e| ToolError::Validation(format!("json patch: invalid JSON: {e}")))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| ToolError::Validation("json patch: top level must be an object".into()))?;
    let label = format!("{}.{}", table.schema, table.name);
    match obj.get("table") {
        Some(Value::String(t)) if t == &label => {}
        _ => {
            return Err(ToolError::Validation(format!(
                "json patch: table field must be \"{label}\""
            )));
        }
    }
    let columns: Vec<String> = obj
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::Validation("json patch: columns must be a string array".into()))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| ToolError::Validation("json patch: columns must be strings".into()))
        })
        .collect::<Result<_, _>>()?;
    if columns.is_empty() {
        return Err(ToolError::Validation(
            "json patch: columns must not be empty".into(),
        ));
    }
    reject_duplicates(&columns)?;
    let kinds = describe_columns(table, &columns)?;
    let rows_v = obj
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::Validation("json patch: rows must be an array".into()))?;
    let mut rows = Vec::with_capacity(rows_v.len());
    for (i, rv) in rows_v.iter().enumerate() {
        let ro = rv.as_object().ok_or_else(|| {
            ToolError::Validation(format!("json patch: row {} is not an object", i + 1))
        })?;
        let mut vals = Vec::with_capacity(columns.len());
        for (name, kind) in columns.iter().zip(&kinds) {
            let cell = ro.get(name.as_str()).ok_or_else(|| {
                ToolError::Validation(format!("json patch: row {} column {name}: missing", i + 1))
            })?;
            vals.push(json_cell(cell, *kind, name, i + 1, policy)?);
        }
        rows.push(vals);
    }
    Ok((columns, rows))
}

// ---------------------------------------------------------------------------
// Excel patch reading
// ---------------------------------------------------------------------------

/// Decode one Excel cell under the column kind and the null policy.
fn excel_cell(
    cell: Option<&Cell>,
    kind: ColKind,
    sheet: &str,
    row: u32,
    col: &str,
    policy: NullPolicy,
) -> Result<TypedValue, ToolError> {
    let bad =
        |why: &str| ToolError::Validation(format!("sheet {sheet:?} row {row} column {col}: {why}"));
    let cell = match cell {
        None | Some(Cell::Empty) => {
            return match policy {
                NullPolicy::BlankIsNull => Ok(TypedValue::Null),
                NullPolicy::BlankIsEmptyString => match kind {
                    ColKind::Text => Ok(TypedValue::Text(String::new())),
                    _ => Err(bad(
                        "blank cell cannot become an empty string of a non-text column",
                    )),
                },
                NullPolicy::BlankIsError => Err(bad("blank cell rejected by BlankIsError policy")),
            };
        }
        Some(c) => c,
    };
    match (kind, cell) {
        (ColKind::Bit, Cell::Bool(b)) => Ok(TypedValue::Bool(*b)),
        (ColKind::Bit, Cell::String(s)) => match s.as_str() {
            "0" => Ok(TypedValue::Bool(false)),
            "1" => Ok(TypedValue::Bool(true)),
            _ => Err(bad("text is not a bit value")),
        },
        (ColKind::Int, Cell::Int(i)) => Ok(TypedValue::Int(*i)),
        // Excel stores every number as a float; an integral float within
        // 2^53 converts back to i64 losslessly (non-integral or oversized
        // floats still fall through to the explicit error below).
        (ColKind::Int, Cell::Float(f))
            if f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 =>
        {
            Ok(TypedValue::Int(*f as i64))
        }
        (ColKind::Int, Cell::String(s)) => s
            .parse::<i64>()
            .map(TypedValue::Int)
            .map_err(|_| bad("text is not an exact integer")),
        (ColKind::Float, Cell::Float(f)) => Ok(TypedValue::Float(*f)),
        (ColKind::Float, Cell::Int(i)) => Ok(TypedValue::Float(*i as f64)),
        (ColKind::Float, Cell::String(s)) => s
            .parse::<f64>()
            .map(TypedValue::Float)
            .map_err(|_| bad("text is not a float")),
        (ColKind::Binary, Cell::String(s)) => STANDARD
            .decode(s.as_bytes())
            .map(TypedValue::Bytes)
            .map_err(|_| bad("invalid base64 binary value")),
        (ColKind::Text, Cell::String(s)) => Ok(TypedValue::Text(s.clone())),
        (ColKind::Text, Cell::Int(i)) => Ok(TypedValue::Text(i.to_string())),
        // Everything else — floats and float-backed dates in text columns,
        // floats in integer columns, typed dates, error cells — is an
        // explicit losslessness error, never a silent conversion.
        _ => Err(bad(
            "cell type is not losslessly representable in the column's SQL type",
        )),
    }
}

/// Read an Excel patch workbook: header row plus data rows of the first sheet.
fn read_excel_patch(
    input: &Path,
    table: &TableDescription,
    policy: NullPolicy,
) -> Result<(Vec<String>, Vec<Vec<TypedValue>>), ToolError> {
    let mut xl: Xlsx<File> = Xlsx::new(File::open(input)?)
        .map_err(|e| ToolError::Validation(format!("excel patch: workbook open failed: {e}")))?;
    let sheet =
        xl.sheet_names().into_iter().next().ok_or_else(|| {
            ToolError::Validation("excel patch: workbook has no worksheet".into())
        })?;
    let range = xl.worksheet_range(&sheet).map_err(|e| {
        ToolError::Validation(format!("excel patch: sheet {sheet:?} read failed: {e}"))
    })?;
    let (start_row, _) = range
        .start()
        .ok_or_else(|| ToolError::Validation(format!("excel patch: sheet {sheet:?} is empty")))?;
    let (end_row, end_col) = range
        .end()
        .ok_or_else(|| ToolError::Validation(format!("excel patch: sheet {sheet:?} is empty")))?;

    // Header row (relative row 0 of the used range).
    let mut columns: Vec<String> = Vec::new();
    for c in 0..=(end_col as usize) {
        match range.get((0, c)) {
            Some(Cell::String(s)) if !s.is_empty() => {
                columns.push(s.clone());
            }
            _ => {
                return Err(ToolError::Validation(format!(
                    "excel patch: sheet {sheet:?} row {}: missing or non-text header cell at column index {c}",
                    start_row + 1
                )));
            }
        }
    }
    if columns.is_empty() {
        return Err(ToolError::Validation(format!(
            "excel patch: sheet {sheet:?} row {}: header row is empty",
            start_row + 1
        )));
    }
    reject_duplicates(&columns)?;
    let kinds = describe_columns(table, &columns)?;

    // Data rows (relative rows after the header).
    let data_rows = end_row.saturating_sub(start_row);
    let mut rows = Vec::new();
    for rel in 1..=data_rows {
        // One-based worksheet row number for error messages.
        let abs_row = start_row + rel + 1;
        let mut vals = Vec::with_capacity(columns.len());
        for (c_idx, (name, kind)) in columns.iter().zip(&kinds).enumerate() {
            let cell = range.get((rel as usize, c_idx));
            vals.push(excel_cell(cell, *kind, &sheet, abs_row, name, policy)?);
        }
        rows.push(vals);
    }
    Ok((columns, rows))
}

// ---------------------------------------------------------------------------
// Partial CSV publication (import)
// ---------------------------------------------------------------------------

/// Render one typed cell as a partial-CSV cell (empty string = NULL).
fn csv_text(v: &TypedValue) -> String {
    match v {
        TypedValue::Null => String::new(),
        TypedValue::Bool(b) => {
            if *b {
                "1".into()
            } else {
                "0".into()
            }
        }
        TypedValue::Int(i) => i.to_string(),
        TypedValue::Float(f) => f.to_string(),
        TypedValue::Text(s) => s.clone(),
        TypedValue::Bytes(b) => STANDARD.encode(b),
    }
}

/// Import a JSON or Excel patch file and publish it under `dest` as a
/// PARTIAL CSV snapshot entry; the returned entry is always
/// `mode = Partial` — imported data can never become complete by file
/// extension.
///
/// The destination snapshot root receives the data file
/// (`data/<schema>.<name>.csv`), a copy of the table description
/// (`tables/<schema>.<name>.toml`) and an upserted `manifest.toml` entry,
/// so `validate_snapshot`/`open_table_rows` accept it immediately.
pub fn import_patch(
    input: &Path,
    format: DataInterchange,
    table: &TableDescription,
    null_policy: NullPolicy,
    dest: &Path,
) -> Result<TableSnapshot, ToolError> {
    let (columns, rows) = match format {
        DataInterchange::Json => read_json_patch(input, table, null_policy)?,
        DataInterchange::Excel => read_excel_patch(input, table, null_policy)?,
    };
    if columns.is_empty() {
        return Err(ToolError::Validation(
            "import patch: no columns to import".into(),
        ));
    }
    let label = format!("{}.{}", table.schema, table.name);
    let data_rel = format!("data/{label}.csv");
    let data_path = dest.join(&data_rel);
    if let Some(parent) = data_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let csv_err =
        |e: csv::Error| ToolError::Validation(format!("import patch: csv write failed: {e}"));
    let mut w = csv::Writer::from_path(&data_path).map_err(csv_err)?;
    w.write_record(&columns).map_err(csv_err)?;
    for row in &rows {
        let cells: Vec<String> = row.iter().map(csv_text).collect();
        w.write_record(&cells).map_err(csv_err)?;
    }
    w.flush()?;
    let row_count = rows.len() as u64;
    let sha256 = sha256_file(&data_path)?;

    // Publish the description copy the snapshot read contract requires.
    let desc_path = dest.join(format!("tables/{label}.toml"));
    if let Some(parent) = desc_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let desc_text = toml::to_string(table).map_err(|e| ToolError::Toml(e.to_string()))?;
    std::fs::write(&desc_path, desc_text)?;

    // Upsert the partial entry into the destination manifest.
    let entry = TableSnapshot {
        table: label.clone(),
        mode: SnapshotMode::Partial,
        format: SnapshotFormat::Csv,
        path: data_rel,
        row_count,
        sha256,
        provenance: None,
        files: Vec::new(),
    };
    let manifest_path = dest.join("manifest.toml");
    let mut manifest = match std::fs::read_to_string(&manifest_path) {
        Ok(text) => {
            toml::from_str::<SnapshotManifest>(&text).map_err(|e| ToolError::Toml(e.to_string()))?
        }
        Err(_) => SnapshotManifest {
            snapshot_format_version: 1,
            engine: "sqlserver".to_string(),
            dialect: "tsql".to_string(),
            tables: Vec::new(),
        },
    };
    manifest.tables.retain(|t| t.table != label);
    manifest.tables.push(entry.clone());
    let text = toml::to_string(&manifest).map_err(|e| ToolError::Toml(e.to_string()))?;
    std::fs::write(&manifest_path, text)?;
    Ok(entry)
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// One typed cell as a JSON interchange value.
fn json_value(v: &TypedValue) -> Value {
    match v {
        TypedValue::Null => Value::Null,
        TypedValue::Bool(b) => Value::Bool(*b),
        TypedValue::Int(i) => Value::Number(JsonNumber::from(*i)),
        TypedValue::Float(f) => JsonNumber::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        TypedValue::Text(s) => Value::String(s.clone()),
        TypedValue::Bytes(b) => {
            let mut m = Map::new();
            m.insert("base64".to_string(), Value::String(STANDARD.encode(b)));
            Value::Object(m)
        }
    }
}

/// Export one published table snapshot from `root` as a JSON document or an
/// Excel workbook written to `dest`.
///
/// JSON output is `{"table": ..., "mode": "partial"|"complete",
/// "columns": [...], "rows": [...]}`; Excel output has a header row plus
/// one row per record. NULL cells become JSON nulls; in Excel a NULL cell
/// is left blank.
pub fn export_table(
    root: &Path,
    table: &TableSnapshot,
    format: DataInterchange,
    dest: &Path,
) -> Result<(), ToolError> {
    let mut stream = open_table_rows(root, table)?;
    let mut rows: Vec<TypedRow> = Vec::new();
    for row in stream.by_ref() {
        rows.push(row?);
    }
    // Column order is the data file's own column order.
    let columns: Vec<String> = rows
        .first()
        .map(|r| r.values.iter().map(|(c, _)| c.clone()).collect())
        .unwrap_or_default();
    match format {
        DataInterchange::Json => {
            let mut doc = Map::new();
            doc.insert("table".into(), Value::String(table.table.clone()));
            doc.insert(
                "mode".into(),
                Value::String(match table.mode {
                    SnapshotMode::Complete => "complete".into(),
                    SnapshotMode::Partial => "partial".into(),
                }),
            );
            doc.insert(
                "columns".into(),
                Value::Array(columns.iter().cloned().map(Value::String).collect()),
            );
            let mut jrows = Vec::with_capacity(rows.len());
            for row in &rows {
                let mut o = Map::new();
                for (name, v) in &row.values {
                    o.insert(name.clone(), json_value(v));
                }
                jrows.push(Value::Object(o));
            }
            doc.insert("rows".into(), Value::Array(jrows));
            let bytes = serde_json::to_vec_pretty(&Value::Object(doc))
                .map_err(|e| ToolError::Other(format!("json export failed: {e}")))?;
            std::fs::write(dest, bytes)?;
        }
        DataInterchange::Excel => {
            let mut wb = Workbook::new();
            let ws = wb.add_worksheet();
            let xlsx_err = |e: rust_xlsxwriter::XlsxError| {
                ToolError::Other(format!("excel export failed: {e}"))
            };
            for (c, name) in columns.iter().enumerate() {
                ws.write(0, c as u16, name.as_str()).map_err(xlsx_err)?;
            }
            for (r, row) in rows.iter().enumerate() {
                for (c, (_, v)) in row.values.iter().enumerate() {
                    let (r_num, c_num) = ((r + 1) as u32, c as u16);
                    match v {
                        TypedValue::Null => continue,
                        TypedValue::Bool(b) => {
                            ws.write(r_num, c_num, *b).map_err(xlsx_err)?;
                        }
                        TypedValue::Int(i) => {
                            ws.write(r_num, c_num, *i).map_err(xlsx_err)?;
                        }
                        TypedValue::Float(f) => {
                            ws.write(r_num, c_num, *f).map_err(xlsx_err)?;
                        }
                        TypedValue::Text(s) => {
                            ws.write(r_num, c_num, s.as_str()).map_err(xlsx_err)?;
                        }
                        TypedValue::Bytes(b) => {
                            ws.write(r_num, c_num, STANDARD.encode(b))
                                .map_err(xlsx_err)?;
                        }
                    }
                }
            }
            wb.save(dest).map_err(xlsx_err)?;
        }
    }
    Ok(())
}
