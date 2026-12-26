//! Shared snapshot manifest types and on-disk contracts, reused unchanged by
//! the backup and data-migration plans.

pub mod adapters;
pub mod bundle;
pub mod chunk_plan;
pub mod legacy_csv;
pub mod manifest;
pub mod plan;
pub mod snapshot;
pub mod stream_plan;

pub use adapters::{DataInterchange, NullPolicy, export_table, import_patch};
pub use bundle::{BundleFile, BundleManifest, BundleRole, SUPPORTED_BUNDLE_FORMAT_VERSIONS};
pub use chunk_plan::{ChunkPlan, DEFAULT_CHUNK_ROWS, TableChunkPlan};
pub use legacy_csv::convert_legacy_csv;
pub use manifest::*;
pub use plan::{
    AuditClock, DataPlan, KeyValues, PlannedOp, SnapshotRef, SoftDeletePolicy, Stamp, TablePolicy,
    plan_data_change, plan_data_change_with_progress,
};
pub use snapshot::{RowStream, TypedRow, TypedValue, open_table_rows, validate_snapshot};
pub use stream_plan::{
    MERGE_FAN_IN, SIDECAR_PART_ROWS, SORT_BUFFER_ROWS, StreamLimits, StreamedCounts,
    write_bundle_streaming, write_bundle_streaming_with_limits,
};
