//! tsql-util-tool-v2: offline T-SQL description, diff and generation tooling.

pub mod archive;
pub mod backup;
pub mod cli;
pub mod data;
pub mod db;
pub mod description;
pub mod diff;
pub mod error;
pub mod migration;
pub mod object_selector;
pub mod prisma;
pub mod progress;
pub mod restore;
pub mod sql;
pub mod table_filter;
pub mod template;
pub mod tui;
pub mod usecases;

pub use description::*;
