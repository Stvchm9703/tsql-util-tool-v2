//! Offline use cases: parse, diff, generate, init-template, version-check.
//!
//! Each function is thin orchestration over the core modules (`sql`,
//! `description`, `diff`, `template`, `prisma`); the CLI adds no business
//! logic on top of them.
//!
//! Output contract (mirroring the Python tool): normal output goes to
//! stdout, warnings about skipped files go to stderr, and every failure is
//! returned as a [`ToolError`] so the caller can exit non-zero.

use std::fs;
use std::path::Path;

use crate::description::{
    DESCRIPTION_SCHEMA_VERSION, DescriptionSet, read_description, write_description,
};
use crate::diff::{diff_dirs, emit_schema_sql};
use crate::error::ToolError;
use crate::prisma::render_prisma;
use crate::sql::parse_ddl_dir;
use crate::template::generate_templates;

// ---------------------------------------------------------------------------
// parse
// ---------------------------------------------------------------------------

/// Parse a directory of DDL `.sql` files into a version-2 TOML description
/// directory.
///
/// Prints `parsed N objects to <dest>` on success, where N counts every
/// parsed object (tables, views, procedures, functions, indexes, types and
/// synonyms).
pub fn parse_to_dir(ddl: &Path, dest: &Path, db_name: &str) -> Result<(), ToolError> {
    let set = parse_ddl_dir(ddl, db_name)?;
    write_description(dest, &set)?;
    println!(
        "parsed {} objects to {}",
        object_count(&set),
        dest.display()
    );
    Ok(())
}

/// Export a Prisma schema rendered from an existing description directory.
pub fn prisma_from_dir(desc_dir: &Path, out: &Path) -> Result<(), ToolError> {
    let set = read_description(desc_dir)?;
    let schema = render_prisma(&set)?;
    fs::write(out, schema)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------

/// Compute the migration SQL taking `before` to `after`.
///
/// Strict mode fails closed on any unreadable object file, so the caller
/// writes no output. Non-strict mode continues: the tolerant directory
/// loader inside [`diff_dirs`] prints one
/// `warning: skipping unreadable object file <path>` line per failed file to
/// stderr, so an unreadable object can never become an implied DROP.
pub fn diff_to_sql(before: &Path, after: &Path, strict: bool) -> Result<String, ToolError> {
    let changes = diff_dirs(before, after, strict)?;
    emit_schema_sql(&changes)
}

// ---------------------------------------------------------------------------
// generate
// ---------------------------------------------------------------------------

/// Render every `.j2` template in `template_dir` against the description
/// directory `desc_dir` into `output_dir`; returns the number of files
/// written.
pub fn generate_from_dirs(
    desc_dir: &Path,
    template_dir: &Path,
    output_dir: &Path,
) -> Result<usize, ToolError> {
    let set = read_description(desc_dir)?;
    let written = generate_templates(&set, template_dir, output_dir)?;
    Ok(written.len())
}

// ---------------------------------------------------------------------------
// init-template
// ---------------------------------------------------------------------------

/// Scaffold a minimal example template directory at `output`.
///
/// The example files exercise every context key (`tables`, `views`,
/// `procedures`, `functions`, `indexes`, `types`, `synonyms`), the four
/// filters (`csharp_type`, `python_type`, `pascal_case`, `snake_case`) and
/// a `{{ table.name }}` per-object output file name. Existing files are
/// never overwritten, and nothing is written unless every target path is
/// free.
pub fn init_template(output: &Path) -> Result<(), ToolError> {
    for (rel, _) in EXAMPLE_TEMPLATES {
        let dest = output.join(rel);
        if dest.exists() {
            return Err(ToolError::Validation(format!(
                "refusing to overwrite existing file {}",
                dest.display()
            )));
        }
    }

    fs::create_dir_all(output)?;
    for (rel, content) in EXAMPLE_TEMPLATES {
        let dest = output.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, content)?;
    }
    Ok(())
}

