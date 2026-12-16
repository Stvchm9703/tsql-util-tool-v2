//! Prisma schema generation and Markdown data-dictionary emission.

pub mod emit;
pub mod model;

pub use emit::{render_data_dictionary, render_prisma};
pub use model::{PrismaField, PrismaModel, PrismaSchema};
