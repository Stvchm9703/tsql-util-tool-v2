//! Template generation against a description set.
//!
//! Renders every `.j2` template file in a template directory against the
//! description-set context (MiniJinja, strict undefined), expanding
//! `{{ table.name }}`-style tokens in file names into one output per object,
//! formatting only generated `.sql` files, and refusing any output path
//! outside the output directory.

pub mod context;
pub mod render;

pub use render::generate_templates;
