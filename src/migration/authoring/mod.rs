//! Scoped migration authoring: turn two description snapshots into a
//! scoped change list and write the two review artifacts (a Markdown
//! schema-diff report and an annotation-only SQL draft) before any SQL is
//! rendered.
//!
//! Coverage rules (fail closed, never a regex containment proof):
//! * both sides scoped: the recorded selectors must be identical;
//! * one side scoped, one side full: the full side is narrowed by the
//!   scoped side's recorded selector, and the requested selector must
//!   equal that recorded selector or be "all";
//! * both sides without a coverage record (full or legacy snapshots):
//!   accepted, marked operator-supplied.
//!
//! A scoped snapshot therefore never reports out-of-scope objects as
//! drops, and every piece of snapshot-derived text placed into the draft
//! passes through [`comment_line`] so procedure bodies cannot inject `GO`
//! batches, `-- migrate:*` section markers or SQLCMD tokens. The report
//! retains the original evidence verbatim; only the draft is neutralized.

pub mod draft;
pub mod log;
pub mod render;
pub mod report;
pub mod templates;

pub use draft::{DraftBlock, DraftSkeleton, assemble_draft, comment_line, draft_skeleton};
pub use log::{GenerationRecord, generation_dir, read_generation_log, write_generation_record};
pub use render::{RenderFailure, RenderOutcome, render_changes, validate_assembled};
pub use report::{ReportContext, render_report};
pub use templates::{QuotedNames, TemplateContext, operation_key, render_operation_template};

use std::path::{Path, PathBuf};

use crate::description::{SchemaCoverage, TypeDescription};
use crate::diff::{
    ChangeRecord, ObjectDetail, check_description_versions, diff_sets_detailed,
    load_description_side,
};
use crate::error::ToolError;
use crate::object_selector::{MissingPrerequisite, ObjectSelector, select_description_set};

/// The scoped change list between two description snapshots, plus the
/// selection and coverage context it was computed under.
#[derive(Debug, Clone)]
pub struct ScopedDiff {
    /// Typed, deterministic change records (sorted, ids `0001`…).
    pub records: Vec<ChangeRecord>,
    /// Effective include patterns applied to both sides.
    pub selector_include: Vec<String>,
    /// Effective exclude patterns applied to both sides.
    pub selector_exclude: Vec<String>,
    /// `"verified"` (both sides carry matching coverage records) or
    /// `"operator-supplied (legacy snapshot)"`.
    pub coverage_note: String,
    /// Prerequisites of selected target-side objects that the selection
    /// does not cover.
    pub missing_prerequisites: Vec<MissingPrerequisite>,
}

impl ScopedDiff {
    /// Load both snapshot directories (strict input: an unreadable object
    /// file is an error naming the file, never a drop), apply the spec's
    /// coverage rules, select both sides at owning-object level and diff
    /// them.
    pub fn load(
        before_dir: &Path,
        after_dir: &Path,
        selector: &ObjectSelector,
    ) -> Result<Self, ToolError> {
        check_description_versions(before_dir, after_dir)?;
        let before = load_description_side(before_dir, true)?;
        let after = load_description_side(after_dir, true)?;
        let before_coverage = before.meta.as_ref().and_then(|m| m.coverage.clone());
        let after_coverage = after.meta.as_ref().and_then(|m| m.coverage.clone());

        // Decide the effective selector and the coverage note. "Full" and
        // "legacy" snapshots are indistinguishable on disk (P2A writes a
        // coverage record only for explicit selections), so any side
        // without a record is operator-supplied.
        let (effective, coverage_note) = match (&before_coverage, &after_coverage) {
            (Some(before_record), Some(after_record)) => {
                if !same_selection(before_record, after_record) {
                    return Err(ToolError::Validation(format!(
                        "scoped snapshots record different coverages: \
                         source include [{}] exclude [{}], \
                         target include [{}] exclude [{}]",
                        before_record.include.join(", "),
                        before_record.exclude.join(", "),
                        after_record.include.join(", "),
                        after_record.exclude.join(", ")
                    )));
                }
                // Both sides are identically scoped; the requested selector
                // (any subset) is safe to apply without containment proofs.
                (selector.clone(), "verified")
            }
            (Some(record), None) | (None, Some(record)) => {
                // The full side is narrowed by the scoped side's record;
                // the requested selector must equal that record or be all.
                if !selector.is_all() && !selector_matches_record(selector, record) {
                    let (include, exclude) = selector.patterns();
                    return Err(ToolError::Validation(format!(
                        "a full snapshot can only be compared with the selector recorded \
                         by the scoped side: requested include [{}] exclude [{}], \
                         recorded include [{}] exclude [{}]",
                        include.join(", "),
                        exclude.join(", "),
                        record.include.join(", "),
                        record.exclude.join(", ")
                    )));
                }
                (
                    ObjectSelector::new(&record.include, &record.exclude)?,
                    "operator-supplied (legacy snapshot)",
                )
            }
            (None, None) => (selector.clone(), "operator-supplied (legacy snapshot)"),
        };

        let before_selected = select_description_set(&before, &effective);
        let after_selected = select_description_set(&after, &effective);
        let (include, exclude) = effective.patterns();

        Ok(ScopedDiff {
            records: diff_sets_detailed(&before_selected.set, &after_selected.set),
            selector_include: include.to_vec(),
            selector_exclude: exclude.to_vec(),
            coverage_note: coverage_note.to_string(),
            // The target state defines what the migrated schema needs;
            // before-side prerequisites of dropped objects are irrelevant.
            missing_prerequisites: after_selected.missing_prerequisites,
        })
    }
}

