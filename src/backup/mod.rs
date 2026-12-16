//! Live SQL Server backup: catalog extraction into a [`DescriptionSet`].

mod extract;

pub use extract::extract_descriptions;
