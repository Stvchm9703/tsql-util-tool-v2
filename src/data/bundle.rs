//! Writer of immutable data-migration bundles.
//!
//! [`write_bundle`] renders a [`DataPlan`] as an inspectable
//! `<UTC timestamp>_<slug>.sql` file (header + typed `#stage_*` staging
//! definitions + separate UPDATE / INSERT / soft-delete UPDATE statements,
//! with NO row values) plus a same-name `.data/` directory holding
//! `manifest.toml`, `upserts.parquet`, `removed_keys.parquet` and
//! `before.parquet`, each with a SHA-256 digest. Everything is written to
//! temp names and renamed; the SQL file is published LAST, so a bundle
//! that is visible on disk is always complete. Row payloads live only in
//! the Parquet sidecars and are staged by the runner with bound
//! parameters; the SQL text can be read and reviewed in SSMS but is NOT
//! runnable there on its own.
//!
//! A hard DELETE is never emitted; removals are the soft-delete UPDATE
//! stamped from the plan's audit policy.

use std::fs;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, StringArray, new_empty_array,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use serde::{Deserialize, Serialize};

use crate::data::plan::{DataPlan, KeyValues, PlannedOp, Stamp};
use crate::data::snapshot::{TypedRow, TypedValue};
use crate::error::ToolError;
use crate::migration::file::{
    bundle_checksum, file_sha256, parse_migration_filename, reject_sqlcmd, validate_relative,
};
use crate::migration::{MigrationBundle, MigrationMeta};

/// On-disk format version of the `.data/manifest.toml` bundle manifest.
const BUNDLE_FORMAT_VERSION: u32 = 1;

/// One sidecar file entry of the bundle manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleFile {
    /// Data file path relative to the `.data/` directory; never absolute,
    /// never containing `..`.
    pub path: String,
    /// SHA-256 hex digest of the data file bytes.
    pub sha256: String,
    /// Row count written to the file.
    pub row_count: u64,
}

/// Contents of a bundle's `.data/manifest.toml`.
///
/// `files` is ordered (upserts, removed_keys, before) and the bundle
/// checksum folds that exact order in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleManifest {
    /// Version of this manifest format.
    pub bundle_format_version: u32,
    /// Fully qualified `schema.name` of the migrated table.
    pub table: String,
    /// SHA-256 of the validated after snapshot the plan came from.
    pub after_snapshot_sha256: String,
    /// SHA-256 of the before snapshot, when the plan had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_snapshot_sha256: Option<String>,
    /// Ordered sidecar file entries.
    pub files: Vec<BundleFile>,
}

// ---------------------------------------------------------------------------
// Column inference
// ---------------------------------------------------------------------------

/// Arrow type of one typed cell.
fn arrow_type(value: &TypedValue) -> DataType {
    match value {
        TypedValue::Null => DataType::Utf8,
        TypedValue::Bool(_) => DataType::Boolean,
        TypedValue::Int(_) => DataType::Int64,
        TypedValue::Float(_) => DataType::Float64,
        TypedValue::Text(_) => DataType::Utf8,
        TypedValue::Bytes(_) => DataType::Binary,
    }
}

/// T-SQL staging-column type of an arrow type.
fn tsql_type(dtype: &DataType) -> &'static str {
    match dtype {
        DataType::Boolean => "bit",
        DataType::Int64 => "bigint",
        DataType::Float64 => "float",
        DataType::Binary => "varbinary(max)",
        _ => "nvarchar(max)",
    }
}

/// Ordered columns of a sidecar: names in first-seen order, the type fixed
/// by the first non-null value (default text).
struct Sidecar {
    columns: Vec<(String, DataType)>,
    rows: Vec<Vec<Option<TypedValue>>>,
}

