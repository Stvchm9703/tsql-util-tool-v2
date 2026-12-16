//! Prisma schema generation: T-SQL descriptions -> Prisma intermediate AST.
//!
//! Pure data containers produced by the mapper logic in `emit` and consumed by
//! the text emitter — mirroring how `diff/` separates structural change objects
//! from `sql_emitter`. No behaviour lives here.

/// A single Prisma field (one mapped column).
#[derive(Debug, Clone, Default)]
pub struct PrismaField {
    /// Prisma identifier (sanitized when the DB name is not a valid identifier).
    pub name: String,
    /// Original DB column name when sanitized; drives field-level `@map`.
    pub db_name: Option<String>,
    /// Prisma scalar, e.g. `"Int"`, `"String"`.
    pub ty: String,
    /// Renders a trailing `?` when true.
    pub optional: bool,
    /// `@id` / `@unique` / `@default(...)` / native type attributes.
    pub attrs: Vec<String>,
    /// Triple-slash doc text (without the leading `///`).
    pub doc: Option<String>,
}

/// A Prisma `model` or `view` block.
#[derive(Debug, Clone, Default)]
pub struct PrismaModel {
    pub name: String,
    /// Original DB table name when sanitized; drives block-level `@@map`.
    pub db_name: Option<String>,
    pub fields: Vec<PrismaField>,
    /// `@@id` / `@@unique` / `@@index` / `@@schema` strings (never `@@map`).
    pub block_attrs: Vec<String>,
    pub schema: String,
    pub is_view: bool,
    /// Header doc comment for the block.
    pub doc: Option<String>,
}

/// The whole intermediate Prisma schema.
#[derive(Debug, Clone, Default)]
pub struct PrismaSchema {
    /// Sorted unique schema names.
    pub schemas: Vec<String>,
    pub models: Vec<PrismaModel>,
    pub views: Vec<PrismaModel>,
    pub emit_views: bool,
}
