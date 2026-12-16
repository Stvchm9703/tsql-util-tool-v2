//! SQL Server 2017 DDL emitter for schema changes.
//!
//! Turns a list of [`SchemaChange`] values into a deterministic migration
//! script with valid batch (`GO`) boundaries:
//!
//! * identifiers are bracket-quoted with `]` doubled;
//! * a changed view is applied in place as `ALTER VIEW`, alone in its own
//!   batch, so it is always the first statement of that batch;
//! * a table-type change with dependents uses the five-step temporary-type
//!   swap — create the temp type, alter each dependent procedure to use it,
//!   drop the old type, create the new type, alter the dependents back —
//!   and then drops the temp type;
//! * drops are ordered dependents-first, so a routine that references a
//!   dropped object is itself dropped before the object disappears.
//!
//! Fail-closed: a change kind the emitter cannot render as complete DDL
//! returns [`ToolError::Unsupported`] before any SQL is produced. Statement
//! bodies a change record does not carry (view definitions, table-type
//! columns, dependent routine bodies) are marked with explicit `-- TODO:`
//! comments, so the script is never silently incomplete.

use std::collections::BTreeSet;

use super::changes::{ObjectKind, SchemaChange};
use crate::error::ToolError;

// ---------------------------------------------------------------------------
// Identifier quoting
// ---------------------------------------------------------------------------

/// Bracket-quote one identifier part; `]` is doubled: `a]b` -> `[a]]b]`.
fn quote_part(part: &str) -> String {
    format!("[{}]", part.replace(']', "]]"))
}

/// Quote a dotted, schema-qualified name: `dbo.Users` -> `[dbo].[Users]`.
fn quote_qn(qualified_name: &str) -> String {
    qualified_name
        .split('.')
        .map(quote_part)
        .collect::<Vec<_>>()
        .join(".")
}

/// Temporary name used during a type swap: `dbo.T` -> `dbo.T__migtmp`.
fn temp_qn(qualified_name: &str) -> String {
    match qualified_name.rfind('.') {
        Some(dot) => format!(
            "{}.{}__migtmp",
            &qualified_name[..dot],
            &qualified_name[dot + 1..]
        ),
        None => format!("{qualified_name}__migtmp"),
    }
}

// ---------------------------------------------------------------------------
// Statement helpers
// ---------------------------------------------------------------------------

/// `DROP` keyword for kinds whose drop statement is self-contained. Columns
/// and indexes need their parent object, which the change record does not
/// carry, so those drops are unsupported.
fn drop_keyword(kind: ObjectKind) -> Option<&'static str> {
    match kind {
        ObjectKind::Table => Some("TABLE"),
        ObjectKind::View => Some("VIEW"),
        ObjectKind::Procedure => Some("PROCEDURE"),
        ObjectKind::Function => Some("FUNCTION"),
        ObjectKind::Type => Some("TYPE"),
        ObjectKind::Synonym => Some("SYNONYM"),
        ObjectKind::Column | ObjectKind::Index => None,
    }
}

/// Dependency rank for drop ordering: dependent routines first, then views
/// (which the routines may reference), then the referenced objects (tables,
/// types, synonyms).
fn drop_rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Procedure | ObjectKind::Function => 0,
        ObjectKind::View => 1,
        _ => 2,
    }
}

/// The six-step, GO-separated statement sequence of a type swap, in order:
///
/// 1. create the temp type (carrying the new definition),
/// 2. `ALTER` each dependent procedure to use the temp type,
/// 3. drop the old type (now unreferenced),
/// 4. create the new type under the original name,
/// 5. `ALTER` each dependent back to the original name,
/// 6. drop the temp type.
///
/// Each step is its own batch because the `ALTER PROCEDURE` statements must
/// start a batch in SQL Server 2017.
fn type_swap_batches(qualified_name: &str, dependents: &[String]) -> Vec<Vec<String>> {
    // Sorted, deduplicated dependents keep the block deterministic.
    let deps: BTreeSet<&str> = dependents.iter().map(String::as_str).collect();
    let tmp = temp_qn(qualified_name);
    let mut batches = Vec::new();

    // (1) Temp type carrying the new definition.
    batches.push(vec![format!(
        "CREATE TYPE {}; -- TODO: new table-type definition",
        quote_qn(&tmp)
    )]);
    // (2) Point each dependent at the temp type.
    for dep in &deps {
        batches.push(vec![format!(
            "ALTER PROCEDURE {}; -- TODO: use {}",
            quote_qn(dep),
            quote_qn(&tmp)
        )]);
    }
    // (3) The old type is now unreferenced; drop it.
    batches.push(vec![format!("DROP TYPE {};", quote_qn(qualified_name))]);
    // (4) Recreate the type under its original name with the new definition.
    batches.push(vec![format!(
        "CREATE TYPE {}; -- TODO: new table-type definition",
        quote_qn(qualified_name)
    )]);
    // (5) Point each dependent back at the original name.
    for dep in &deps {
        batches.push(vec![format!(
            "ALTER PROCEDURE {}; -- TODO: restore {}",
            quote_qn(dep),
            quote_qn(qualified_name)
        )]);
    }
    // (6) The temp type is now unreferenced; drop it.
    batches.push(vec![format!("DROP TYPE {};", quote_qn(&tmp))]);

    batches
}

