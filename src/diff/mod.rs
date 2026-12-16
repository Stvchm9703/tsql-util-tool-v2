//! Strict schema change calculation between two description directories or
//! description sets, plus the description-version compatibility check used by
//! `version-check`.

mod changes;
pub mod emit;

pub use changes::{ObjectKind, SchemaChange, check_description_versions, diff_dirs, diff_sets};
pub use emit::emit_schema_sql;
