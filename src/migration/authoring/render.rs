//! SQL rendering for scoped migration authoring: turn the change records
//! of a [`ScopedDiff`] into executable up/down SQL, in dependency order
//! and valid SQL Server batches, using project operation templates where
//! configured.
//!
//! Generation policy: `error` (the default) stops at the first failure
//! and lists the remaining change ids in `skipped`; `warn` continues with
//! the independent changes, and a change that depends on a failed change
//! (via `depends_on` or its parent object) fails with `blocked_by`. Work
//! that cannot be done safely becomes a `-- tsql-util:manual <id>
//! <reason>` line in place of its SQL — never placeholder DDL.
//!
//! Down sections are emitted as SQL only when every change has a safe
//! inverse; data-losing inverses (re-adding a dropped column or table,
//! narrowing a widened column) make the down incomplete, and the
//! assembler writes the whole inverse as comments plus one manual marker
//! instead.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::description::{DescriptionSet, TypeDescription};
use crate::diff::{ChangeAction, ChangeRecord, ObjectDetail, ObjectKind};
use crate::error::ToolError;
use crate::migration::config::{GenerationConfig, OnGenerationError};
use crate::migration::file::{
    MANUAL_MARKER, has_manual_marker, is_marker, manual_markers, reject_sqlcmd,
};
use crate::migration::plan::PlanDirection;
use crate::restore::{column_lines, index_ddl, table_ddl};
use crate::sql::parse::rank_objects;
use crate::sql::split_go_batches;

use super::ScopedDiff;
use super::templates::{
    TemplateContext, detail_value, operation_key, quote_part, quote_qn, quoted_names,
    render_operation_template,
};

// ---------------------------------------------------------------------------
// public outcome model
// ---------------------------------------------------------------------------

/// Why one change could not be rendered. A change blocked by an earlier
/// failure carries that failure's change id in `blocked_by`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderFailure {
    /// Change id of the failed change.
    pub change_id: String,
    /// Human-readable reason; also the reason text of its manual marker.
    pub message: String,
    /// Change id of the failure this change was blocked by, if any.
    pub blocked_by: Option<String>,
}

/// The rendered migration for one scoped diff.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderOutcome {
    /// Change id -> up SQL with `GO` terminators. Failed changes carry
    /// their manual-marker line in place of SQL; skipped changes
    /// (error policy) are absent.
    pub up: BTreeMap<String, String>,
    /// Change id -> down SQL with `GO` terminators; empty unless
    /// `down_complete`.
    pub down: BTreeMap<String, String>,
    /// True only when every change has a safe inverse.
    pub down_complete: bool,
    /// True when no change failed (no failures, no manual markers).
    pub up_complete: bool,
    /// Every failure, in render order.
    pub failures: Vec<RenderFailure>,
    /// Change ids never attempted because an earlier failure stopped
    /// generation under the `error` policy.
    pub skipped: Vec<String>,
    /// Message-template outputs, in the order their operations rendered.
    pub messages: Vec<String>,
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

