//! Explicit JSON/YAML interchange adapters for description sets.
//!
//! The canonical TOML description tree stays the single source of truth:
//! these adapters only convert an in-memory [`DescriptionSet`] to and from
//! JSON or YAML bytes for interchange, and never read or write the
//! description directory. Round trips preserve raw SQL bodies
//! byte-for-byte, the schema_version 2 meta and view column provenance.

use super::model::{
    AliasTypeDescription, DESCRIPTION_SCHEMA_VERSION, DescriptionSet, Engine, FunctionDescription,
    IndexDescription, MetaDescription, ProcedureDescription, SynonymDescription, TableDescription,
    TableTypeDescription, TypeDescription, ViewDescription,
};
use crate::error::ToolError;
use serde::{Deserialize, Serialize};

/// Interchange format of an exported or imported description set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptionExport {
    /// JSON interchange.
    Json,
    /// YAML interchange.
    Yaml,
}

/// Serializable mirror of [`DescriptionSet`].
///
/// [`TypeDescription`] is a Rust-only enum, so user-defined types are
/// exchanged as an untagged alias-or-table object; every other kind
/// serializes directly. Fields absent from the input default to empty.
#[derive(Debug, Serialize, Deserialize, Default)]
struct DescriptionSetDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meta: Option<MetaDescription>,
    #[serde(default)]
    tables: Vec<TableDescription>,
    #[serde(default)]
    views: Vec<ViewDescription>,
    #[serde(default)]
    procedures: Vec<ProcedureDescription>,
    #[serde(default)]
    functions: Vec<FunctionDescription>,
    #[serde(default)]
    indexes: Vec<IndexDescription>,
    #[serde(default)]
    types: Vec<TypeDto>,
    #[serde(default)]
    synonyms: Vec<SynonymDescription>,
}

/// Untagged exchange form of a user-defined type: alias or table type.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum TypeDto {
    Alias(AliasTypeDescription),
    Table(TableTypeDescription),
}

impl From<&DescriptionSet> for DescriptionSetDto {
    fn from(set: &DescriptionSet) -> Self {
        DescriptionSetDto {
            meta: set.meta.clone(),
            tables: set.tables.clone(),
            views: set.views.clone(),
            procedures: set.procedures.clone(),
            functions: set.functions.clone(),
            indexes: set.indexes.clone(),
            types: set
                .types
                .iter()
                .map(|t| match t {
                    TypeDescription::Alias(a) => TypeDto::Alias(a.clone()),
                    TypeDescription::Table(t) => TypeDto::Table(t.clone()),
                })
                .collect(),
            synonyms: set.synonyms.clone(),
        }
    }
}

impl From<DescriptionSetDto> for DescriptionSet {
    fn from(dto: DescriptionSetDto) -> Self {
        DescriptionSet {
            meta: dto.meta,
            tables: dto.tables,
            views: dto.views,
            procedures: dto.procedures,
            functions: dto.functions,
            indexes: dto.indexes,
            types: dto
                .types
                .into_iter()
                .map(|t| match t {
                    TypeDto::Alias(a) => TypeDescription::Alias(a),
                    TypeDto::Table(t) => TypeDescription::Table(t),
                })
                .collect(),
            synonyms: dto.synonyms,
        }
    }
}

/// Export a description set as JSON or YAML bytes.
///
/// Raw SQL bodies are preserved byte-for-byte (including CRLF and trailing
/// `GO`); the canonical TOML tree is never touched.
pub fn export_descriptions(
    set: &DescriptionSet,
    format: DescriptionExport,
) -> Result<Vec<u8>, ToolError> {
    let dto = DescriptionSetDto::from(set);
    match format {
        DescriptionExport::Json => serde_json::to_vec_pretty(&dto)
            .map_err(|e| ToolError::Other(format!("json description export failed: {e}"))),
        DescriptionExport::Yaml => serde_yaml::to_string(&dto)
            .map(|s| s.into_bytes())
            .map_err(|e| ToolError::Other(format!("yaml description export failed: {e}"))),
    }
}

/// Import a description set from JSON or YAML bytes.
///
/// Fails closed on an unsupported schema version or engine configuration,
/// exactly like the canonical TOML reader. The imported set is an
/// in-memory value only; writing it back to a description tree is a
/// separate, explicit decision by the caller.
pub fn import_descriptions(
    bytes: &[u8],
    format: DescriptionExport,
) -> Result<DescriptionSet, ToolError> {
    let dto: DescriptionSetDto = match format {
        DescriptionExport::Json => serde_json::from_slice(bytes)
            .map_err(|e| ToolError::Validation(format!("json description import failed: {e}")))?,
        DescriptionExport::Yaml => serde_yaml::from_slice(bytes)
            .map_err(|e| ToolError::Validation(format!("yaml description import failed: {e}")))?,
    };
    let set = DescriptionSet::from(dto);
    if let Some(meta) = &set.meta {
        if meta.schema_version != DESCRIPTION_SCHEMA_VERSION {
            return Err(ToolError::UnsupportedVersion {
                found: meta.schema_version.to_string(),
            });
        }
        Engine::from_config_pair(&meta.engine, &meta.dialect, meta.compatibility_level)?;
    }
    Ok(set)
}
