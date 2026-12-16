//! Migration file discovery and applied/pending/drifted/missing status,
//! compatible with the Python `__migrations` tracker table semantics.

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::ToolError;

use super::MigrationBundle;
use super::file::{hex_digest, parse_migration_filename};

/// One row of the applied-state tracker table (`__migrations`):
/// version, name, applied_at, checksum and (new, idempotently added)
/// checksum_kind. Rows created by the legacy Python tool report
/// `checksum_kind = "legacy-up"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// UTC timestamp version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// Human-readable migration name.
    pub name: String,
    /// Server-recorded application time (text form).
    pub applied_at: String,
    /// Recorded checksum, hex SHA-256.
    pub checksum: String,
    /// `legacy-up` (Python-era: SHA-256 of the trimmed up section) or
    /// `bundle-sha256` (format-2: SQL + manifest + sidecar digests).
    pub checksum_kind: String,
}

/// Lifecycle state of one migration relative to the tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationState {
    /// Tracker row matches the file checksum.
    Applied,
    /// File on disk with no tracker row.
    Pending,
    /// Tracker row whose checksum matches no known digest of the file.
    Drifted,
    /// Tracker row with no file on disk.
    Missing,
}

/// Status of one migration (file or tracker row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationStatus {
    /// UTC timestamp version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// File slug or tracker name, when known.
    pub name: Option<String>,
    /// Lifecycle state.
    pub state: MigrationState,
}

/// Legacy checksum of a migration: SHA-256 of the trimmed up section
/// only, exactly like the reference Python implementation.
pub(crate) fn legacy_up_checksum(bundle: &MigrationBundle) -> String {
    hex_digest(&Sha256::digest(bundle.up_sql.as_bytes()))
}

/// Discover every migration file under `root`, ordered by version.
///
/// Only valid migration file names (`<UTC timestamp>_<slug>.sql`) are
/// considered; each file is fully parsed and validated by
/// [`read_migration`] before any database call.
pub fn discover_migrations(root: &Path) -> Result<Vec<MigrationBundle>, ToolError> {
    let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some((version, _slug)) = parse_migration_filename(name) {
            entries.push((version, path));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut bundles = Vec::with_capacity(entries.len());
    for (_version, path) in entries {
        bundles.push(super::read_migration(&path)?);
    }
    Ok(bundles)
}

/// Compare discovered files with applied tracker rows:
///
/// - file with no tracker row -> `Pending`;
/// - tracker row whose checksum equals the file's recorded checksum -> `Applied`;
/// - tracker row with `legacy-up` kind whose checksum equals the file's
///   legacy up-section digest -> `Applied` (legacy files must NOT turn
///   drifted merely because new header support exists);
/// - tracker row with any other checksum -> `Drifted`;
/// - tracker row with no file on disk -> `Missing`.
///
/// Files are listed first (version order), then orphan tracker rows.
pub fn compute_status(
    files: &[MigrationBundle],
    applied: &[AppliedMigration],
) -> Vec<MigrationStatus> {
    let mut statuses = Vec::new();

    for bundle in files {
        let version = bundle
            .sql_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(parse_migration_filename)
            .map(|(v, _)| v)
            .unwrap_or_default();
        let name = bundle
            .sql_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(parse_migration_filename)
            .map(|(_, slug)| slug);

        let state = match applied.iter().find(|a| a.version == version) {
            None => MigrationState::Pending,
            Some(row) => {
                if row.checksum == bundle.checksum {
                    MigrationState::Applied
                } else if row.checksum_kind == "legacy-up"
                    && row.checksum == legacy_up_checksum(bundle)
                {
                    // Python-era record of the same up section.
                    MigrationState::Applied
                } else {
                    MigrationState::Drifted
                }
            }
        };
        statuses.push(MigrationStatus {
            version,
            name,
            state,
        });
    }

    for row in applied {
        let has_file = files.iter().any(|b| {
            b.sql_path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(parse_migration_filename)
                .is_some_and(|(v, _)| v == row.version)
        });
        if !has_file {
            statuses.push(MigrationStatus {
                version: row.version.clone(),
                name: Some(row.name.clone()),
                state: MigrationState::Missing,
            });
        }
    }

    statuses
}