/// Patterns trimmed, emptied of blanks, sorted and deduplicated: two lists
/// describe the same selection exactly when these are equal. No regex
/// containment is ever attempted.
fn normalized_patterns(patterns: &[String]) -> Vec<String> {
    let mut out: Vec<String> = patterns
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// True when two coverage records describe the same selection.
fn same_selection(a: &SchemaCoverage, b: &SchemaCoverage) -> bool {
    normalized_patterns(&a.include) == normalized_patterns(&b.include)
        && normalized_patterns(&a.exclude) == normalized_patterns(&b.exclude)
}

/// True when the requested selector equals the recorded selector (as a
/// set of patterns; an "all" selector is handled by the caller).
fn selector_matches_record(selector: &ObjectSelector, record: &SchemaCoverage) -> bool {
    let (include, exclude) = selector.patterns();
    normalized_patterns(include) == normalized_patterns(&record.include)
        && normalized_patterns(exclude) == normalized_patterns(&record.exclude)
}

// ---------------------------------------------------------------------------
// shared field rendering (report tables and draft annotation blocks)
// ---------------------------------------------------------------------------

/// A TOML-style double-quoted scalar with `\` and `"` escaped.
pub(crate) fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `field = value` pairs describing one side of an object, in a fixed
/// order per kind. Values are pre-formatted (quoted strings, bare
/// booleans/counts); shared by the report's field tables and the draft's
/// `[source]`/`[target]` annotation blocks.
pub(crate) fn detail_fields(detail: &ObjectDetail) -> Vec<(String, String)> {
    match detail {
        ObjectDetail::Column(c) => {
            let mut fields = vec![
                ("name".to_string(), quoted(&c.name)),
                ("data_type".to_string(), quoted(&c.data_type)),
                ("nullable".to_string(), c.nullable.to_string()),
            ];
            if let Some(default) = &c.default {
                fields.push(("default".to_string(), quoted(default)));
            }
            if let Some(identity) = &c.identity {
                fields.push((
                    "identity".to_string(),
                    quoted(&format!("{},{}", identity.seed, identity.increment)),
                ));
            }
            if let Some(computed) = &c.computed {
                fields.push(("computed".to_string(), quoted(computed)));
            }
            if let Some(check) = &c.check {
                fields.push(("check".to_string(), quoted(check)));
            }
            if let Some(clustered) = c.is_clustered {
                fields.push(("clustered".to_string(), clustered.to_string()));
            }
            fields
        }
        ObjectDetail::Table(t) => vec![
            (
                "name".to_string(),
                quoted(&format!("{}.{}", t.schema, t.name)),
            ),
            ("columns".to_string(), t.columns.len().to_string()),
            ("constraints".to_string(), t.constraints.len().to_string()),
        ],
        ObjectDetail::Constraints(constraints) => constraints
            .iter()
            .map(|c| {
                let label = if c.name.is_empty() {
                    "(auto-named)".to_string()
                } else {
                    c.name.clone()
                };
                let columns = if c.columns.is_empty() {
                    c.expression.clone().unwrap_or_default()
                } else {
                    c.columns.join(", ")
                };
                (
                    "constraint".to_string(),
                    quoted(&format!("{} {} ({})", c.constraint_type, label, columns)),
                )
            })
            .collect(),
        ObjectDetail::View(v) => vec![
            (
                "name".to_string(),
                quoted(&format!("{}.{}", v.schema, v.name)),
            ),
            ("body_lines".to_string(), v.body.lines().count().to_string()),
        ],
        ObjectDetail::Procedure(p) => vec![
            (
                "name".to_string(),
                quoted(&format!("{}.{}", p.schema, p.name)),
            ),
            ("body_lines".to_string(), p.body.lines().count().to_string()),
        ],
        ObjectDetail::Function(f) => {
            let mut fields = vec![(
                "name".to_string(),
                quoted(&format!("{}.{}", f.schema, f.name)),
            )];
            if let Some(return_type) = &f.return_type {
                fields.push(("return_type".to_string(), quoted(return_type)));
            }
            fields.push(("body_lines".to_string(), f.body.lines().count().to_string()));
            fields
        }
        ObjectDetail::Index(i) => {
            let mut fields = vec![
                (
                    "name".to_string(),
                    quoted(&format!("{}.{}.{}", i.schema, i.table, i.name)),
                ),
                (
                    "table".to_string(),
                    quoted(&format!("{}.{}", i.schema, i.table)),
                ),
                ("unique".to_string(), i.unique.to_string()),
                ("clustered".to_string(), i.clustered.to_string()),
                (
                    "columns".to_string(),
                    quoted(
                        &i.columns
                            .iter()
                            .map(|c| format!("{} {}", c.name, c.direction))
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                ),
            ];
            if !i.include.is_empty() {
                fields.push(("include".to_string(), quoted(&i.include.join(", "))));
            }
            if let Some(filter) = &i.filter {
                fields.push(("filter".to_string(), quoted(filter)));
            }
            fields
        }
        ObjectDetail::Type(TypeDescription::Alias(a)) => vec![
            (
                "name".to_string(),
                quoted(&format!("{}.{}", a.schema, a.name)),
            ),
            ("base_type".to_string(), quoted(&a.base_type)),
            ("nullable".to_string(), a.nullable.to_string()),
        ],
        ObjectDetail::Type(TypeDescription::Table(t)) => vec![
            (
                "name".to_string(),
                quoted(&format!("{}.{}", t.schema, t.name)),
            ),
            ("columns".to_string(), t.columns.len().to_string()),
        ],
        ObjectDetail::Synonym(s) => vec![
            (
                "name".to_string(),
                quoted(&format!("{}.{}", s.schema, s.name)),
            ),
            (
                "target".to_string(),
                quoted(&format!("{}.{}", s.target_schema, s.target_name)),
            ),
        ],
    }
}

// ---------------------------------------------------------------------------
// artifact writer
// ---------------------------------------------------------------------------

/// Paths of the two written review artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPaths {
    /// `_diff/<version>_<slug>.schema-diff.md`
    pub report: PathBuf,
    /// `_drafts/<version>_<slug>.draft.sql`
    pub draft: PathBuf,
}

/// Write the report and the draft under `<project>/_diff/` and
/// `<project>/_drafts/`, each atomically (`.tmp` file + rename). Refuses
/// to overwrite an existing artifact; the version must be a
/// `YYYYMMDD_HHMMSS` stamp and the slug a lowercase `[a-z0-9_]` token so
/// artifact names can never escape their directory.
pub fn write_report_and_draft(
    project: &Path,
    ctx: &ReportContext,
    report: &str,
    draft: &str,
) -> Result<ArtifactPaths, ToolError> {
    validate_artifact_name(&ctx.version, &ctx.slug)?;
    let report_path = project
        .join("_diff")
        .join(format!("{}_{}.schema-diff.md", ctx.version, ctx.slug));
    let draft_path = project
        .join("_drafts")
        .join(format!("{}_{}.draft.sql", ctx.version, ctx.slug));
    write_atomic(&report_path, report)?;
    write_atomic(&draft_path, draft)?;
    Ok(ArtifactPaths {
        report: report_path,
        draft: draft_path,
    })
}

/// Artifact names reuse the migration version/slug rules.
fn validate_artifact_name(version: &str, slug: &str) -> Result<(), ToolError> {
    let bytes = version.as_bytes();
    let valid_version = bytes.len() == 15
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'_'
        && bytes[9..].iter().all(u8::is_ascii_digit);
    if !valid_version {
        return Err(ToolError::Validation(format!(
            "artifact version must be YYYYMMDD_HHMMSS: {version}"
        )));
    }
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ToolError::Validation(format!(
            "artifact slug must be lowercase [a-z0-9_]: {slug}"
        )));
    }
    Ok(())
}

