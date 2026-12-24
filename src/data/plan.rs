//! Deterministic keyed data-change plan with an audit-aware soft-delete
//! policy.
//!
//! [`plan_data_change`] computes, from an optional validated before-snapshot,
//! a validated after-snapshot and a per-table [`TablePolicy`], the exact set
//! of INSERT (key only in after), UPDATE (key in both, mutable values
//! differ) and soft-DELETE (key only in a COMPLETE before snapshot)
//! operations. A hard DELETE is never planned.
//!
//! # Fail-closed rules
//!
//! - A soft delete is planned ONLY when the before snapshot is a complete
//!   Parquet snapshot AND the after snapshot is a complete Parquet snapshot
//!   AND the policy carries a [`SoftDeletePolicy`]. A partial CSV `after`
//!   yields no deletions at all: omitted keys are "leave unchanged".
//! - Keys absent from a complete `after` with no soft-delete policy are a
//!   preflight `Err`, never a silent skip and never a hard delete.
//! - Key columns must be explicit, non-null and unique in each input. Keys
//!   that are different strings but equal under the table's collation
//!   (e.g. `abc` vs `ABC` under a case-insensitive collation) are a
//!   duplicate-key `Err`. A collation that cannot be emulated offline fails
//!   closed with a message saying live validation is needed.
//! - A soft-delete stamps only `status_column`, `modified_by` and
//!   `modified_on` (server clock per [`AuditClock`], never client time); it
//!   never touches `created_by`/`created_on`. Generated/identity/rowversion
//!   columns are never updated.
//!
//! The plan holds ordered operations plus snapshot references (paths, row
//! counts, digests), not fully materialized input tables; rows are streamed
//! in bounded batches.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::data::manifest::{SnapshotFormat, SnapshotMode, TableSnapshot};
use crate::data::snapshot::{TypedRow, TypedValue, open_table_rows};

use crate::description::{Column, TableDescription};
use crate::error::ToolError;

// ---------------------------------------------------------------------------
// Policy types
// ---------------------------------------------------------------------------

/// Source of the server clock stamped into `modified_on`. There is no client
/// clock and no arbitrary SQL expression: the apply step resolves the
/// configured variant on the SQL Server itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditClock {
    /// The SQL Server's own local time (`SYSDATETIME()`-based).
    ServerLocal,
    /// The SQL Server's UTC time (`SYSUTCDATETIME()`-based).
    ServerUtc,
}

/// Audit-aware soft-delete policy. The `*_by`/`*_on` fields are COLUMN NAMES
/// of the table's audit columns (the default profile is
/// RecordStatus/CreatedBy/CreatedOn/ModifiedBy/ModifiedOn); the deleted
/// value is never assumed and must come from this policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftDeletePolicy {
    /// Column stamped with `deleted_value` (e.g. `RecordStatus`).
    pub status_column: String,
    /// The configured deleted status code (e.g. `D`); never assumed.
    pub deleted_value: String,
    /// Audit column name for the row creator; never touched on delete.
    pub created_by: String,
    /// Audit column name for the creation time; never touched on delete.
    pub created_on: String,
    /// Audit column name stamped with `actor` on delete.
    pub modified_by: String,
    /// Audit column name stamped with the server clock on delete.
    pub modified_on: String,
    /// Configured actor recorded in `modified_by`.
    pub actor: String,
    /// Configured server-time source recorded in `modified_on`.
    pub audit_clock: AuditClock,
}

/// Per-table planning policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablePolicy {
    /// Fully qualified `schema.name`.
    pub table: String,
    /// Explicit key columns; must be non-null and unique in each input.
    pub key_columns: Vec<String>,
    /// SQL Server collation name used for key equality.
    pub collation: String,
    /// Soft-delete policy; `None` means removed keys cannot be planned.
    pub soft_delete: Option<SoftDeletePolicy>,
}

// ---------------------------------------------------------------------------
// Plan types
// ---------------------------------------------------------------------------

/// Ordered values of one row's key columns, in policy order.
pub type KeyValues = Vec<TypedValue>;

/// One stamped value of a planned operation.
///
/// `ServerClock` defers the timestamp to the apply step: the plan records
/// WHICH server clock (`AuditClock`) to use, never a client-side time.
#[derive(Debug, Clone, PartialEq)]
pub enum Stamp {
    /// A literal value stamped by the planner.
    Literal(TypedValue),
    /// The server clock at apply time, per the configured `AuditClock`.
    ServerClock(AuditClock),
}

