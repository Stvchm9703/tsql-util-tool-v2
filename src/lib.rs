//! tsql-util-tool-v2: offline T-SQL description, diff and generation tooling.

pub mod db;
pub mod description;
pub mod diff;
pub mod error;
pub mod sql;
pub mod template;

pub use description::*;