// ---------------------------------------------------------------------------
// Emitter
// ---------------------------------------------------------------------------

/// Emit a deterministic SQL Server 2017 migration script for `changes`.
///
/// Batch boundaries are valid for SQL Server 2017: module statements
/// (`ALTER VIEW`, the swap's `ALTER PROCEDURE` steps) each start their own
/// GO-terminated batch, and drops are ordered dependents-first so a
/// referencing object never outlives its dependency in the drop phase.
///
/// Fail-closed: an unsupported change kind returns [`ToolError::Unsupported`]
/// and no partial script is produced.
pub fn emit_schema_sql(changes: &[SchemaChange]) -> Result<String, ToolError> {
    // Classify every change up front; an unsupported kind aborts before any
    // SQL is assembled.
    // (dependency rank, DROP keyword, qualified name)
    let mut drops: Vec<(u8, &'static str, &str)> = Vec::new();
    let mut altered_views: Vec<&str> = Vec::new();
    let mut swaps: Vec<(&str, &Vec<String>)> = Vec::new();

    for change in changes {
        match change {
            SchemaChange::Drop {
                kind,
                qualified_name,
            } => {
                let Some(keyword) = drop_keyword(*kind) else {
                    return Err(ToolError::Unsupported(format!(
                        "a {} drop (`{qualified_name}`) needs its parent object, which the \
                         change record does not carry",
                        kind.as_str()
                    )));
                };
                drops.push((drop_rank(*kind), keyword, qualified_name.as_str()));
            }
            SchemaChange::Replace {
                kind: ObjectKind::View,
                qualified_name,
            } => altered_views.push(qualified_name.as_str()),
            SchemaChange::TypeSwap {
                qualified_name,
                dependents,
            } => swaps.push((qualified_name.as_str(), dependents)),
            SchemaChange::Add {
                kind,
                qualified_name,
            }
            | SchemaChange::Replace {
                kind,
                qualified_name,
            } => {
                return Err(ToolError::Unsupported(format!(
                    "creating or altering {} `{qualified_name}` needs the object definition, \
                     which the change record does not carry",
                    kind.as_str()
                )));
            }
        }
    }

    // Deterministic order within each group.
    drops.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(b.2)));
    altered_views.sort_unstable();
    swaps.sort_by(|a, b| a.0.cmp(b.0));

    // Assemble batches: the drop phase (one batch, dependents first), then
    // type swaps, then in-place view alters; each module statement of the
    // latter two groups is alone in its own batch.
    let mut batches: Vec<Vec<String>> = Vec::new();

    if !drops.is_empty() {
        batches.push(
            drops
                .iter()
                .map(|(_, keyword, qn)| format!("DROP {keyword} {};", quote_qn(qn)))
                .collect(),
        );
    }
    for (qn, dependents) in swaps {
        batches.extend(type_swap_batches(qn, dependents));
    }
    for qn in altered_views {
        batches.push(vec![format!(
            "ALTER VIEW {}; -- TODO: view definition",
            quote_qn(qn)
        )]);
    }

    if batches.is_empty() {
        return Ok(String::new());
    }

    // Every batch is GO-terminated so a module statement can never share a
    // batch with a preceding statement.
    Ok(format!(
        "{}\nGO\n",
        batches
            .iter()
            .map(|batch| batch.join("\n"))
            .collect::<Vec<_>>()
            .join("\nGO\n")
    ))
}