/// Render the up (and, when fully reversible, down) SQL of `diff` under
/// the generation policy and templates of `generation`. Template paths
/// resolve inside `project`.
pub fn render_changes(
    diff: &ScopedDiff,
    generation: &GenerationConfig,
    project: &Path,
) -> RenderOutcome {
    let error_policy = generation.on_generation_error == OnGenerationError::Error;
    let ordered = order_records(&diff.records);

    let mut up: BTreeMap<String, String> = BTreeMap::new();
    let mut failures: Vec<RenderFailure> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut messages: Vec<String> = Vec::new();
    // (change id, object) of every failed change, for dependency blocking.
    let mut failed_objects: Vec<(String, String)> = Vec::new();

    for record in &ordered {
        // Error policy: stop at the first failure; the rest is skipped.
        if error_policy && !failures.is_empty() {
            skipped.push(record.id.clone());
            continue;
        }
        // Warn policy: a change depending on a failed change (via
        // depends_on or its parent object) fails with blocked_by.
        if let Some((blocker_id, blocker_object)) = find_blocker(record, &failed_objects) {
            let message =
                format!("blocked by failed change {blocker_id} ({blocker_object})");
            record_failure(
                record,
                message,
                Some(blocker_id),
                &mut up,
                &mut failures,
                &mut failed_objects,
            );
            continue;
        }

        let key = operation_key(record, PlanDirection::Up);
        let binding = generation.templates.get(key).cloned();
        let ctx = template_ctx(record, "up");

        // SQL: a bound template replaces the default renderer; template
        // errors are render failures under the policy.
        let statements = match binding.as_ref().and_then(|b| b.sql.as_ref()) {
            Some(path) => match render_operation_template(project, path, &ctx) {
                Ok(text) => text,
                Err(e) => {
                    let message = format!("sql template for '{key}' failed: {e}");
                    record_failure(record, message, None, &mut up, &mut failures, &mut failed_objects);
                    continue;
                }
            },
            None => match default_up(record) {
                Ok(sql) => sql,
                Err(message) => {
                    record_failure(record, message, None, &mut up, &mut failures, &mut failed_objects);
                    continue;
                }
            },
        };

        // Message templates run after the operation rendered; their
        // errors are render failures under the policy too.
        if let Some(message_path) = binding.as_ref().and_then(|b| b.message.clone()) {
            match render_operation_template(project, &message_path, &ctx) {
                Ok(text) => messages.push(text),
                Err(e) => {
                    let message = format!("message template for '{key}' failed: {e}");
                    record_failure(record, message, None, &mut up, &mut failures, &mut failed_objects);
                    continue;
                }
            }
        }

        up.insert(record.id.clone(), terminate(&statements));
    }

    // Down: only when the up side is complete and every change has a
    // safe inverse. Inverses render in reverse up order.
    let mut down: BTreeMap<String, String> = BTreeMap::new();
    let mut down_complete = false;
    if failures.is_empty() {
        let mut inverses: Vec<(&ChangeRecord, String)> = Vec::new();
        let mut complete = true;
        'down: for record in ordered.iter().rev() {
            let key = operation_key(record, PlanDirection::Down);
            if let Some(path) = generation.templates.get(key).and_then(|b| b.sql.clone()) {
                match render_operation_template(project, &path, &template_ctx(record, "down")) {
                    Ok(text) => inverses.push((record, text)),
                    Err(e) => {
                        failures.push(RenderFailure {
                            change_id: record.id.clone(),
                            message: format!("down template for '{key}' failed: {e}"),
                            blocked_by: None,
                        });
                        complete = false;
                        if error_policy {
                            break 'down;
                        }
                    }
                }
            } else if let Some(sql) = default_down(record) {
                inverses.push((record, sql));
            } else {
                // No safe inverse (re-adding dropped data, narrowing, or
                // an inverse that is itself unrenderable).
                complete = false;
            }
        }
        if complete && failures.is_empty() {
            down_complete = true;
            for (record, sql) in inverses {
                down.insert(record.id.clone(), terminate(&sql));
            }
        }
    }

    RenderOutcome {
        up,
        down,
        down_complete,
        up_complete: failures.is_empty(),
        failures,
        skipped,
        messages,
    }
}

