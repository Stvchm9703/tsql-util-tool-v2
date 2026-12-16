//! Shared snapshot manifest types and on-disk contracts, reused unchanged by
//! the backup and data-migration plans.

pub mod adapters;
pub mod legacy_csv;
pub mod manifest;
pub mod snapshot;

pub use adapters::{DataInterchange, NullPolicy, export_table, import_patch};
pub use legacy_csv::convert_legacy_csv;
pub use manifest::*;
pub use snapshot::{RowStream, TypedRow, TypedValue, open_table_rows, validate_snapshot};
