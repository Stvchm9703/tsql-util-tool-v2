//! Strict operation templates for migration SQL rendering.
//!
//! A `[generation.templates.<operation>]` binding in `migrate.toml` can
//! attach a SQL template and/or a message template to one operation key
//! of [`TEMPLATE_OPERATIONS`]. The SQL template's output replaces the
//! default renderer's statement for that change; the message template's
//! output is appended to the generation messages.
//!
//! Rendering reuses the strict MiniJinja environment of
//! [`crate::template::render`] (strict undefined, Jinja2 parity filters,
//! in-directory loader): the loader is rooted at the project directory so
//! `{% include %}`/`{% extends %}` can never leave the project, and the
//! template file itself must resolve inside the project. Templates are
//! trusted project code; snapshot text reaches them only as data
//! (`before`/`after` values, quoted names, change identity).

use std::path::{Path, PathBuf};

use minijinja::value::Serde;
use minijinja::{Value, context};
use serde::Serialize;

use crate::diff::{ChangeAction, ChangeRecord, ObjectDetail, ObjectKind};
use crate::error::ToolError;
use crate::migration::config::TEMPLATE_OPERATIONS;
use crate::migration::plan::PlanDirection;
use crate::template::render::{make_env, render_err};

// ---------------------------------------------------------------------------
// template context
// ---------------------------------------------------------------------------

/// Bracket-quoted identifiers of the changed object, pre-built for
/// templates: `[schema]`, `[name]`, the fully quoted `object` (all dotted
/// parts) and the quoted owning `parent` for columns and indexes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuotedNames {
    /// Quoted schema part, e.g. `[dbo]`.
    pub schema: String,
    /// Quoted last name part (column for column changes, object name
    /// otherwise), e.g. `[AccountCode]`.
    pub name: String,
    /// Every dotted part of the object quoted, e.g. `[dbo].[t].[c]`.
    pub object: String,
    /// Quoted owning object of columns and indexes, e.g. `[dbo].[t]`.
    pub parent: Option<String>,
}

/// Everything a template sees about one change. `before`/`after` are the
/// serialized object details of the two diff sides (`null` when the side
/// does not exist); templates treat them strictly as data.
pub struct TemplateContext<'a> {
    /// The change record being rendered.
    pub change: &'a ChangeRecord,
    /// `"up"` or `"down"`.
    pub direction: &'a str,
    /// Serialized before-side detail (JSON value, `null` if absent).
    pub before: serde_json::Value,
    /// Serialized after-side detail (JSON value, `null` if absent).
    pub after: serde_json::Value,
    /// Pre-quoted identifiers of the changed object.
    pub quoted: QuotedNames,
}

// ---------------------------------------------------------------------------
// operation keys
// ---------------------------------------------------------------------------

/// The template operation key of `change` in `direction`: the up key
/// names the forward operation, the down key the inverse operation
/// (`add_column` inverts to `drop_column` and back). Every returned key
/// is a member of [`TEMPLATE_OPERATIONS`].
pub fn operation_key(change: &ChangeRecord, direction: PlanDirection) -> &'static str {
    use ChangeAction::*;
    use ObjectKind::*;
    let (up, down) = match (change.kind, change.action) {
        (Table, Add) => ("add_table", "drop_table"),
        (Table, Drop) => ("drop_table", "add_table"),
        (Table, Alter) => ("alter_constraints", "alter_constraints"),
        (Column, Add) => ("add_column", "drop_column"),
        (Column, Drop) => ("drop_column", "add_column"),
        (Column, Alter) => ("alter_column", "alter_column"),
        (View, Add) => ("create_view", "drop_view"),
        (View, Alter) => ("alter_view", "alter_view"),
        (View, Drop) => ("drop_view", "create_view"),
        (Procedure, Add) => ("create_procedure", "drop_procedure"),
        (Procedure, Alter) => ("alter_procedure", "alter_procedure"),
        (Procedure, Drop) => ("drop_procedure", "create_procedure"),
        (Function, Add) => ("create_function", "drop_function"),
        (Function, Alter) => ("alter_function", "alter_function"),
        (Function, Drop) => ("drop_function", "create_function"),
        (Index, Add) => ("create_index", "drop_index"),
        (Index, Alter) => ("alter_index", "alter_index"),
        (Index, Drop) => ("drop_index", "create_index"),
        (Type, Add) => ("create_type", "drop_type"),
        (Type, Drop) => ("drop_type", "create_type"),
        // A type change without dependents and a swap with dependents
        // share the swap slot; only the no-dependent form renders. A swap
        // outside the type kind is a malformed record and maps there too.
        (Type, Alter) => ("swap_type", "swap_type"),
        (_, ChangeAction::TypeSwap) => ("swap_type", "swap_type"),
        (Synonym, Add) => ("create_synonym", "drop_synonym"),
        (Synonym, Alter) => ("alter_synonym", "alter_synonym"),
        (Synonym, Drop) => ("drop_synonym", "create_synonym"),
    };
    let selected = match direction {
        PlanDirection::Up => up,
        PlanDirection::Down => down,
    };
    debug_assert!(
        TEMPLATE_OPERATIONS.contains(&selected),
        "operation key '{selected}' must be a configured template operation"
    );
    selected
}