/// Final structural check of an assembled migration file: the batch
/// splitting succeeds, no SQLCMD-only syntax is present, there is
/// exactly one `-- migrate:up` and one `-- migrate:down` marker (up
/// first), and — when `expect_complete_up` — the up section carries no
/// manual marker.
pub fn validate_assembled(text: &str, expect_complete_up: bool) -> Result<(), ToolError> {
    split_go_batches(text)?;
    reject_sqlcmd(text)?;

    let mut up_markers = Vec::new();
    let mut down_markers = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if is_marker(line, "migrate:up") {
            up_markers.push(index);
        } else if is_marker(line, "migrate:down") {
            down_markers.push(index);
        }
    }
    if up_markers.len() != 1 {
        return Err(ToolError::Validation(format!(
            "assembled migration must contain exactly one -- migrate:up marker, found {}",
            up_markers.len()
        )));
    }
    if down_markers.len() != 1 {
        return Err(ToolError::Validation(format!(
            "assembled migration must contain exactly one -- migrate:down marker, found {}",
            down_markers.len()
        )));
    }
    if down_markers[0] < up_markers[0] {
        return Err(ToolError::Validation(
            "the -- migrate:down marker precedes the -- migrate:up marker".to_string(),
        ));
    }

    if expect_complete_up {
        // The up section is everything between the two markers.
        let up_section: String = text
            .lines()
            .skip(up_markers[0] + 1)
            .take(down_markers[0] - up_markers[0] - 1)
            .collect::<Vec<_>>()
            .join("\n");
        let ids = manual_markers(&up_section);
        if has_manual_marker(&up_section) {
            return Err(ToolError::Validation(format!(
                "up section contains unresolved manual marker(s): {}",
                ids.join(", ")
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// shared render helpers
// ---------------------------------------------------------------------------

/// Record one failure: the manual-marker line takes the change's up slot,
/// and the failed object becomes a blocker for its dependents.
fn record_failure(
    record: &ChangeRecord,
    message: String,
    blocked_by: Option<String>,
    up: &mut BTreeMap<String, String>,
    failures: &mut Vec<RenderFailure>,
    failed_objects: &mut Vec<(String, String)>,
) {
    up.insert(record.id.clone(), manual_line(&record.id, &message));
    failures.push(RenderFailure {
        change_id: record.id.clone(),
        message,
        blocked_by,
    });
    failed_objects.push((record.id.clone(), record.object.clone()));
}

/// The first failed change `record` depends on, via `depends_on` or its
/// parent object (case-insensitive qualified-name comparison).
fn find_blocker(
    record: &ChangeRecord,
    failed: &[(String, String)],
) -> Option<(String, String)> {
    for (change_id, object) in failed {
        let parent_blocked = record
            .parent
            .as_deref()
            .is_some_and(|parent| parent.eq_ignore_ascii_case(object));
        let dep_blocked = record
            .depends_on
            .iter()
            .any(|dep| dep.eq_ignore_ascii_case(object));
        if parent_blocked || dep_blocked {
            return Some((change_id.clone(), object.clone()));
        }
    }
    None
}

/// `-- tsql-util:manual <id> <reason>` with the reason flattened to one
/// line.
fn manual_line(id: &str, reason: &str) -> String {
    let flat: String = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{MANUAL_MARKER} {id} {flat}")
}

/// Statements as one GO-terminated batch: trailing whitespace trimmed,
/// then `\nGO\n`.
fn terminate(statements: &str) -> String {
    format!("{}\nGO\n", statements.trim_end())
}

/// `NULL` / `NOT NULL` — nullability is always stated explicitly.
fn nullability(nullable: bool) -> &'static str {
    if nullable { "NULL" } else { "NOT NULL" }
}

/// Build the template context of one change for one direction.
fn template_ctx<'a>(record: &'a ChangeRecord, direction: &'a str) -> TemplateContext<'a> {
    TemplateContext {
        change: record,
        direction,
        before: detail_value(record.before.as_ref()),
        after: detail_value(record.after.as_ref()),
        quoted: quoted_names(record),
    }
}

// ---------------------------------------------------------------------------
// ordering
// ---------------------------------------------------------------------------

/// Render phases: module drops (dependents first), structural changes
/// (types, tables, columns, synonyms), module creates/alters in
/// dependency rank, indexes last.
fn phase_of(record: &ChangeRecord) -> u8 {
    match (record.kind, record.action) {
        (
            ObjectKind::Procedure | ObjectKind::Function | ObjectKind::View,
            ChangeAction::Drop,
        ) => 0,
        (ObjectKind::Procedure | ObjectKind::Function | ObjectKind::View, _) => 2,
        (ObjectKind::Index, _) => 3,
        _ => 1,
    }
}

/// Drop ordering inside phase 0: dependent routines first, then views
/// (which the routines may reference).
fn drop_rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Procedure | ObjectKind::Function => 0,
        ObjectKind::View => 1,
        _ => 2,
    }
}

/// Structural ordering inside phase 1: types, then tables, then columns
/// (their parent tables come first), then synonyms.
fn structural_rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Type => 0,
        ObjectKind::Table => 1,
        ObjectKind::Column => 2,
        _ => 3,
    }
}

/// Sort key of one record: (phase, category or dependency rank, object).
/// The sort is stable, so ties keep change-id order.
fn order_key(
    record: &ChangeRecord,
    ranks: &HashMap<String, usize>,
) -> (u8, usize, String) {
    match phase_of(record) {
        0 => (0, drop_rank(record.kind) as usize, record.object.clone()),
        1 => (
            1,
            structural_rank(record.kind) as usize,
            record.object.clone(),
        ),
        2 => (
            2,
            ranks
                .get(&record.object.to_lowercase())
                .copied()
                .unwrap_or(usize::MAX),
            record.object.clone(),
        ),
        _ => (3, 0, record.object.clone()),
    }
}

