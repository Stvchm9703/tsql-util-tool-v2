//! Versioned database description model and TOML reader/writer.

mod model;
mod read;
mod write;

pub use model::*;
pub use read::read_description;
pub use write::write_description;