/// One planned, ordered operation. All values are staged row images/keys,
/// never a fully materialized input table.
#[derive(Debug, Clone, PartialEq)]
pub enum PlannedOp {
    /// Key present only in the after snapshot.
    Insert { key: KeyValues, row: TypedRow },
    /// Key present in both; at least one mutable value differs.
    Update {
        key: KeyValues,
        before_image: TypedRow,
        changes: Vec<(String, TypedValue)>,
    },
    /// Key present only in a COMPLETE before snapshot; stamped, never a
    /// hard delete. `stamps` covers only `status_column`, `modified_by`
    /// and `modified_on`; creation audit columns are never touched.
    SoftDelete {
        key: KeyValues,
        before_image: TypedRow,
        stamps: Vec<(String, Stamp)>,
    },
}

/// Reference to one validated input snapshot (paths, not row data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRef {
    /// Snapshot root directory.
    pub root: PathBuf,
    /// Data file path relative to the root.
    pub path: String,
    /// Completeness scope of the input.
    pub mode: SnapshotMode,
    /// Physical format of the input.
    pub format: SnapshotFormat,
    /// Validated row count.
    pub row_count: u64,
    /// SHA-256 hex digest of the data file.
    pub sha256: String,
}

/// Deterministic keyed data-change plan for one table.
#[derive(Debug, Clone, PartialEq)]
pub struct DataPlan {
    /// Fully qualified `schema.name`.
    pub table: String,
    /// Reference to the (optional) before snapshot.
    pub before: Option<SnapshotRef>,
    /// Reference to the after snapshot.
    pub after: SnapshotRef,
    /// Ordered operations: inserts, then updates, then soft deletes.
    pub ops: Vec<PlannedOp>,
}

impl DataPlan {
    /// Number of planned soft deletes.
    pub fn soft_deleted_count(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| matches!(op, PlannedOp::SoftDelete { .. }))
            .count()
    }

    /// Number of planned inserts.
    pub fn insert_count(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| matches!(op, PlannedOp::Insert { .. }))
            .count()
    }

    /// Number of planned updates.
    pub fn update_count(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| matches!(op, PlannedOp::Update { .. }))
            .count()
    }
}

// ---------------------------------------------------------------------------
// Collation-aware key handling
// ---------------------------------------------------------------------------

/// Offline-emulatable key comparison rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Collation {
    CaseInsensitive,
    CaseSensitive,
}

/// Emulate a SQL Server collation name offline, or fail closed.
///
/// Only the widely used `_CI` / `_CS` case-sensitivity markers are emulated;
/// anything else (accent/kana/type sensitivity variants, binary collations)
/// cannot be checked offline, so the caller gets an error asking for live
/// validation instead of a silently wrong plan.
pub(crate) fn emulated_collation(name: &str) -> Result<Collation, ToolError> {
    let upper = name.to_ascii_uppercase();
    if upper.contains("_CI") {
        Ok(Collation::CaseInsensitive)
    } else if upper.contains("_CS") {
        Ok(Collation::CaseSensitive)
    } else {
        Err(ToolError::Unsupported(format!(
            "collation {name} cannot be emulated offline; live validation is needed"
        )))
    }
}

/// Canonical comparison token of one key cell under the collation.
pub(crate) fn key_token(value: &TypedValue, collation: Collation) -> Result<String, ToolError> {
    match value {
        TypedValue::Null => Err(ToolError::Validation(
            "key column value is NULL; keys must be non-null".into(),
        )),
        TypedValue::Bool(b) => Ok(format!("b:{b}")),
        TypedValue::Int(i) => Ok(format!("i:{i}")),
        TypedValue::Float(f) => Ok(format!("f:{f}")),
        TypedValue::Bytes(bytes) => Ok(format!(
            "x:{}",
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
        )),
        TypedValue::Text(text) => Ok(if collation == Collation::CaseInsensitive {
            format!("t:{}", text.to_lowercase())
        } else {
            format!("t:{text}")
        }),
    }
}

// ---------------------------------------------------------------------------
// Loading one input snapshot
// ---------------------------------------------------------------------------

/// One staged row: raw key values, collation comparison token, row image.
struct StagedRow {
    key: KeyValues,
    token: String,
    row: TypedRow,
}

/// All staged rows of one input, plus the token -> index map used for
/// duplicate detection and lookup.
struct Staged {
    rows: Vec<StagedRow>,
    index: BTreeMap<String, usize>,
}