/// Records in render order.
fn order_records(records: &[ChangeRecord]) -> Vec<&ChangeRecord> {
    let ranks = rank_objects(&module_rank_set(records));
    let mut ordered: Vec<&ChangeRecord> = records.iter().collect();
    ordered.sort_by_key(|record| order_key(record, &ranks));
    ordered
}

/// The description set of every module created or altered by the diff
/// (phase 2), used to derive module dependency ranks via
/// [`rank_objects`]. Objects referenced but not changed are not part of
/// the set; they do not need a rank because they are not being rendered.
fn module_rank_set(records: &[ChangeRecord]) -> DescriptionSet {
    let mut set = DescriptionSet::default();
    for record in records {
        if phase_of(record) != 2 {
            continue;
        }
        match (record.kind, record.after.as_ref()) {
            (ObjectKind::View, Some(ObjectDetail::View(v))) => set.views.push(v.clone()),
            (ObjectKind::Procedure, Some(ObjectDetail::Procedure(p))) => {
                set.procedures.push(p.clone());
            }
            (ObjectKind::Function, Some(ObjectDetail::Function(f))) => {
                set.functions.push(f.clone());
            }
            _ => {}
        }
    }
    set
}

// ---------------------------------------------------------------------------
// default up renderers
// ---------------------------------------------------------------------------

