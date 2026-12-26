//! Typed model of a version-2 database description.
//!
//! TOML key names mirror the Python `tsql_util.schema` writer/reader so trees
//! written by the Python tool stay readable. Raw SQL bodies are stored and
//! returned byte-for-byte.

use crate::error::ToolError;
use serde::{Deserialize, Serialize};

/// Schema version of the on-disk description directory format.
pub const DESCRIPTION_SCHEMA_VERSION: u32 = 2;

/// The only supported database engine is SQL Server 2017 (compatibility level 140).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Engine {
    SqlServer { compatibility_level: u16 },
}

impl Engine {
    /// ("sqlserver","tsql",140) -> Ok. Any other kind/dialect/level -> Err(ToolError::EngineMismatch).
    pub fn from_config_pair(kind: &str, dialect: &str, level: u16) -> Result<Engine, ToolError> {
        if kind == "sqlserver" && dialect == "tsql" && level == 140 {
            Ok(Engine::SqlServer {
                compatibility_level: level,
            })
        } else {
            Err(ToolError::EngineMismatch(format!(
                "kind={kind}, dialect={dialect}, level={level}"
            )))
        }
    }
}

/// Optional include/exclude schema coverage of a scoped snapshot, recorded
/// in `meta.toml`. Absent in legacy files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchemaCoverage {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Contents of `meta.toml`: schema version plus engine configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaDescription {
    pub schema_version: u32,
    pub engine: String,
    pub dialect: String,
    pub compatibility_level: u16,
    /// Schema coverage of a scoped snapshot; `None` in legacy files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<SchemaCoverage>,
}

impl Default for MetaDescription {
    fn default() -> Self {
        Self {
            schema_version: DESCRIPTION_SCHEMA_VERSION,
            engine: "sqlserver".to_string(),
            dialect: "tsql".to_string(),
            compatibility_level: 140,
            coverage: None,
        }
    }
}

impl MetaDescription {
    pub(crate) fn engine(&self) -> Result<Engine, ToolError> {
        Engine::from_config_pair(&self.engine, &self.dialect, self.compatibility_level)
    }
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Identity {
    pub seed: i64,
    pub increment: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    #[serde(default)]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_clustered: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ForeignKeyRef {
    pub ref_schema: String,
    pub ref_table: String,
    #[serde(default)]
    pub ref_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: String,
    #[serde(default)]
    pub on_update: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Constraint {
    #[serde(rename = "type")]
    pub constraint_type: String,
    pub name: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clustered: Option<bool>,
    #[serde(flatten, default)]
    pub fk: Option<ForeignKeyRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TableDescription {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub columns: Vec<Column>,
    #[serde(default)]
    pub constraints: Vec<Constraint>,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

// ---------------------------------------------------------------------------
// Views (structured column provenance)
// ---------------------------------------------------------------------------

/// Where a view's column metadata was resolved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewColumnsOrigin {
    Catalog,
    Parser,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ViewColumn {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_schema: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_object: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_column: String,
    /// "table" | "view" | "synonym" | "" (computed/unknown)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nullable: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ViewDescription {
    pub schema: String,
    pub name: String,
    /// Raw SQL body; kept byte-for-byte including CRLF and trailing GO.
    pub body: String,
    /// Where `columns` was resolved from; `None` in legacy files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns_origin: Option<ViewColumnsOrigin>,
    #[serde(default)]
    pub columns: Vec<ViewColumn>,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

// ---------------------------------------------------------------------------
// Procedures and functions
// ---------------------------------------------------------------------------

fn default_direction() -> String {
    "in".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Parameter {
    pub name: String,
    pub data_type: String,
    #[serde(default = "default_direction")]
    pub direction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProcedureDescription {
    pub schema: String,
    pub name: String,
    /// Raw SQL body; kept byte-for-byte.
    pub body: String,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FunctionDescription {
    pub schema: String,
    pub name: String,
    /// Raw SQL body; kept byte-for-byte.
    pub body: String,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<String>,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

// ---------------------------------------------------------------------------
// Indexes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IndexColumn {
    pub name: String,
    #[serde(default = "default_direction")]
    pub direction: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IndexDescription {
    pub schema: String,
    pub table: String,
    pub name: String,
    #[serde(default)]
    pub unique: bool,
    #[serde(default)]
    pub clustered: bool,
    #[serde(default)]
    pub columns: Vec<IndexColumn>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

// ---------------------------------------------------------------------------
// Types (alias and table types)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AliasTypeDescription {
    pub schema: String,
    pub name: String,
    pub base_type: String,
    #[serde(default)]
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TableTypeDescription {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub columns: Vec<Column>,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

/// A user-defined type: either an alias type or a table type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeDescription {
    Alias(AliasTypeDescription),
    Table(TableTypeDescription),
}

// ---------------------------------------------------------------------------
// Synonyms
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SynonymDescription {
    pub schema: String,
    pub name: String,
    pub target_schema: String,
    /// TOML key is `target_table` (parity with the Python writer).
    #[serde(rename = "target_table")]
    pub target_name: String,
    #[serde(skip)]
    pub dependencies_references: Vec<String>,
}

// ---------------------------------------------------------------------------
// The whole description set
// ---------------------------------------------------------------------------

/// A complete parsed description directory: meta plus every object kind.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DescriptionSet {
    pub meta: Option<MetaDescription>,
    pub tables: Vec<TableDescription>,
    pub views: Vec<ViewDescription>,
    pub procedures: Vec<ProcedureDescription>,
    pub functions: Vec<FunctionDescription>,
    pub indexes: Vec<IndexDescription>,
    pub types: Vec<TypeDescription>,
    pub synonyms: Vec<SynonymDescription>,
}

impl DescriptionSet {
    /// Derived from the set's meta (engine/dialect/compatibility_level).
    /// Err if meta is missing/unsupported.
    pub fn engine(&self) -> Result<Engine, ToolError> {
        self.meta
            .as_ref()
            .ok_or_else(|| ToolError::EngineMismatch("description set has no meta".to_string()))?
            .engine()
    }
}

// ---------------------------------------------------------------------------
// File-level document wrappers (top-level `dependencies` table parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct DependenciesDoc {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
}

impl DependenciesDoc {
    pub(crate) fn is_empty(&self) -> bool {
        self.references.is_empty()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TableDoc {
    pub table: TableDescription,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ViewDoc {
    pub view: ViewDescription,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ProcedureDoc {
    pub procedure: ProcedureDescription,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FunctionDoc {
    pub function: FunctionDescription,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct IndexDoc {
    pub index: IndexDescription,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SynonymDoc {
    pub synonym: SynonymDescription,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TypeDoc {
    #[serde(rename = "type")]
    pub ty: TypeCoreDoc,
    #[serde(default, skip_serializing_if = "DependenciesDoc::is_empty")]
    pub dependencies: DependenciesDoc,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub(crate) enum TypeCoreDoc {
    #[serde(rename = "alias")]
    Alias(AliasTypeDescription),
    #[serde(rename = "table")]
    Table(TableTypeDescription),
}
