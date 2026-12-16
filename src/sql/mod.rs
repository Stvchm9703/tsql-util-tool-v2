//! Client-side T-SQL batch splitting and DDL parsing (offline, no database).

pub mod batch;
pub mod parse;

pub use batch::{SqlBatch, split_go_batches};
pub use parse::parse_ddl_dir;