/// The default (template-less) up SQL of one change: complete statements,
/// no trailing `GO` (added uniformly by [`terminate`]). An `Err` message
/// becomes the change's failure reason and manual-marker text — never
/// placeholder DDL.
fn default_up(record: &ChangeRecord) -> Result<String, String> {
    match (record.kind, record.action) {
        (ObjectKind::Column, ChangeAction::Alter) => {
            let (before, after) = column_pair(record)?;
            if before.computed.is_some() || after.computed.is_some() {
                return Err(format!(
                    "column {} is computed and cannot be altered in place",
                    record.object
                ));
            }
            if before.identity != after.identity {
                return Err(format!(
                    "identity of column {} changed; IDENTITY cannot be altered in place",
                    record.object
                ));
            }
            Ok(format!(
                "ALTER TABLE {} ALTER COLUMN {} {} {};",
                quote_qn(parent_of(record)),
                quote_part(&after.name),
                after.data_type,
                nullability(after.nullable)
            ))
        }
        (ObjectKind::Column, ChangeAction::Add) => {
            let after = after_column(record)?;
            if let Some(expr) = &after.computed {
                let expr = if expr.starts_with('(') && expr.ends_with(')') {
                    expr.clone()
                } else {
                    format!("({expr})")
                };
                return Ok(format!(
                    "ALTER TABLE {} ADD {} AS {expr};",
                    quote_qn(parent_of(record)),
                    quote_part(&after.name)
                ));
            }
            // A NOT NULL add without a default (or identity) cannot
            // backfill existing rows: manual work, never placeholder DDL.
            if !after.nullable && after.default.is_none() && after.identity.is_none() {
                return Err(format!(
                    "column {} is NOT NULL without a DEFAULT; adding it to an existing \
                     table cannot backfill existing rows",
                    record.object
                ));
            }
            let mut tokens = vec![quote_part(&after.name), after.data_type.clone()];
            if let Some(identity) = &after.identity {
                tokens.push(format!("IDENTITY({},{})", identity.seed, identity.increment));
            }
            tokens.push(nullability(after.nullable).to_string());
            if let Some(default) = &after.default {
                tokens.push(format!("DEFAULT {default}"));
            }
            Ok(format!(
                "ALTER TABLE {} ADD {};",
                quote_qn(parent_of(record)),
                tokens.join(" ")
            ))
        }
        (ObjectKind::Column, ChangeAction::Drop) => Ok(format!(
            "ALTER TABLE {} DROP COLUMN {};",
            quote_qn(parent_of(record)),
            quote_part(record.object.rsplit('.').next().unwrap_or(""))
        )),
        (ObjectKind::Table, ChangeAction::Add) => match record.after.as_ref() {
            Some(ObjectDetail::Table(t)) => Ok(table_ddl(t)),
            _ => Err(missing_detail(record, "after")),
        },
        (ObjectKind::Table, ChangeAction::Drop) => {
            Ok(format!("DROP TABLE {};", quote_qn(&record.object)))
        }
        (ObjectKind::Table, ChangeAction::Alter) => Err(format!(
            "constraint changes on table {} cannot be rendered as complete DDL; \
             author them manually",
            record.object
        )),
        (ObjectKind::Type, ChangeAction::TypeSwap) => Err(format!(
            "table type {} changed while routines depend on it; the swap needs the \
             dependent routine bodies",
            record.object
        )),
        (ObjectKind::Type, ChangeAction::Alter) => {
            let after = after_type(record)?;
            Ok(format!(
                "DROP TYPE {};\n{}",
                quote_qn(&record.object),
                type_create(&after)?
            ))
        }
        (ObjectKind::Type, ChangeAction::Add) => type_create(&after_type(record)?),
        (ObjectKind::Type, ChangeAction::Drop) => {
            Ok(format!("DROP TYPE {};", quote_qn(&record.object)))
        }
        (ObjectKind::View, ChangeAction::Add | ChangeAction::Alter) => {
            module_statement("VIEW", &after_body(record)?)
        }
        (ObjectKind::View, ChangeAction::Drop) => {
            Ok(format!("DROP VIEW {};", quote_qn(&record.object)))
        }
        (ObjectKind::Procedure, ChangeAction::Add | ChangeAction::Alter) => {
            module_statement("PROCEDURE", &after_body(record)?)
        }
        (ObjectKind::Procedure, ChangeAction::Drop) => {
            Ok(format!("DROP PROCEDURE {};", quote_qn(&record.object)))
        }
        (ObjectKind::Function, ChangeAction::Add | ChangeAction::Alter) => {
            module_statement("FUNCTION", &after_body(record)?)
        }
        (ObjectKind::Function, ChangeAction::Drop) => {
            Ok(format!("DROP FUNCTION {};", quote_qn(&record.object)))
        }
        (ObjectKind::Index, ChangeAction::Add) => match record.after.as_ref() {
            Some(ObjectDetail::Index(i)) => Ok(index_ddl(i)),
            _ => Err(missing_detail(record, "after")),
        },
        (ObjectKind::Index, ChangeAction::Drop) => Ok(format!(
            "DROP INDEX {} ON {};",
            quote_part(record.object.rsplit('.').next().unwrap_or("")),
            quote_qn(parent_of(record))
        )),
        (ObjectKind::Index, ChangeAction::Alter) => {
            let after = match record.after.as_ref() {
                Some(ObjectDetail::Index(i)) => i.clone(),
                _ => return Err(missing_detail(record, "after")),
            };
            Ok(format!(
                "DROP INDEX {} ON {};\n{}",
                quote_part(&after.name),
                quote_qn(parent_of(record)),
                index_ddl(&after)
            ))
        }
        (ObjectKind::Synonym, ChangeAction::Add) => Ok(format!(
            "CREATE SYNONYM {} FOR {};",
            quote_qn(&record.object),
            synonym_target(&after_synonym(record)?)
        )),
        (ObjectKind::Synonym, ChangeAction::Alter) => {
            let after = after_synonym(record)?;
            Ok(format!(
                "DROP SYNONYM {};\nCREATE SYNONYM {} FOR {};",
                quote_qn(&record.object),
                quote_qn(&record.object),
                synonym_target(&after)
            ))
        }
        (ObjectKind::Synonym, ChangeAction::Drop) => {
            Ok(format!("DROP SYNONYM {};", quote_qn(&record.object)))
        }
        // Type swaps exist only for the type kind; a swap outside it is a
        // malformed record and fails closed.
        (_, ChangeAction::TypeSwap) => Err(format!(
            "change {} is a type swap outside the type kind; cannot render",
            record.object
        )),
    }
}

// ---------------------------------------------------------------------------
// default down renderers
// ---------------------------------------------------------------------------

