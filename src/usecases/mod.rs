//! Use-case orchestration layer.
//!
//! The CLI and (in a later plan) the TUI both call these functions; neither
//! interface duplicates core logic.

pub mod live;
pub mod migrate;
pub mod offline;
pub mod parallel;
