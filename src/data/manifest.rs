//! Snapshot manifest types shared by backup and data migration.
//!
//! A [`SnapshotManifest`] is the `manifest.toml` of a snapshot directory.
//! Each [`TableSnapshot`] entry is published only after its data file was
//! fully written and validated (row count plus SHA-256), so a manifest that
//! exists on disk always describes a complete, checked snapshot for every
//! table it lists.

use serde::{Deserialize, Serialize};

/// Scope of a table snapshot: a complete dump or a keyed partial extract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotMode {
    /// Every row of the table, validated by row count and digest.
    Complete,
    /// A keyed subset; omitted keys are not deletions.
    Partial,
}

/// Physical snapshot format of a table's data file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotFormat {
    /// Complete snapshots are stored as Parquet.
    Parquet,
    /// Partial keyed extractions are stored as CSV.
    Csv,
}

/// Provenance of a table snapshot converted from a legacy complete CSV.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotProvenance {
    /// File name of the legacy source CSV (no path components).
    pub source_file: String,
    /// SHA-256 hex digest of the legacy source CSV bytes.
    pub source_sha256: String,
}

/// One published, validated table snapshot entry.
///
/// The TOML key of [`TableSnapshot::table`] is `name`, matching the
/// on-disk manifest contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSnapshot {
    /// Fully qualified `schema.name`.
    #[serde(rename = "name")]
    pub table: String,
    /// Completeness scope of the snapshot.
    pub mode: SnapshotMode,
    /// Physical format of the data file.
    pub format: SnapshotFormat,
    /// Data file path relative to the snapshot root.
    pub path: String,
    /// Validated row count of the data file.
    pub row_count: u64,
    /// SHA-256 hex digest of the data file bytes.
    pub sha256: String,
    /// Provenance when this entry was produced by an explicit, confirmed
    /// conversion of a legacy complete CSV snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<SnapshotProvenance>,
}

/// Contents of a snapshot directory's `manifest.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    /// Version of this manifest format.
    pub snapshot_format_version: u32,
    /// Engine kind, e.g. `sqlserver`.
    pub engine: String,
    /// SQL dialect, e.g. `tsql`.
    pub dialect: String,
    /// One entry per published table snapshot.
    pub tables: Vec<TableSnapshot>,
}