// ---------------------------------------------------------------------------
// template rendering
// ---------------------------------------------------------------------------

/// Render one operation template file against `ctx`.
///
/// `path` may be project-relative or absolute; either way it must resolve
/// to a file inside `project` (canonicalized containment check), and it
/// is rendered with the strict MiniJinja environment whose loader is
/// rooted at the project so included templates stay inside it too.
pub fn render_operation_template(
    project: &Path,
    path: &Path,
    ctx: &TemplateContext<'_>,
) -> Result<String, ToolError> {
    let resolved: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        project.join(path)
    };
    let project_root = std::fs::canonicalize(project)?;
    let template_path = std::fs::canonicalize(&resolved)?;
    if !template_path.starts_with(&project_root) {
        return Err(ToolError::PathEscape(format!(
            "template path '{}' is outside the project",
            path.display()
        )));
    }

    let source = std::fs::read_to_string(&template_path)?;
    let rel = template_path
        .strip_prefix(&project_root)
        .map_err(|_| {
            ToolError::PathEscape(format!(
                "template path '{}' is outside the project",
                path.display()
            ))
        })?
        .to_string_lossy()
        .replace('\\', "/");

    let env = make_env(&project_root);
    let template = env
        .template_from_named_str(&rel, &source)
        .map_err(render_err)?;
    let change = change_value(ctx.change);
    let rendered = template
        .render(context! {
            change => Value::from(Serde(&change)),
            direction => ctx.direction,
            before => Value::from(Serde(&ctx.before)),
            after => Value::from(Serde(&ctx.after)),
            quoted => Value::from(Serde(&ctx.quoted)),
        })
        .map_err(render_err)?;
    Ok(rendered)
}

// ---------------------------------------------------------------------------
// context construction (shared with the render module)
// ---------------------------------------------------------------------------

/// Serialized identity of a change record for template contexts.
fn change_value(change: &ChangeRecord) -> serde_json::Value {
    let action = match change.action {
        ChangeAction::Add => "add",
        ChangeAction::Drop => "drop",
        ChangeAction::Alter => "alter",
        ChangeAction::TypeSwap => "type_swap",
    };
    serde_json::json!({
        "id": change.id,
        "kind": change.kind.as_str(),
        "object": change.object,
        "parent": change.parent,
        "action": action,
        "depends_on": change.depends_on,
    })
}

/// One object detail as a JSON value for templates (`null` when absent).
/// The description models are serialized as data; table types (which have
/// no serde derive) are mapped by hand.
pub(crate) fn detail_value(detail: Option<&ObjectDetail>) -> serde_json::Value {
    let Some(detail) = detail else {
        return serde_json::Value::Null;
    };
    let value = match detail {
        ObjectDetail::Table(t) => serde_json::to_value(t),
        ObjectDetail::Column(c) => serde_json::to_value(c),
        ObjectDetail::Constraints(cs) => serde_json::to_value(cs),
        ObjectDetail::View(v) => serde_json::to_value(v),
        ObjectDetail::Procedure(p) => serde_json::to_value(p),
        ObjectDetail::Function(f) => serde_json::to_value(f),
        ObjectDetail::Index(i) => serde_json::to_value(i),
        ObjectDetail::Type(ty) => Ok(type_value(ty)),
        ObjectDetail::Synonym(s) => serde_json::to_value(s),
    };
    value.unwrap_or(serde_json::Value::Null)
}

/// A [`crate::description::TypeDescription`] as a JSON value; the enum has
/// no serde derive, so the two variants are mapped by hand.
fn type_value(ty: &crate::description::TypeDescription) -> serde_json::Value {
    use crate::description::TypeDescription;
    match ty {
        TypeDescription::Alias(a) => serde_json::json!({
            "variant": "alias",
            "schema": a.schema,
            "name": a.name,
            "base_type": a.base_type,
            "nullable": a.nullable,
        }),
        TypeDescription::Table(t) => serde_json::json!({
            "variant": "table",
            "schema": t.schema,
            "name": t.name,
            "columns": serde_json::to_value(&t.columns)
                .unwrap_or(serde_json::Value::Null),
        }),
    }
}

/// Pre-quoted identifiers of the changed object (see [`QuotedNames`]).
pub(crate) fn quoted_names(change: &ChangeRecord) -> QuotedNames {
    let parts: Vec<&str> = change.object.split('.').collect();
    QuotedNames {
        schema: quote_part(parts.first().copied().unwrap_or("")),
        name: quote_part(parts.last().copied().unwrap_or("")),
        object: parts.iter().map(|p| quote_part(p)).collect::<Vec<_>>().join("."),
        parent: change.parent.as_deref().map(quote_qn),
    }
}

/// Bracket-quote one identifier part; `]` is doubled: `a]b` -> `[a]]b]`.
pub(crate) fn quote_part(part: &str) -> String {
    format!("[{}]", part.replace(']', "]]"))
}

/// Quote a dotted, schema-qualified name: `dbo.Users` -> `[dbo].[Users]`.
pub(crate) fn quote_qn(qualified_name: &str) -> String {
    qualified_name
        .split('.')
        .map(quote_part)
        .collect::<Vec<_>>()
        .join(".")
}