/// The default (template-less) inverse of one change, in reverse order
/// relative to the up side. `None` means "no safe inverse": re-adding
/// dropped data (columns, tables), narrowing a widened column, or an
/// inverse that is itself unrenderable. Such a change makes the whole
/// down incomplete.
fn default_down(record: &ChangeRecord) -> Option<String> {
    match (record.kind, record.action) {
        (ObjectKind::Column, ChangeAction::Alter) => {
            let (before, after) = column_pair(record).ok()?;
            if before.computed.is_some() || after.computed.is_some() {
                return None;
            }
            if before.identity != after.identity {
                return None;
            }
            // The down conversion runs after -> before; a narrowing
            // conversion may lose data.
            if is_narrowing(&after.data_type, &before.data_type) {
                return None;
            }
            Some(format!(
                "ALTER TABLE {} ALTER COLUMN {} {} {};",
                quote_qn(parent_of(record)),
                quote_part(&before.name),
                before.data_type,
                nullability(before.nullable)
            ))
        }
        (ObjectKind::Column, ChangeAction::Add) => Some(format!(
            "ALTER TABLE {} DROP COLUMN {};",
            quote_qn(parent_of(record)),
            quote_part(record.object.rsplit('.').next().unwrap_or(""))
        )),
        // Re-adding a dropped column loses its data.
        (ObjectKind::Column, ChangeAction::Drop) => None,
        (ObjectKind::Table, ChangeAction::Add) => {
            Some(format!("DROP TABLE {};", quote_qn(&record.object)))
        }
        // Re-creating a dropped table loses its data.
        (ObjectKind::Table, ChangeAction::Drop) => None,
        // Constraint changes were manual on the way up; they stay manual.
        (ObjectKind::Table, ChangeAction::Alter) => None,
        (ObjectKind::Type, ChangeAction::TypeSwap) => None,
        (ObjectKind::Type, ChangeAction::Alter) => {
            let before = before_type(record).ok()?;
            let create = type_create(&before).ok()?;
            Some(format!("DROP TYPE {};\n{}", quote_qn(&record.object), create))
        }
        (ObjectKind::Type, ChangeAction::Add) => {
            Some(format!("DROP TYPE {};", quote_qn(&record.object)))
        }
        (ObjectKind::Type, ChangeAction::Drop) => {
            type_create(&before_type(record).ok()?).ok()
        }
        (ObjectKind::View, ChangeAction::Add) => {
            Some(format!("DROP VIEW {};", quote_qn(&record.object)))
        }
        (ObjectKind::View, ChangeAction::Alter | ChangeAction::Drop) => {
            module_statement("VIEW", &before_body(record).ok()?).ok()
        }
        (ObjectKind::Procedure, ChangeAction::Add) => {
            Some(format!("DROP PROCEDURE {};", quote_qn(&record.object)))
        }
        (ObjectKind::Procedure, ChangeAction::Alter | ChangeAction::Drop) => {
            module_statement("PROCEDURE", &before_body(record).ok()?).ok()
        }
        (ObjectKind::Function, ChangeAction::Add) => {
            Some(format!("DROP FUNCTION {};", quote_qn(&record.object)))
        }
        (ObjectKind::Function, ChangeAction::Alter | ChangeAction::Drop) => {
            module_statement("FUNCTION", &before_body(record).ok()?).ok()
        }
        (ObjectKind::Index, ChangeAction::Add) => Some(format!(
            "DROP INDEX {} ON {};",
            quote_part(record.object.rsplit('.').next().unwrap_or("")),
            quote_qn(parent_of(record))
        )),
        (ObjectKind::Index, ChangeAction::Drop) => match record.before.as_ref() {
            Some(ObjectDetail::Index(i)) => Some(index_ddl(i)),
            _ => None,
        },
        (ObjectKind::Index, ChangeAction::Alter) => match record.before.as_ref() {
            Some(ObjectDetail::Index(i)) => Some(format!(
                "DROP INDEX {} ON {};\n{}",
                quote_part(&i.name),
                quote_qn(parent_of(record)),
                index_ddl(i)
            )),
            _ => None,
        },
        (ObjectKind::Synonym, ChangeAction::Add) => {
            Some(format!("DROP SYNONYM {};", quote_qn(&record.object)))
        }
        (ObjectKind::Synonym, ChangeAction::Alter) => {
            let target = synonym_target(&before_synonym(record).ok()?);
            Some(format!(
                "DROP SYNONYM {};\nCREATE SYNONYM {} FOR {};",
                quote_qn(&record.object),
                quote_qn(&record.object),
                target
            ))
        }
        (ObjectKind::Synonym, ChangeAction::Drop) => {
            let target = synonym_target(&before_synonym(record).ok()?);
            Some(format!(
                "CREATE SYNONYM {} FOR {};",
                quote_qn(&record.object),
                target
            ))
        }
        (_, ChangeAction::TypeSwap) => None,
    }
}

