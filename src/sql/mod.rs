//! Client-side T-SQL batch splitting, DDL parsing, and T-SQL output formatting (offline, no database).

pub mod batch;
pub mod format;
pub mod parse;

pub use batch::{SqlBatch, split_go_batches};
pub use parse::parse_ddl_dir;
