//! Writer for the version-2 TOML description directory.
//!
//! Every object name is validated BEFORE any file is written: a name that
//! could place a file outside `root` is rejected with
//! [`ToolError::PathEscape`].

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::ToolError;
use tracing_indicatif::span_ext::IndicatifSpanExt;

use super::model::{
    DESCRIPTION_SCHEMA_VERSION, DependenciesDoc, DescriptionSet, FunctionDoc, IndexDoc,
    ProcedureDoc, SynonymDoc, TableDoc, TypeCoreDoc, TypeDoc, ViewDoc,
};

/// Write a description set as one TOML file per object under `root`.
///
/// Names are validated first; nothing is written unless every object passes.
pub fn write_description(root: &Path, set: &DescriptionSet) -> Result<(), ToolError> {
    let mut plan: Vec<(PathBuf, String)> = Vec::new();

    // meta.toml
    let mut meta = set.meta.clone().unwrap_or_default();
    meta.schema_version = DESCRIPTION_SCHEMA_VERSION;
    plan.push((
        root.join("meta.toml"),
        toml::to_string(&meta).map_err(|e| ToolError::Toml(e.to_string()))?,
    ));

    // tables
    for t in &set.tables {
        let mut t = t.clone();
        if t.schema.is_empty() {
            t.schema = "dbo".to_string();
        }
        let deps = DependenciesDoc {
            references: t.dependencies_references.clone(),
        };
        add_object(
            &mut plan,
            root,
            "tables",
            t.schema.clone(),
            t.name.clone(),
            &TableDoc {
                table: t,
                dependencies: deps,
            },
        )?;
    }

    // views
    for v in &set.views {
        let mut v = v.clone();
        if v.schema.is_empty() {
            v.schema = "dbo".to_string();
        }
        let deps = DependenciesDoc {
            references: v.dependencies_references.clone(),
        };
        add_object(
            &mut plan,
            root,
            "views",
            v.schema.clone(),
            v.name.clone(),
            &ViewDoc {
                view: v,
                dependencies: deps,
            },
        )?;
    }

    // procedures
    for p in &set.procedures {
        let mut p = p.clone();
        if p.schema.is_empty() {
            p.schema = "dbo".to_string();
        }
        let deps = DependenciesDoc {
            references: p.dependencies_references.clone(),
        };
        add_object(
            &mut plan,
            root,
            "procedures",
            p.schema.clone(),
            p.name.clone(),
            &ProcedureDoc {
                procedure: p,
                dependencies: deps,
            },
        )?;
    }

    // functions
    for f in &set.functions {
        let mut f = f.clone();
        if f.schema.is_empty() {
            f.schema = "dbo".to_string();
        }
        let deps = DependenciesDoc {
            references: f.dependencies_references.clone(),
        };
        add_object(
            &mut plan,
            root,
            "functions",
            f.schema.clone(),
            f.name.clone(),
            &FunctionDoc {
                function: f,
                dependencies: deps,
            },
        )?;
    }

    // indexes
    for i in &set.indexes {
        let mut i = i.clone();
        if i.schema.is_empty() {
            i.schema = "dbo".to_string();
        }
        let deps = DependenciesDoc {
            references: i.dependencies_references.clone(),
        };
        add_object(
            &mut plan,
            root,
            "indexes",
            i.schema.clone(),
            i.name.clone(),
            &IndexDoc {
                index: i,
                dependencies: deps,
            },
        )?;
    }

    // types
    for ty in &set.types {
        match ty {
            super::model::TypeDescription::Alias(a) => {
                let mut a = a.clone();
                if a.schema.is_empty() {
                    a.schema = "dbo".to_string();
                }
                add_object(
                    &mut plan,
                    root,
                    "types",
                    a.schema.clone(),
                    a.name.clone(),
                    &TypeDoc {
                        ty: TypeCoreDoc::Alias(a),
                        dependencies: DependenciesDoc::default(),
                    },
                )?;
            }
            super::model::TypeDescription::Table(t) => {
                let mut t = t.clone();
                if t.schema.is_empty() {
                    t.schema = "dbo".to_string();
                }
                let deps = DependenciesDoc {
                    references: t.dependencies_references.clone(),
                };
                add_object(
                    &mut plan,
                    root,
                    "types",
                    t.schema.clone(),
                    t.name.clone(),
                    &TypeDoc {
                        ty: TypeCoreDoc::Table(t),
                        dependencies: deps,
                    },
                )?;
            }
        }
    }

    // synonyms
    for s in &set.synonyms {
        let mut s = s.clone();
        if s.schema.is_empty() {
            s.schema = "dbo".to_string();
        }
        let deps = DependenciesDoc {
            references: s.dependencies_references.clone(),
        };
        add_object(
            &mut plan,
            root,
            "synonyms",
            s.schema.clone(),
            s.name.clone(),
            &SynonymDoc {
                synonym: s,
                dependencies: deps,
            },
        )?;
    }

    // Phase 2: all names validated — write everything. One bar over the
    // full plan: the object count is known, so this is a counted bar.
    let span = tracing::info_span!("write_description");
    span.pb_set_message(&root.display().to_string());
    span.pb_set_style(&crate::progress::counted_style());
    let _span_guard = span.enter();
    span.pb_set_length(plan.len() as u64);
    for (path, content) in &plan {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(ToolError::Io)?;
        }
        std::fs::write(path, content).map_err(ToolError::Io)?;
        span.pb_inc(1);
    }
    Ok(())
}

/// Validate one name component and add the serialized object to the plan.
fn add_object<T: Serialize>(
    plan: &mut Vec<(PathBuf, String)>,
    root: &Path,
    dir: &str,
    schema: String,
    name: String,
    doc: &T,
) -> Result<(), ToolError> {
    validate_object_name(&schema)?;
    validate_object_name(&name)?;
    let text = toml::to_string(doc).map_err(|e| ToolError::Toml(e.to_string()))?;
    plan.push((
        root.join(dir).join(format!(
            "{}.{}.toml",
            safe_file_component(&schema),
            safe_file_component(&name)
        )),
        text,
    ));
    Ok(())
}

/// Percent-encode characters that cannot appear in a Windows file name.
///
/// Object names come straight from the catalog (`sys.objects`, `sys.indexes`,
/// ...) and may legally contain `< > : " / \ | ? *` or control characters, but
/// those characters are invalid in file names on Windows (os error 123). Each
/// such character is encoded as `%XX`; `%` itself is always encoded as `%25`
/// so the mapping is injective and two different catalog names can never
/// collapse onto one file name. Decoding is never needed: the object's real
/// name is authoritative inside the TOML body, the file stem is only a key.
pub fn safe_file_component(name: &str) -> String {
    const INVALID: &str = "<>:\"/\\|?*";
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch == '%' || ch.is_ascii_control() || INVALID.contains(ch) {
            out.push_str(&format!("%{:02X}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

/// Reject names that would produce a path outside `root`: `..` segments,
/// separators, or drive letters.
fn validate_object_name(name: &str) -> Result<(), ToolError> {
    if name.is_empty() {
        return Err(ToolError::Validation("empty object name".to_string()));
    }
    let bytes = name.as_bytes();
    let has_drive_letter = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if name.contains("..") || name.contains('/') || name.contains('\\') || has_drive_letter {
        return Err(ToolError::PathEscape(name.to_string()));
    }
    Ok(())
}
