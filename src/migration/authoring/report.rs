//! The Markdown schema-diff report: context header (labels, time,
//! selector, coverage note), summary counts by kind/action, missing
//! prerequisites, then one section per change id with before/after field
//! tables and fenced `diff` hunks for routines.
//!
//! The report retains the original evidence verbatim — including `GO`
//! lines, `-- migrate:*` markers and SQLCMD tokens found in snapshot
//! bodies — because it is a review document, never executed.

use std::collections::BTreeMap;

use crate::diff::{ChangeAction, HunkLine, ObjectDetail};

use super::{ScopedDiff, detail_fields};

/// Authoring context stamped into both review artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportContext {
    /// `YYYYMMDD_HHMMSS` stamp; also part of the artifact names.
    pub version: String,
    /// Lowercase `[a-z0-9_]` token; also part of the artifact names.
    pub slug: String,
    /// Configured author identity.
    pub author: String,
    /// Human label of the source snapshot.
    pub source_label: String,
    /// Human label of the target snapshot.
    pub target_label: String,
    /// Generation timestamp (passed in so output is deterministic for
    /// identical inputs).
    pub generated_at: String,
}

/// Lowercase action label used in headings and summary rows.
fn action_label(action: ChangeAction) -> &'static str {
    match action {
        ChangeAction::Add => "add",
        ChangeAction::Drop => "drop",
        ChangeAction::Alter => "alter",
        ChangeAction::TypeSwap => "typeswap",
    }
}

/// Comma-joined patterns, or `fallback` when the list is empty.
fn selector_text(patterns: &[String], fallback: &str) -> String {
    if patterns.is_empty() {
        fallback.to_string()
    } else {
        patterns.join(", ")
    }
}

/// Render the deterministic Markdown report of `diff` under `ctx`.
pub fn render_report(diff: &ScopedDiff, ctx: &ReportContext) -> String {
    let mut out = String::new();

    // Context header.
    out.push_str(&format!("# Schema diff: {}_{}\n\n", ctx.version, ctx.slug));
    out.push_str(&format!("- version: {}\n", ctx.version));
    out.push_str(&format!("- slug: {}\n", ctx.slug));
    out.push_str(&format!("- author: {}\n", ctx.author));
    out.push_str(&format!("- source: {}\n", ctx.source_label));
    out.push_str(&format!("- target: {}\n", ctx.target_label));
    out.push_str(&format!("- generated: {}\n", ctx.generated_at));
    out.push_str(&format!(
        "- selector include: {}\n",
        selector_text(&diff.selector_include, "(all)")
    ));
    out.push_str(&format!(
        "- selector exclude: {}\n",
        selector_text(&diff.selector_exclude, "(none)")
    ));
    out.push_str(&format!("- coverage: {}\n\n", diff.coverage_note));

    // Summary counts by kind and action.
    out.push_str("## Summary\n\n");
    if diff.records.is_empty() {
        out.push_str("_No schema changes._\n\n");
    } else {
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for record in &diff.records {
            *counts
                .entry((record.kind.as_str(), action_label(record.action)))
                .or_insert(0) += 1;
        }
        out.push_str("| kind | action | count |\n| ---- | ------ | ----- |\n");
        for ((kind, action), count) in &counts {
            out.push_str(&format!("| {kind} | {action} | {count} |\n"));
        }
        out.push('\n');
    }

    // Missing prerequisites of the target-side selection.
    out.push_str("## Missing prerequisites\n\n");
    if diff.missing_prerequisites.is_empty() {
        out.push_str("_None._\n\n");
    } else {
        for missing in &diff.missing_prerequisites {
            out.push_str(&format!(
                "- `{}` requires `{}`\n",
                missing.object, missing.requires
            ));
        }
        out.push('\n');
    }

    // One section per change id.
    for record in &diff.records {
        out.push_str(&format!(
            "## {} - {} {} {}\n\n",
            record.id,
            action_label(record.action),
            record.kind.as_str(),
            record.object
        ));
        if !record.type_swap_dependents.is_empty() {
            out.push_str(&format!(
                "- dependents: {}\n\n",
                record.type_swap_dependents.join(", ")
            ));
        }
        push_field_table(&mut out, "source", record.before.as_ref());
        push_field_table(&mut out, "target", record.after.as_ref());
        if !record.hunks.is_empty() {
            out.push_str("### diff\n\n```diff\n");
            for hunk in &record.hunks {
                out.push_str(&format!(
                    "@@ -{} +{} @@\n",
                    hunk.before_start, hunk.after_start
                ));
                for line in &hunk.lines {
                    match line {
                        HunkLine::Context(text) => out.push_str(&format!(" {text}\n")),
                        HunkLine::Removed(text) => out.push_str(&format!("-{text}\n")),
                        HunkLine::Added(text) => out.push_str(&format!("+{text}\n")),
                    }
                }
            }
            out.push_str("```\n\n");
        }
    }
    out
}

/// One `### <label>` field table for a side of the change.
fn push_field_table(out: &mut String, label: &str, detail: Option<&ObjectDetail>) {
    if let Some(detail) = detail {
        out.push_str(&format!(
            "### {label}\n\n| field | value |\n| ----- | ----- |\n"
        ));
        for (field, value) in detail_fields(detail) {
            out.push_str(&format!("| {field} | {value} |\n"));
        }
        out.push('\n');
    }
}