// ---------------------------------------------------------------------------
// statement builders
// ---------------------------------------------------------------------------

/// Rewrite a module body into a single `CREATE OR ALTER` statement
/// (CRLF-normalized, trailing `GO` separators stripped). A body that does
/// not start with `CREATE [OR ALTER] <kind>`, or that carries an interior
/// `GO` batch separator, cannot be one statement alone in its batch.
fn module_statement(kind_word: &str, body: &str) -> Result<String, String> {
    let mut text = body.replace("\r\n", "\n");

    // Bodies are stored verbatim and may carry trailing GO separators.
    while let Some(last) = text.lines().last() {
        if is_go_line(last) {
            let cut = text.len() - last.len();
            text.truncate(cut);
            let trimmed = text.trim_end().to_string();
            text = trimmed;
        } else {
            break;
        }
    }

    // An interior GO would split the statement across batches.
    if text.lines().any(is_go_line) {
        return Err(format!(
            "module body contains a GO batch separator and cannot be a single \
             statement"
        ));
    }

    let trimmed = text.trim_start();
    let mut rest = trimmed;
    let create = take_word(rest)
        .ok_or_else(|| format!("module body does not start with CREATE {kind_word}"))?;
    if !create.0.eq_ignore_ascii_case("create") {
        return Err(format!("module body does not start with CREATE {kind_word}"));
    }
    rest = create.1.trim_start();
    // Tolerate bodies that already say CREATE OR ALTER.
    if let Some((word, remainder)) = take_word(rest)
        && word.eq_ignore_ascii_case("or")
        && let Some((word2, remainder2)) = take_word(remainder.trim_start())
        && word2.eq_ignore_ascii_case("alter")
    {
        rest = remainder2.trim_start();
    }
    let Some((kind, _)) = take_word(rest) else {
        return Err(format!("module body does not start with CREATE {kind_word}"));
    };
    if !kind.eq_ignore_ascii_case(kind_word) {
        return Err(format!("module body does not start with CREATE {kind_word}"));
    }

    Ok(format!("CREATE OR ALTER {rest}"))
}

/// First whitespace-delimited word of `text` plus the remainder
/// (`None` for an empty/whitespace-only text).
fn take_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((&text[..end], &text[end..]))
}

/// True when `line` is a standalone `GO` separator (case-insensitive,
/// optional trailing `--` comment), matching [`split_go_batches`].
fn is_go_line(line: &str) -> bool {
    let trimmed = line.trim();
    let rest = match trimmed.strip_prefix("go").or_else(|| trimmed.strip_prefix("GO")) {
        Some(rest) => rest,
        None => return false,
    };
    rest.is_empty() || rest.starts_with(" --") || rest.starts_with("\t--")
}

/// `CREATE TYPE` DDL for one type definition (migration up/down form,
/// without the restore runner's idempotency guards — a migration runs
/// exactly once per version).
fn type_create(ty: &TypeDescription) -> Result<String, String> {
    match ty {
        TypeDescription::Alias(alias) => Ok(format!(
            "CREATE TYPE {} FROM {} {};",
            quote_qn(&format!("{}.{}", alias.schema, alias.name)),
            alias.base_type,
            nullability(alias.nullable)
        )),
        TypeDescription::Table(table) => Ok(format!(
            "CREATE TYPE {} AS TABLE (\n{}\n);",
            quote_qn(&format!("{}.{}", table.schema, table.name)),
            column_lines(&table.columns)
        )),
    }
}

