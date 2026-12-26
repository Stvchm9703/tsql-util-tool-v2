//! Reader for the version-2 TOML description directory.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::ToolError;

use super::model::{
    DESCRIPTION_SCHEMA_VERSION, DescriptionSet, MetaDescription, TableDescription, TableDoc,
    TypeCoreDoc, TypeDescription, TypeDoc,
};

/// Read a description directory (meta.toml plus per-object TOML files) into a
/// [`DescriptionSet`]. Unknown, missing or non-numeric schema versions are
/// errors; the reader never guesses.
pub fn read_description(root: &Path) -> Result<DescriptionSet, ToolError> {
    let meta = read_meta(root)?;

    let mut tables: Vec<TableDescription> = Vec::new();
    for doc in read_objects::<TableDoc>(root, "tables")? {
        let mut t = doc.table;
        t.dependencies_references = doc.dependencies.references;
        tables.push(t);
    }

    let mut views = Vec::new();
    for doc in read_objects::<super::model::ViewDoc>(root, "views")? {
        let mut v = doc.view;
        v.dependencies_references = doc.dependencies.references;
        views.push(v);
    }

    let mut procedures = Vec::new();
    for doc in read_objects::<super::model::ProcedureDoc>(root, "procedures")? {
        let mut p = doc.procedure;
        p.dependencies_references = doc.dependencies.references;
        procedures.push(p);
    }

    let mut functions = Vec::new();
    for doc in read_objects::<super::model::FunctionDoc>(root, "functions")? {
        let mut f = doc.function;
        f.dependencies_references = doc.dependencies.references;
        functions.push(f);
    }

    let mut indexes = Vec::new();
    for doc in read_objects::<super::model::IndexDoc>(root, "indexes")? {
        let mut i = doc.index;
        i.dependencies_references = doc.dependencies.references;
        indexes.push(i);
    }

    let mut types = Vec::new();
    for doc in read_objects::<TypeDoc>(root, "types")? {
        let ty = match doc.ty {
            TypeCoreDoc::Alias(a) => TypeDescription::Alias(a),
            TypeCoreDoc::Table(mut t) => {
                t.dependencies_references = doc.dependencies.references;
                TypeDescription::Table(t)
            }
        };
        types.push(ty);
    }

    let mut synonyms = Vec::new();
    for doc in read_objects::<super::model::SynonymDoc>(root, "synonyms")? {
        let mut s = doc.synonym;
        s.dependencies_references = doc.dependencies.references;
        synonyms.push(s);
    }

    Ok(DescriptionSet {
        meta: Some(meta),
        tables,
        views,
        procedures,
        functions,
        indexes,
        types,
        synonyms,
    })
}

/// Read and validate `meta.toml`. The schema version must be exactly 2.
fn read_meta(root: &Path) -> Result<MetaDescription, ToolError> {
    let path = root.join("meta.toml");
    let text = std::fs::read_to_string(&path).map_err(|_| ToolError::UnsupportedVersion {
        found: "missing meta.toml".to_string(),
    })?;
    let value: toml::Value = toml::from_str(&text).map_err(|e| ToolError::Toml(e.to_string()))?;

    let found = match value.get("schema_version") {
        None => "missing".to_string(),
        Some(v) => v.to_string(),
    };
    if found != DESCRIPTION_SCHEMA_VERSION.to_string() {
        return Err(ToolError::UnsupportedVersion { found });
    }

    let meta: MetaDescription = value
        .try_into()
        .map_err(|e: toml::de::Error| ToolError::Toml(e.to_string()))?;
    if meta.schema_version != DESCRIPTION_SCHEMA_VERSION {
        return Err(ToolError::UnsupportedVersion {
            found: meta.schema_version.to_string(),
        });
    }
    Ok(meta)
}

/// Read every `*.toml` file under `root/<dir>` (missing dir = empty).
fn read_objects<D>(root: &Path, dir: &str) -> Result<Vec<D>, ToolError>
where
    D: for<'de> Deserialize<'de>,
{
    let dir_path = root.join(dir);
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(&dir_path) {
        Ok(entries) => entries.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(_) => return Ok(Vec::new()),
    };
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(ToolError::Io)?;
        let doc: D = toml::from_str(&text)
            .map_err(|e| ToolError::Toml(format!("{}: {e}", path.display())))?;
        out.push(doc);
    }
    Ok(out)
}