/// Write the report alone under `<project>/_diff/` (the no-changes
/// path, which never produces a draft). Same naming and atomic-write
/// rules as [`write_report_and_draft`].
pub fn write_report(
    project: &Path,
    ctx: &ReportContext,
    report: &str,
) -> Result<PathBuf, ToolError> {
    validate_artifact_name(&ctx.version, &ctx.slug)?;
    let report_path = project
        .join("_diff")
        .join(format!("{}_{}.schema-diff.md", ctx.version, ctx.slug));
    write_atomic(&report_path, report)?;
    Ok(report_path)
}

/// Rewrite an existing draft file in place (same-directory `.tmp` file
/// + rename over it) with the SQL-carrying draft text. Used when the
/// annotation-only draft written first is refined with rendered SQL
/// and manual markers instead of being published.
pub fn rewrite_draft(path: &Path, text: &str) -> Result<(), ToolError> {
    if !path.exists() {
        return Err(ToolError::Validation(format!(
            "draft to rewrite does not exist: {}",
            path.display()
        )));
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ToolError::Io(e))
        }
    }
}

/// Write `text` to `path` via a same-directory `.tmp` file and a rename.
/// Refuses an existing target; removes the `.tmp` file if the rename
/// fails.
fn write_atomic(path: &Path, text: &str) -> Result<(), ToolError> {
    if path.exists() {
        return Err(ToolError::Validation(format!(
            "artifact already exists: {}",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ToolError::Io(e))
        }
    }
}