impl Sidecar {
    fn new() -> Self {
        Sidecar {
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    fn push_column(&mut self, name: &str) {
        if !self.columns.iter().any(|(c, _)| c == name) {
            self.columns.push((name.to_string(), DataType::Utf8));
        }
    }

    /// Fix column types from the staged rows (first non-null value wins).
    fn finalize_types(&mut self) {
        for row in &self.rows {
            for (index, value) in row.iter().enumerate() {
                if let Some(value) = value {
                    self.columns[index].1 = arrow_type(value);
                }
            }
        }
    }
}

/// Find the key column names by locating the key value run inside one row
/// image. Keys always appear inside the staged row images; a plan whose
/// images do not contain their keys fails closed.
fn find_key_columns(values: &[(String, TypedValue)], key: &KeyValues) -> Option<Vec<String>> {
    if key.is_empty() || values.len() < key.len() {
        return None;
    }
    'window: for start in 0..=(values.len() - key.len()) {
        for (offset, key_value) in key.iter().enumerate() {
            if values[start + offset].1 != *key_value {
                continue 'window;
            }
        }
        return Some(
            values[start..start + key.len()]
                .iter()
                .map(|(c, _)| c.clone())
                .collect(),
        );
    }
    None
}

/// Key column names of the plan, derived from its first op. `None` only
/// when the plan has no ops at all.
fn plan_key_columns(plan: &DataPlan) -> Result<Option<Vec<String>>, ToolError> {
    for op in &plan.ops {
        let (key, image): (&KeyValues, &[(String, TypedValue)]) = match op {
            PlannedOp::Insert { key, row } => (key, &row.values),
            PlannedOp::Update {
                key, before_image, ..
            } => (key, &before_image.values),
            PlannedOp::SoftDelete {
                key, before_image, ..
            } => (key, &before_image.values),
        };
        if let Some(names) = find_key_columns(image, key) {
            return Ok(Some(names));
        }
    }
    if plan.ops.is_empty() {
        return Ok(None);
    }
    Err(ToolError::Validation(format!(
        "table {}: planned key values are not present in the row images",
        plan.table
    )))
}

/// Validate a configured identifier (table or column name) as plain
/// `[A-Za-z0-9_.#]` so no SQLCMD or injection syntax can enter the SQL.
fn validate_identifier(kind: &str, name: &str) -> Result<(), ToolError> {
    let plain = name.strip_prefix('#').unwrap_or(name);
    let ok = !plain.is_empty()
        && plain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
    if ok {
        Ok(())
    } else {
        Err(ToolError::Validation(format!(
            "unsafe {kind} identifier: {name}"
        )))
    }
}

/// Literal T-SQL rendering of one stamped value (policy configuration, not
/// row data).
fn stamp_literal(value: &TypedValue) -> String {
    match value {
        TypedValue::Null => "NULL".to_string(),
        TypedValue::Bool(b) => b.to_string(),
        TypedValue::Int(i) => i.to_string(),
        TypedValue::Float(f) => f.to_string(),
        TypedValue::Text(s) => format!("N'{}'", s.replace('\'', "''")),
        TypedValue::Bytes(b) => {
            let hex: String = b.iter().map(|byte| format!("{byte:02X}")).collect();
            format!("0x{hex}")
        }
    }
}

fn stamp_expr(stamp: &Stamp) -> String {
    match stamp {
        Stamp::Literal(value) => stamp_literal(value),
        Stamp::ServerClock(crate::data::plan::AuditClock::ServerLocal) => {
            "SYSDATETIME()".to_string()
        }
        Stamp::ServerClock(crate::data::plan::AuditClock::ServerUtc) => {
            "SYSUTCDATETIME()".to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// Sidecar Parquet writing
// ---------------------------------------------------------------------------

fn sidecar_array(dtype: &DataType, cells: &[Option<TypedValue>]) -> Result<ArrayRef, ToolError> {
    let array: ArrayRef = match dtype {
        DataType::Boolean => {
            let values: Vec<Option<bool>> = cells
                .iter()
                .map(|c| {
                    c.as_ref().and_then(|v| match v {
                        TypedValue::Bool(b) => Some(*b),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(BooleanArray::from(values))
        }
        DataType::Int64 => {
            let values: Vec<Option<i64>> = cells
                .iter()
                .map(|c| {
                    c.as_ref().and_then(|v| match v {
                        TypedValue::Int(i) => Some(*i),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(Int64Array::from(values))
        }
        DataType::Float64 => {
            let values: Vec<Option<f64>> = cells
                .iter()
                .map(|c| {
                    c.as_ref().and_then(|v| match v {
                        TypedValue::Float(f) => Some(*f),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(Float64Array::from(values))
        }
        DataType::Binary => {
            let values: Vec<Option<&[u8]>> = cells
                .iter()
                .map(|c| {
                    c.as_ref().and_then(|v| match v {
                        TypedValue::Bytes(b) => Some(b.as_slice()),
                        _ => None,
                    })
                })
                .collect();
            Arc::new(BinaryArray::from(values))
        }
        _ => {
            let values: Vec<Option<String>> = cells
                .iter()
                .map(|c| {
                    c.as_ref().and_then(|v| match v {
                        TypedValue::Text(s) => Some(s.clone()),
                        TypedValue::Null => None,
                        other => Some(format!("{other:?}")),
                    })
                })
                .collect();
            let refs: Vec<Option<&str>> = values.iter().map(|o| o.as_deref()).collect();
            Arc::new(StringArray::from(refs))
        }
    };
    Ok(array)
}

/// Write one sidecar Parquet file (through a temp name) and return its
/// digest and row count.
fn write_sidecar_parquet(path: &Path, sidecar: &Sidecar) -> Result<(String, u64), ToolError> {
    let columns: Vec<Field> = sidecar
        .columns
        .iter()
        .map(|(name, dtype)| Field::new(name.clone(), dtype.clone(), true))
        .collect();
    let schema: SchemaRef = std::sync::Arc::new(Schema::new(columns));
    let arrays: Vec<ArrayRef> = if sidecar.rows.is_empty() {
        sidecar
            .columns
            .iter()
            .map(|(_, dtype)| new_empty_array(dtype))
            .collect()
    } else {
        let mut arrays = Vec::with_capacity(sidecar.columns.len());
        for index in 0..sidecar.columns.len() {
            let cells: Vec<Option<TypedValue>> =
                sidecar.rows.iter().map(|row| row[index].clone()).collect();
            arrays.push(sidecar_array(&sidecar.columns[index].1, &cells)?);
        }
        arrays
    };
    let batch = RecordBatch::try_new(schema.clone(), arrays)
        .map_err(|e| ToolError::Validation(format!("sidecar batch build failed: {e}")))?;

    let tmp = path.with_extension("parquet.tmp");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(&tmp)?;
    let mut writer = ArrowWriter::try_new(file, schema, None)
        .map_err(|e| ToolError::Validation(format!("parquet writer open failed: {e}")))?;
    writer
        .write(&batch)
        .map_err(|e| ToolError::Validation(format!("parquet write failed: {e}")))?;
    writer
        .close()
        .map_err(|e| ToolError::Validation(format!("parquet close failed: {e}")))?;
    fs::rename(&tmp, path)?;
    Ok((file_sha256(path)?, sidecar.rows.len() as u64))
}

// ---------------------------------------------------------------------------
// SQL rendering
// ---------------------------------------------------------------------------

/// One `CREATE TABLE #stage_* (...)` definition line.
fn stage_table(name: &str, columns: &[(String, DataType)]) -> String {
    let defs: Vec<String> = columns
        .iter()
        .map(|(c, t)| format!("{c} {}", tsql_type(t)))
        .collect();
    format!("CREATE TABLE {name} ({});", defs.join(", "))
}

/// `AND`-joined join predicate of key columns between `s` and `t`.
fn join_predicate(keys: &[String], left: &str, right: &str) -> String {
    keys.iter()
        .map(|k| format!("{left}.{k} = {right}.{k}"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn render_up_sql(
    plan: &DataPlan,
    upserts: &Sidecar,
    removed: &Sidecar,
    before: &Sidecar,
    keys: &Option<Vec<String>>,
) -> Result<String, ToolError> {
    validate_identifier("table", &plan.table)?;
    for (column, _) in upserts.columns.iter().chain(before.columns.iter()) {
        validate_identifier("column", column)?;
    }

    let mut sql = String::new();
    sql.push_str("-- Staging tables are loaded by the tsql-util runner with bound\n");
    sql.push_str("-- parameters from the .data sidecars; this file contains no row values.\n\n");
    sql.push_str(&stage_table("#stage_upserts", &upserts.columns));
    sql.push('\n');
    sql.push_str(&stage_table("#stage_removed_keys", &removed.columns));
    sql.push('\n');
    sql.push_str(&stage_table("#stage_before", &before.columns));
    sql.push_str("\n\n");

    // Keys: fall back to the whole upsert image for a degenerate empty plan.
    let join_keys: Vec<String> = keys
        .clone()
        .unwrap_or_else(|| upserts.columns.iter().map(|(c, _)| c.clone()).collect());
    let predicate = join_predicate(&join_keys, "s", "t");

    // UPDATE of existing keys from the staged after images.
    let set_clause: String = upserts
        .columns
        .iter()
        .map(|(c, _)| format!("{c} = s.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    if !set_clause.is_empty() {
        sql.push_str(&format!(
            "UPDATE t SET {set_clause} FROM {table} AS t JOIN #stage_upserts AS s ON {predicate};\n\n",
            table = plan.table
        ));
    }

    // INSERT of keys not yet present.
    if !upserts.columns.is_empty() {
        let cols: String = upserts
            .columns
            .iter()
            .map(|(c, _)| c.clone())
            .collect::<Vec<_>>()
            .join(", ");
        sql.push_str(&format!(
            "INSERT INTO {table} ({cols}) SELECT {cols} FROM #stage_upserts AS s\n\
             WHERE NOT EXISTS (SELECT 1 FROM {table} AS t WHERE {predicate});\n\n",
            table = plan.table
        ));
    }

    // Soft-delete UPDATE of removed keys; stamp literals come from the
    // configured audit policy, never from row data, and no hard DELETE is
    // ever emitted.
    if let Some(PlannedOp::SoftDelete { stamps, .. }) = plan
        .ops
        .iter()
        .find(|op| matches!(op, PlannedOp::SoftDelete { .. }))
    {
        let sets: Vec<String> = stamps
            .iter()
            .map(|(column, stamp)| {
                validate_identifier("column", column)?;
                Ok(format!("{column} = {}", stamp_expr(stamp)))
            })
            .collect::<Result<_, ToolError>>()?;
        sql.push_str(&format!(
            "UPDATE t SET {} FROM {table} AS t JOIN #stage_removed_keys AS s ON {predicate};\n",
            sets.join(", "),
            table = plan.table
        ));
    }
    Ok(sql.trim_end().to_string())
}

fn render_down_sql(
    plan: &DataPlan,
    before: &Sidecar,
    keys: &Option<Vec<String>>,
) -> Result<String, ToolError> {
    validate_identifier("table", &plan.table)?;
    let join_keys: Vec<String> = keys
        .clone()
        .unwrap_or_else(|| before.columns.iter().map(|(c, _)| c.clone()).collect());
    let mut sql = String::from(
        "-- Logical rollback: the runner stages before.parquet, restores prior\n\
         -- values, and soft-deletes keys this migration inserted. Inserted keys are\n\
         -- never physically deleted.\n",
    );
    if !before.columns.is_empty() {
        let predicate = join_predicate(&join_keys, "s", "t");
        let sets: String = before
            .columns
            .iter()
            .map(|(c, _)| format!("{c} = s.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        sql.push_str(&format!(
            "UPDATE t SET {sets} FROM {table} AS t JOIN #stage_before AS s ON {predicate};\n",
            table = plan.table
        ));
    }
    Ok(sql.trim_end().to_string())
}

// ---------------------------------------------------------------------------
// Bundle writer
// ---------------------------------------------------------------------------

/// `dbo.Gizmo` -> `dbo_gizmo` (the reference slugify contract).
fn slugify(name: &str) -> String {
    let lowered = name.to_ascii_lowercase();
    let mut slug = String::new();
    let mut underscore = false;
    for byte in lowered.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            slug.push(byte as char);
            underscore = false;
        } else if !underscore && !slug.is_empty() {
            slug.push('_');
            underscore = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        "migration".to_string()
    } else {
        slug
    }
}

fn validate_version(version: &str) -> Result<(), ToolError> {
    let bytes = version.as_bytes();
    let ok = bytes.len() == 15
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'_'
        && bytes[9..].iter().all(u8::is_ascii_digit);
    if ok {
        Ok(())
    } else {
        Err(ToolError::Validation(format!(
            "migration version must be YYYYMMDD_HHMMSS: {version}"
        )))
    }
}

/// Write one migration bundle: the `.data/` sidecars first (each through a
/// temp name), then the SQL file LAST.
///
/// Fails closed when: the version is not an `YYYYMMDD_HHMMSS` UTC
/// timestamp; the root already holds a migration with the same version
/// (duplicate versions are rejected); identifiers are unsafe; or the
/// rendered SQL would contain SQLCMD-only syntax.
pub fn write_bundle(
    plan: &DataPlan,
    root: &Path,
    meta: &MigrationMeta,
) -> Result<MigrationBundle, ToolError> {
    validate_version(&meta.version)?;
    fs::create_dir_all(root)?;

    // Duplicate versions are rejected up front.
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if let Some((version, _)) = parse_migration_filename(name) {
                if version == meta.version {
                    return Err(ToolError::Validation(format!(
                        "duplicate migration version {} already exists in {}",
                        meta.version,
                        root.display()
                    )));
                }
            }
        }
    }

    // Sidecar row assembly.
    let mut upserts = Sidecar::new();
    let mut removed = Sidecar::new();
    let mut before = Sidecar::new();
    for op in &plan.ops {
        match op {
            PlannedOp::Insert { row, .. } => {
                for (column, _) in &row.values {
                    upserts.push_column(column);
                }
                upserts
                    .rows
                    .push(sidecar_row(&upserts.columns, &row.values));
            }
            PlannedOp::Update {
                before_image,
                changes,
                ..
            } => {
                // The staged upsert image is the before image overlaid with
                // the planned changes (keys included).
                for (column, _) in before_image.values.iter().chain(changes.iter()) {
                    upserts.push_column(column);
                }
                for (column, _) in before_image.values.iter() {
                    before.push_column(column);
                }
                before
                    .rows
                    .push(sidecar_row(&before.columns, &before_image.values));
                upserts
                    .rows
                    .push(upsert_row(&upserts.columns, before_image, changes));
            }
            PlannedOp::SoftDelete {
                key, before_image, ..
            } => {
                if removed.columns.is_empty() {
                    if let Some(names) = find_key_columns(&before_image.values, key) {
                        for name in &names {
                            removed.push_column(name);
                        }
                    }
                }
                for (column, _) in before_image.values.iter() {
                    before.push_column(column);
                }
                removed
                    .rows
                    .push(sidecar_row(&removed.columns, &before_image.values));
                before
                    .rows
                    .push(sidecar_row(&before.columns, &before_image.values));
            }
        }
    }
    if removed.columns.is_empty() {
        // Zero removed keys: still publish the file with a stub column so
        // every declared sidecar exists on disk.
        removed.push_column("_row");
    }
    upserts.finalize_types();
    removed.finalize_types();
    before.finalize_types();

    let keys = plan_key_columns(plan)?;
    let up_sql = render_up_sql(plan, &upserts, &removed, &before, &keys)?;
    let down_sql = render_down_sql(plan, &before, &keys)?;

    let slug = slugify(&plan.table);
    let stem = format!("{}_{}", meta.version, slug);
    let sql_name = format!("{stem}.sql");
    let data_dir = root.join(format!("{stem}.data"));
    let data_tmp = root.join(format!("{stem}.data.tmp"));
    let _ = fs::remove_dir_all(&data_tmp);
    fs::create_dir_all(&data_tmp)?;

    // Publish the sidecars inside the temp data directory.
    let mut files = Vec::new();
    for (name, sidecar) in [
        ("upserts.parquet", &upserts),
        ("removed_keys.parquet", &removed),
        ("before.parquet", &before),
    ] {
        let path = data_tmp.join(name);
        let (sha256, row_count) = write_sidecar_parquet(&path, sidecar)?;
        files.push(BundleFile {
            path: name.to_string(),
            sha256,
            row_count,
        });
    }

    let manifest = BundleManifest {
        bundle_format_version: BUNDLE_FORMAT_VERSION,
        table: plan.table.clone(),
        after_snapshot_sha256: plan.after.sha256.clone(),
        before_snapshot_sha256: plan.before.as_ref().map(|b| b.sha256.clone()),
        files,
    };
    let manifest_bytes = toml::to_string_pretty(&manifest)
        .map_err(|e| ToolError::Toml(format!("bundle manifest render failed: {e}")))?
        .into_bytes();
    let manifest_tmp = data_tmp.join("manifest.toml.tmp");
    fs::write(&manifest_tmp, &manifest_bytes)?;
    fs::rename(&manifest_tmp, data_tmp.join("manifest.toml"))?;
    fs::rename(&data_tmp, &data_dir)?;

    // SQL file: header + sections, published LAST.
    let mut text = String::new();
    text.push_str("-- requires: tsql-util runner and .data bundle\n");
    text.push_str("-- migration-format: 2\n");
    text.push_str(&format!("-- version: {}\n", meta.version));
    text.push_str(&format!("-- author: {}\n", meta.author));
    text.push_str("-- engine: sqlserver\n-- dialect: tsql\n");
    text.push_str(&format!("-- kind: {}\n", meta.kind.as_str()));
    text.push_str(&format!("-- rollback: {}\n", meta.rollback.as_str()));
    text.push_str(&format!("-- data-bundle: {stem}.data/manifest.toml\n"));
    text.push_str("\n-- migrate:up\n");
    text.push_str(&up_sql);
    text.push_str("\n\n-- migrate:down\n");
    text.push_str(&down_sql);
    text.push('\n');

    // Defensive: the generated bundle must never contain SQLCMD-only
    // syntax.
    reject_sqlcmd(&text)?;

    let sidecar_digests: Vec<String> = manifest.files.iter().map(|f| f.sha256.clone()).collect();
    let checksum = bundle_checksum(&text, &manifest_bytes, &sidecar_digests);

    let sql_tmp = root.join(format!("{sql_name}.tmp"));
    fs::write(&sql_tmp, &text)?;
    let sql_path = root.join(&sql_name);
    fs::rename(&sql_tmp, &sql_path)?;

    let sidecars: Vec<PathBuf> = manifest
        .files
        .iter()
        .map(|f| data_dir.join(&f.path))
        .collect();
    validate_relative(&format!("{stem}.data/manifest.toml"))?;

    Ok(MigrationBundle {
        sql_path,
        up_sql,
        down_sql: (!down_sql.is_empty()).then_some(down_sql),
        checksum,
        sidecars,
    })
}

/// Row cells aligned to `columns`, looking values up by name.
fn sidecar_row(
    columns: &[(String, DataType)],
    values: &[(String, TypedValue)],
) -> Vec<Option<TypedValue>> {
    columns
        .iter()
        .map(|(name, _)| {
            values
                .iter()
                .find(|(c, _)| c == name)
                .map(|(_, v)| v.clone())
        })
        .collect()
}

/// Update-op upsert row: before-image cells overlaid with the changes.
fn upsert_row(
    columns: &[(String, DataType)],
    before_image: &TypedRow,
    changes: &[(String, TypedValue)],
) -> Vec<Option<TypedValue>> {
    columns
        .iter()
        .map(|(name, _)| {
            changes
                .iter()
                .find(|(c, _)| c == name)
                .map(|(_, v)| v.clone())
                .or_else(|| {
                    before_image
                        .values
                        .iter()
                        .find(|(c, _)| c == name)
                        .map(|(_, v)| v.clone())
                })
        })
        .collect()
}