/// The example template files written by [`init_template`]. The Python
/// `generate/init_template.py` file list was not available on this machine,
/// so this minimal set covers the documented context surface instead.
const EXAMPLE_TEMPLATES: &[(&str, &str)] = &[
    (
        "README.md.j2",
        r#"# Example templates

This directory was scaffolded by `tsql-util init-template`.
Render it against a description directory with `tsql-util generate`.

The `.j2` files demonstrate the render context keys (`tables`, `views`,
`procedures`, `functions`, `indexes`, `types`, `synonyms`), the filters
(`csharp_type`, `python_type`, `pascal_case`, `snake_case`) and the
{% raw %}{{ table.name }}{% endraw %} per-object output file name pattern.
"#,
    ),
    (
        "tables.md.j2",
        r#"# Tables

{% for table in tables %}
## {{ table.qualified_name }}

{% for column in table.columns %}
- {{ column.name }} {{ column.data_type }}{% if column.nullable %} (nullable){% endif %} - C# `{{ column.data_type | csharp_type }}`, Python `{{ column.data_type | python_type }}`
{% endfor %}

{% endfor %}
"#,
    ),
    (
        "views.md.j2",
        r#"# Views

{% for view in views %}
## {{ view.qualified_name }}

Columns: {% for column in view.columns %}{{ column.name }}{% if not loop.last %}, {% endif %}{% endfor %}

```sql
{{ view.body }}
```

{% endfor %}
"#,
    ),
    (
        "procedures.md.j2",
        r#"# Procedures

{% for procedure in procedures %}
## {{ procedure.qualified_name }}

Parameters: {% for parameter in procedure.parameters %}{{ parameter.name }} {{ parameter.data_type }}{% if not loop.last %}, {% endif %}{% endfor %}

```sql
{{ procedure.body }}
```

{% endfor %}
"#,
    ),
    (
        "functions.md.j2",
        r#"# Functions

{% for function in functions %}
## {{ function.qualified_name }}

Returns: {{ function.return_type if function.return_type else "(none)" }}

```sql
{{ function.body }}
```

{% endfor %}
"#,
    ),
    (
        "indexes.md.j2",
        r#"# Indexes

{% for index in indexes %}
## {{ index.name }} on {{ index.schema }}.{{ index.table }}

- unique: {{ index.unique }}
- clustered: {{ index.clustered }}
- columns: {% for column in index.columns %}{{ column.name }} {{ column.direction }}{% if not loop.last %}, {% endif %}{% endfor %}
{% endfor %}
"#,
    ),
    (
        "types.md.j2",
        r#"# Types

{% for type in types %}
- {{ type.qualified_name }} ({{ type.kind }})
{% endfor %}
"#,
    ),
    (
        "synonyms.md.j2",
        r#"# Synonyms

{% for synonym in synonyms %}
- {{ synonym.qualified_name }} -> {{ synonym.target_schema }}.{{ synonym.target_name }}
{% endfor %}
"#,
    ),
    (
        // Per-object template: one output file per table, named after the
        // table. Output is SQL, so it runs through the dialect-bound
        // formatter with raw fallback.
        "{{ table.name }}.sql.j2",
        r#"-- Example per-object template: one file is rendered per table.
-- Object: {{ table.qualified_name }}
-- PascalCase name: {{ table.name | pascal_case }}
-- snake_case name: {{ table.name | snake_case }}
{% for column in table.columns %}
-- {{ column.name }} {{ column.data_type }}: C# {{ column.data_type | csharp_type }}, Python {{ column.data_type | python_type }}{% if column.nullable %} (nullable){% endif %}
{% endfor %}
"#,
    ),
];

// ---------------------------------------------------------------------------
// version-check
// ---------------------------------------------------------------------------

/// Check the description schema versions of two directories.
///
/// Prints the same three lines as the Python tool, then succeeds only when
/// both directories carry (equal) schema version
/// [`DESCRIPTION_SCHEMA_VERSION`]. Missing, unknown or drifted versions are
/// reported as `unknown`/raw numbers and fail with a validation error.
pub fn version_check(before: &Path, after: &Path) -> Result<(), ToolError> {
    let source = schema_version_of_dir(before);
    let target = schema_version_of_dir(after);

    println!("Current tool schema version : {DESCRIPTION_SCHEMA_VERSION}");
    println!("Source schema version       : {}", show_version(source));
    println!("Target schema version       : {}", show_version(target));

    if source == Some(DESCRIPTION_SCHEMA_VERSION as i64)
        && target == Some(DESCRIPTION_SCHEMA_VERSION as i64)
    {
        Ok(())
    } else {
        Err(ToolError::Validation(format!(
            "schema version mismatch or unsupported version (source={}, target={})",
            show_version(source),
            show_version(target)
        )))
    }
}

/// Tolerantly read a directory's `schema_version` from `meta.toml`.
///
/// Mirrors the private helper in `diff::changes`: any missing or unreadable
/// `meta.toml`, or a non-integer version, yields `None` ("unknown") instead
/// of an error, so `version-check` can still print and exit 1.
fn schema_version_of_dir(root: &Path) -> Option<i64> {
    let text = fs::read_to_string(root.join("meta.toml")).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    value.get("schema_version")?.as_integer()
}

fn show_version(version: Option<i64>) -> String {
    match version {
        Some(v) => v.to_string(),
        None => "unknown".to_string(),
    }
}

fn object_count(set: &DescriptionSet) -> usize {
    set.tables.len()
        + set.views.len()
        + set.procedures.len()
        + set.functions.len()
        + set.indexes.len()
        + set.types.len()
        + set.synonyms.len()
}