/// True when converting a value of type `from` to type `to` may lose
/// data: different base types, size/precision/scale shrinking, or a
/// sized/unsized mix of the same base (conservative).
fn is_narrowing(from: &str, to: &str) -> bool {
    let parse = |text: &str| -> (String, Option<(u64, Option<u64>)>) {
        let text = text.trim();
        match text.find('(') {
            None => (text.to_ascii_lowercase(), None),
            Some(open) => {
                let base = text[..open].trim().to_ascii_lowercase();
                let inner = text[open + 1..].trim().trim_end_matches(')');
                let numbers: Vec<&str> = inner.split(',').map(str::trim).collect();
                let precision = numbers.first().and_then(|n| n.parse().ok());
                let scale = numbers.get(1).and_then(|n| n.parse().ok());
                (base, precision.map(|p| (p, scale)))
            }
        }
    };
    let (from_base, from_size) = parse(from);
    let (to_base, to_size) = parse(to);
    if from_base != to_base {
        return true;
    }
    match (from_size, to_size) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some((from_p, from_s)), Some((to_p, to_s))) => {
            from_p > to_p || matches!((from_s, to_s), (Some(a), Some(b)) if a > b)
        }
    }
}

// ---------------------------------------------------------------------------
// detail accessors
// ---------------------------------------------------------------------------

/// Owning table of a column/index record.
fn parent_of(record: &ChangeRecord) -> &str {
    record.parent.as_deref().unwrap_or(&record.object)
}

fn missing_detail(record: &ChangeRecord, side: &str) -> String {
    format!(
        "change {} ({}) is missing its {side} object detail",
        record.id, record.object
    )
}

fn column_pair(
    record: &ChangeRecord,
) -> Result<(crate::description::Column, crate::description::Column), String> {
    match (record.before.as_ref(), record.after.as_ref()) {
        (Some(ObjectDetail::Column(b)), Some(ObjectDetail::Column(a))) => {
            Ok((b.clone(), a.clone()))
        }
        _ => Err(missing_detail(record, "before/after")),
    }
}

fn after_column(record: &ChangeRecord) -> Result<crate::description::Column, String> {
    match record.after.as_ref() {
        Some(ObjectDetail::Column(c)) => Ok(c.clone()),
        _ => Err(missing_detail(record, "after")),
    }
}

fn after_type(record: &ChangeRecord) -> Result<TypeDescription, String> {
    match record.after.as_ref() {
        Some(ObjectDetail::Type(t)) => Ok(t.clone()),
        _ => Err(missing_detail(record, "after")),
    }
}

fn before_type(record: &ChangeRecord) -> Result<TypeDescription, String> {
    match record.before.as_ref() {
        Some(ObjectDetail::Type(t)) => Ok(t.clone()),
        _ => Err(missing_detail(record, "before")),
    }
}

fn after_body(record: &ChangeRecord) -> Result<String, String> {
    let detail = record
        .after
        .as_ref()
        .ok_or_else(|| missing_detail(record, "after"))?;
    let body = match detail {
        ObjectDetail::View(v) => &v.body,
        ObjectDetail::Procedure(p) => &p.body,
        ObjectDetail::Function(f) => &f.body,
        _ => return Err(missing_detail(record, "after")),
    };
    Ok(body.clone())
}

fn before_body(record: &ChangeRecord) -> Result<String, String> {
    let detail = record
        .before
        .as_ref()
        .ok_or_else(|| missing_detail(record, "before"))?;
    let body = match detail {
        ObjectDetail::View(v) => &v.body,
        ObjectDetail::Procedure(p) => &p.body,
        ObjectDetail::Function(f) => &f.body,
        _ => return Err(missing_detail(record, "before")),
    };
    Ok(body.clone())
}

fn after_synonym(
    record: &ChangeRecord,
) -> Result<crate::description::SynonymDescription, String> {
    match record.after.as_ref() {
        Some(ObjectDetail::Synonym(s)) => Ok(s.clone()),
        _ => Err(missing_detail(record, "after")),
    }
}

fn before_synonym(
    record: &ChangeRecord,
) -> Result<crate::description::SynonymDescription, String> {
    match record.before.as_ref() {
        Some(ObjectDetail::Synonym(s)) => Ok(s.clone()),
        _ => Err(missing_detail(record, "before")),
    }
}

/// `[target_schema].[target_name]` of a synonym.
fn synonym_target(synonym: &crate::description::SynonymDescription) -> String {
    quote_qn(&format!("{}.{}", synonym.target_schema, synonym.target_name))
}
