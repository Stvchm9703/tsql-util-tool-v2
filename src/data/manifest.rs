//! Snapshot manifest types shared by backup and data migration.
//!
//! A [`SnapshotManifest`] is the `manifest.toml` of a snapshot directory.
//! Each [`TableSnapshot`] entry is published only after its data file was
//! fully written and validated (row count plus SHA-256), so a manifest that
//! exists on disk always describes a complete, checked snapshot for every
//! table it lists.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

/// One physical data file of a table snapshot.
///
/// A small table is stored as one file; a large table is split into
/// ordered chunk files, each validated on its own (row count + SHA-256).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataFile {
    /// Data file path relative to the snapshot root.
    pub path: String,
    /// Validated row count of this file.
    pub row_count: u64,
    /// SHA-256 hex digest of this file's bytes.
    pub sha256: String,
}

/// Digest of an ordered chunk list: SHA-256 over the chunk digests (hex
/// text, in order). It is the [`TableSnapshot::sha256`] of a chunked
/// entry, so one value still pins the whole table.
pub fn combined_digest(files: &[DataFile]) -> String {
    let mut hasher = Sha256::new();
    for f in files {
        hasher.update(f.sha256.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One published, validated table snapshot entry.
///
/// The TOML key of [`TableSnapshot::table`] is `name`, matching the
/// on-disk manifest contract.
///
/// # Chunked tables
///
/// A table that needed more than one data file lists them, in read
/// order, under `files`. For such an entry `path` is the first chunk,
/// `row_count` the total over all chunks and `sha256` the
/// [`combined_digest`] of the chunks. An entry without `files` (every
/// manifest written before chunking existed) is one file described by
/// `path`/`row_count`/`sha256`; [`TableSnapshot::data_files`] hides the
/// difference from readers.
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
    /// Ordered chunk files; empty for a single-file entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<DataFile>,
}

impl TableSnapshot {
    /// Every physical data file of this entry in read order: the listed
    /// chunks, or the one file described by `path`/`row_count`/`sha256`.
    pub fn data_files(&self) -> Vec<DataFile> {
        if self.files.is_empty() {
            vec![DataFile {
                path: self.path.clone(),
                row_count: self.row_count,
                sha256: self.sha256.clone(),
            }]
        } else {
            self.files.clone()
        }
    }

    /// Whether the table is stored as several chunk files.
    pub fn is_chunked(&self) -> bool {
        self.files.len() > 1
    }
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
