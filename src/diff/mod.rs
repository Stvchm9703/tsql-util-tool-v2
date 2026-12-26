//! Strict schema change calculation between two description directories or
//! description sets, plus the description-version compatibility check used by
//! `version-check`.

mod changes;
pub mod detail;
pub mod emit;

pub(crate) use changes::load_description_side;
pub use changes::{ObjectKind, SchemaChange, check_description_versions, diff_dirs, diff_sets};
pub use detail::{ChangeAction, ChangeRecord, Hunk, HunkLine, ObjectDetail, diff_sets_detailed};
pub use emit::emit_schema_sql;
