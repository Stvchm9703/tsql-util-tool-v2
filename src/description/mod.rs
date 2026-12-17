//! Versioned database description model and TOML reader/writer.

mod model;
mod read;
mod write;

pub mod adapters;
pub use adapters::{DescriptionExport, export_descriptions, import_descriptions};
pub use model::*;
pub use read::read_description;
pub use write::{safe_file_component, write_description};