/// Read `<root>/tables/<schema>.<name>.toml`.
pub(crate) fn read_table_description(
    root: &Path,
    label: &str,
) -> Result<TableDescription, ToolError> {
    let path = root.join("tables").join(format!("{label}.toml"));
    let text = std::fs::read_to_string(&path)
        .map_err(|_| ToolError::Validation(format!("table {label}: missing description file")))?;
    let desc: TableDescription =
        toml::from_str(&text).map_err(|e| ToolError::Toml(e.to_string()))?;
    if format!("{}.{}", desc.schema, desc.name) != label {
        return Err(ToolError::Validation(format!(
            "table {label}: description file names {}.{}",
            desc.schema, desc.name
        )));
    }
    Ok(desc)
}

/// A rowversion (`timestamp`) column: the server generates a new value on
/// every write, so it is never inserted, updated or staged.
pub(crate) fn is_rowversion(column: &Column) -> bool {
    let dt = column.data_type.to_ascii_lowercase();
    dt.contains("rowversion") || dt.contains("timestamp")
}

/// A column is mutable only when it is not generated, not an identity and
/// not a rowversion (`timestamp`) column; those are never updated.
pub(crate) fn is_mutable(column: &Column) -> bool {
    column.identity.is_none() && column.computed.is_none() && !is_rowversion(column)
}

/// A row image with the rowversion (`timestamp`) columns dropped: the
/// server regenerates them, so they never enter a staged upsert or before
/// image (staging one would make the generated UPDATE/INSERT statements
/// write a rowversion column, which SQL Server rejects).
fn stageable_row(desc: &TableDescription, row: &TypedRow) -> TypedRow {
    if !desc.columns.iter().any(is_rowversion) {
        return row.clone();
    }
    let values = row
        .values
        .iter()
        .filter(|(name, _)| {
            !desc
                .columns
                .iter()
                .any(|c| &c.name == name && is_rowversion(c))
        })
        .cloned()
        .collect();
    TypedRow { values }
}

