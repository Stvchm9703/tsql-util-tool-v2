//! Migration file model: kinds, metadata and the parsed migration bundle.
//!
//! A migration is an inspectable `<UTC timestamp>_<slug>.sql` file plus
//! (for data migrations) a same-name `.data/` sidecar directory. The SQL
//! text contains only typed `#stage_*` staging-table definitions and the
//! three DML statements (UPDATE / INSERT / soft-delete UPDATE); row
//! payloads live exclusively in the validated Parquet sidecars and are
//! staged by the runner with bound parameters. A `.sql` file alone is NOT
//! runnable in SSMS.

pub mod authoring;
pub mod config;
pub mod diagnostics;
pub mod file;
pub mod history;
pub mod plan;
pub mod repository;
pub mod rollback;
pub mod runner;
pub mod tracker;

pub use config::{
    MigrationConfig, SoftDeletePolicyDefaults, read_migration_config,
    validate_config_against_description,
};
pub use diagnostics::write_diagnostic;
pub use file::{MANUAL_MARKER, manual_markers, read_migration};
pub use history::{HistoryEvent, append_history, failure_history_event};
pub use repository::{
    AppliedMigration, MigrationState, MigrationStatus, compute_status, discover_migrations,
};
pub use rollback::{apply_down, apply_down_in_project};
pub use runner::{AttemptReport, Counts, MigrationFailure, apply_up, apply_up_in_project};
pub use tracker::{ensure_tracking_schema, record_applied};

// `write_bundle` lives with the data-sidecar writer in `crate::data::bundle`
// (it consumes a `DataPlan`); re-exported here so this module exposes the
// complete bundle API surface.
pub use crate::data::bundle::write_bundle;

use std::path::PathBuf;

use crate::description::Engine;
use crate::error::ToolError;

/// Scope of a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationKind {
    /// DDL only.
    Schema,
    /// Staged data changes only.
    Data,
    /// Both DDL and staged data changes.
    Mixed,
}

impl MigrationKind {
    /// Header/manifest token of this kind.
    pub fn as_str(&self) -> &'static str {
        match self {
            MigrationKind::Schema => "schema",
            MigrationKind::Data => "data",
            MigrationKind::Mixed => "mixed",
        }
    }

    /// Parse a header token, failing closed on anything unknown.
    pub fn parse(text: &str) -> Result<Self, ToolError> {
        match text {
            "schema" => Ok(MigrationKind::Schema),
            "data" => Ok(MigrationKind::Data),
            "mixed" => Ok(MigrationKind::Mixed),
            other => Err(ToolError::Validation(format!(
                "unknown migration kind: {other}"
            ))),
        }
    }
}

/// Down-migration reversibility class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackKind {
    /// A `-- migrate:down` section that exactly reverses the up section.
    Exact,
    /// Down restores prior values or soft-deletes inserted keys.
    Logical,
    /// No automatic down; manual reviewed down only.
    Irreversible,
}

impl RollbackKind {
    /// Header/manifest token of this rollback class.
    pub fn as_str(&self) -> &'static str {
        match self {
            RollbackKind::Exact => "exact",
            RollbackKind::Logical => "logical",
            RollbackKind::Irreversible => "irreversible",
        }
    }

    /// Parse a header token, failing closed on anything unknown.
    pub fn parse(text: &str) -> Result<Self, ToolError> {
        match text {
            "exact" => Ok(RollbackKind::Exact),
            "logical" => Ok(RollbackKind::Logical),
            "irreversible" => Ok(RollbackKind::Irreversible),
            other => Err(ToolError::Validation(format!(
                "unknown rollback kind: {other}"
            ))),
        }
    }
}

/// Author-supplied metadata stamped into the SQL header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationMeta {
    /// UTC timestamp `YYYYMMDD_HHMMSS`; MUST equal the file-name timestamp.
    pub version: String,
    /// Configured author identity.
    pub author: String,
    /// Target engine; SQL Server 2017 (compatibility level 140) only.
    pub engine: Engine,
    /// Scope of this migration.
    pub kind: MigrationKind,
    /// Down-migration reversibility class.
    pub rollback: RollbackKind,
}

/// One published, validated migration (legacy or format-2 bundle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationBundle {
    /// Absolute path of the `.sql` file.
    pub sql_path: PathBuf,
    /// Up-section SQL (between `-- migrate:up` and `-- migrate:down`).
    pub up_sql: String,
    /// Down-section SQL, when present and non-empty.
    pub down_sql: Option<String>,
    /// Reversibility class of this bundle. Format-2 files take it from
    /// the header (a manual marker in the down section forces
    /// `Irreversible`); legacy files are `Exact` only when the down
    /// section has executable content and no manual marker.
    pub rollback: RollbackKind,
    /// Format-2 bundles: SHA-256 over canonical SQL + manifest + ordered
    /// sidecar digests. Legacy files: SHA-256 of the up section only.
    pub checksum: String,
    /// Absolute paths of the validated sidecar files, in manifest order
    /// (empty for legacy schema-only files).
    pub sidecars: Vec<PathBuf>,
}