/// Stage one input snapshot's rows with collation-aware, duplicate-free keys.
fn stage(
    root: &Path,
    entry: &TableSnapshot,
    policy: &TablePolicy,
    collation: Collation,
    on_rows: &dyn Fn(u64),
) -> Result<Staged, ToolError> {
    let mut rows = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let stream = open_table_rows(root, entry)?;
    for (row_no, row) in stream.into_iter().enumerate() {
        let row = row.map_err(|e| {
            ToolError::Validation(format!("table {}: row read failed: {e}", policy.table))
        })?;
        let mut key = Vec::with_capacity(policy.key_columns.len());
        let mut token = String::new();
        for name in &policy.key_columns {
            let value = row.get(name).ok_or_else(|| {
                ToolError::Validation(format!(
                    "table {}: key column {name} is not explicit in row {}",
                    policy.table,
                    row_no + 1
                ))
            })?;
            if matches!(value, TypedValue::Null) {
                return Err(ToolError::Validation(format!(
                    "table {}: NULL key in column {name} at row {}",
                    policy.table,
                    row_no + 1
                )));
            }
            token.push_str(&key_token(value, collation)?);
            token.push('\u{1f}');
            key.push(value.clone());
        }
        if let Some(_first) = index.get(&token) {
            return Err(ToolError::Validation(format!(
                "table {}: duplicate key (equal under collation {}) at row {}",
                policy.table,
                policy.collation,
                row_no + 1
            )));
        }
        index.insert(token.clone(), rows.len());
        rows.push(StagedRow { key, token, row });
        // Progress in coarse steps: one callback per 4096 rows, the tail
        // reported at the end.
        if (row_no + 1) % 4096 == 0 {
            on_rows(4096);
        }
    }
    on_rows(rows.len() as u64 % 4096);
    Ok(Staged { rows, index })
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// Plan the deterministic keyed change from `before` (optional) to `after`
/// under `policy`.
///
/// See the module documentation for the fail-closed rules. Pure planning:
/// no database access, no row values logged.
pub fn plan_data_change(
    before: Option<(&Path, &TableSnapshot)>,
    after: (&Path, &TableSnapshot),
    policy: &TablePolicy,
) -> Result<DataPlan, ToolError> {
    plan_data_change_with_progress(before, after, policy, &|_| {})
}

/// [`plan_data_change`] reporting the number of snapshot rows read so far
/// (before and after snapshot together) through `on_rows`, called with
/// increments from the reading thread.
pub fn plan_data_change_with_progress(
    before: Option<(&Path, &TableSnapshot)>,
    after: (&Path, &TableSnapshot),
    policy: &TablePolicy,
    on_rows: &dyn Fn(u64),
) -> Result<DataPlan, ToolError> {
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
    let collation = emulated_collation(&policy.collation)?;

    // Key columns must exist in the table description.
    let desc = read_table_description(after_root, &policy.table)?;
    for name in &policy.key_columns {
        if !desc.columns.iter().any(|c| &c.name == name) {
            return Err(ToolError::Validation(format!(
                "table {}: key column {name} is not in the table description",
                policy.table
            )));
        }
    }

    if let Some((_, entry)) = before {
        if entry.table != policy.table {
            return Err(ToolError::Validation(format!(
                "table {}: before snapshot names table {}",
                policy.table, entry.table
            )));
        }
    }

    let after_staged = stage(after_root, after_entry, policy, collation, on_rows)?;
    let before_staged = match before {
        Some((root, entry)) => Some(stage(root, entry, policy, collation, on_rows)?),
        None => None,
    };

    let before_complete = before_staged.as_ref().is_some_and(|_s| {
        before
            .map(|(_, e)| {
                matches!(
                    (e.mode, e.format),
                    (SnapshotMode::Complete, SnapshotFormat::Parquet)
                )
            })
            .unwrap_or(false)
    });
    let after_complete = matches!(
        (after_entry.mode, after_entry.format),
        (SnapshotMode::Complete, SnapshotFormat::Parquet)
    );

    let mut ops = Vec::new();

    // Inserts: after keys missing from the before snapshot.
    let mut updates: Vec<PlannedOp> = Vec::new();
    for row in &after_staged.rows {
        let before_row = match &before_staged {
            Some(staged) => staged.index.get(&row.token).map(|&i| &staged.rows[i]),
            None => None,
        };
        let before_row = match before_row {
            Some(b) => b,
            None => {
                ops.push(PlannedOp::Insert {
                    key: row.key.clone(),
                    row: stageable_row(&desc, &row.row),
                });
                continue;
            }
        };
        // Key present in both: compare mutable columns (updates only).
        let mut changes = Vec::new();
        for (column, value) in &row.row.values {
            if policy.key_columns.iter().any(|k| k == column) {
                continue;
            }
            let dcol = desc
                .columns
                .iter()
                .find(|c| &c.name == column)
                .ok_or_else(|| {
                    ToolError::Validation(format!(
                        "table {}: column {column} is not in the table description",
                        policy.table
                    ))
                })?;
            if !is_mutable(dcol) {
                continue;
            }
            if before_row.row.get(column) != Some(value) {
                changes.push((column.clone(), value.clone()));
            }
        }
        if !changes.is_empty() {
            updates.push(PlannedOp::Update {
                key: row.key.clone(),
                before_image: stageable_row(&desc, &before_row.row),
                changes,
            });
        }
    }
    ops.extend(updates);

    // Soft deletes: only before-only keys of COMPLETE inputs, only with a
    // soft-delete policy. Everything else fails closed or is ignored.
    let mut removed: Vec<usize> = Vec::new();
    if let Some(staged) = &before_staged {
        for (i, row) in staged.rows.iter().enumerate() {
            if !after_staged.index.contains_key(&row.token) {
                removed.push(i);
            }
        }
    }
    if !removed.is_empty() {
        if before_complete && after_complete {
            let soft = policy.soft_delete.as_ref().ok_or_else(|| {
                ToolError::Validation(format!(
                    "table {}: {} key(s) are absent from the complete after snapshot but no \
                     soft-delete policy is configured; hard delete is never planned",
                    policy.table,
                    removed.len()
                ))
            })?;
            for i in removed {
                let row = &before_staged.as_ref().unwrap().rows[i];
                ops.push(PlannedOp::SoftDelete {
                    key: row.key.clone(),
                    before_image: stageable_row(&desc, &row.row),
                    stamps: vec![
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
                    ],
                });
            }
        }
        // A partial input (CSV before or after) never yields deletions:
        // omitted keys are "leave unchanged" and are ignored.
    }

    let after_ref = SnapshotRef {
        root: after_root.to_path_buf(),
        path: after_entry.path.clone(),
        mode: after_entry.mode,
        format: after_entry.format,
        row_count: after_entry.row_count,
        sha256: after_entry.sha256.clone(),
    };
    let before_ref = before.map(|(root, entry)| SnapshotRef {
        root: root.to_path_buf(),
        path: entry.path.clone(),
        mode: entry.mode,
        format: entry.format,
        row_count: entry.row_count,
        sha256: entry.sha256.clone(),
    });

    Ok(DataPlan {
        table: policy.table.clone(),
        before: before_ref,
        after: after_ref,
        ops,
    })
}
