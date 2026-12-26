//! Migration use cases: `migrate init/new/up/rollback/status/load/history`,
//! `datasync` and the explicit legacy CSV conversion.
//!
//! The CLI and (in a later plan) the TUI both call these functions; the
//! interface layer adds no business logic on top of the `migration`
//! module. Output contract: normal output goes to stdout, warnings and
//! failure run ids go to stderr, and every failure is a [`ToolError`] so
//! the caller exits non-zero.
//!
//! Live commands (`up`, `rollback/down`, `status`, `load`, `history`,
//! `snapshot`) resolve their database through `[database.target]` when
//! it is configured (that named variable only — no fallback) and
//! through the legacy `DATABASE_CONNECTION` otherwise; credentials are
//! never printed, and every message names only the redacted
//! `host,port/database` label. `status` deliberately works without a
//! configured database (the tracker is then treated as empty), so a
//! fresh project can be inspected before any connection exists.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;

use crate::backup::extract_descriptions_selected;
use crate::data::legacy_csv::convert_legacy_csv;
use crate::data::manifest::TableSnapshot;
use crate::data::plan::{TablePolicy, plan_data_change_with_progress};
use crate::data::snapshot::validate_snapshot;
use crate::data::stream_plan::write_bundle_streaming;
use crate::db::{
    ConnectionRole, DatabaseProvider, DbSession, DbValue, SqlServerProvider, SqlServerSession,
    provider_for_role,
};
use crate::description::{
    DescriptionSet, Engine, MetaDescription, SchemaCoverage, TableDescription, write_description,
};
use crate::error::ToolError;
use crate::migration::authoring::{
    GenerationRecord, ReportContext, ScopedDiff, assemble_draft, draft_skeleton, render_changes,
    render_report, rewrite_draft, validate_assembled, write_generation_record, write_report,
    write_report_and_draft,
};
use crate::migration::config::OnGenerationError;
use crate::migration::diagnostics::DIAGNOSTICS_DIR;
use crate::migration::file::{MANUAL_MARKER, parse_migration_filename, write_schema_migration};
use crate::migration::history::{HistoryEvent, append_history};
use crate::migration::plan::{
    PlanBlock, PlanDirection, VersionPlan, VersionTarget, plan_to_version,
};
use crate::migration::repository::{
    AppliedMigration, HistoryRow, MigrationState, compute_status, discover_migrations,
    legacy_up_checksum, read_applied, read_history,
};
use crate::migration::rollback::{apply_down_in_project, apply_down_in_project_expected};
use crate::migration::runner::{
    ExpectedNext, apply_schema_down_in_project, apply_schema_down_in_project_expected,
    apply_schema_up_in_project, apply_schema_up_in_project_expected, apply_up_in_project,
    apply_up_in_project_expected, new_run_id, utc_now_text, utc_version_from_unix, utc_version_now,
};
use crate::migration::tracker::{ensure_tracking_schema, record_applied};
use crate::migration::{
    MigrationBundle, MigrationConfig, MigrationKind, MigrationMeta, RollbackKind,
    read_migration_config, write_bundle,
};
use crate::object_selector::ObjectSelector;
use crate::sql::split_go_batches;
use crate::table_filter::TableFilter;
use crate::usecases::live::connection_configured;

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// Arguments of [`run_init`], as parsed from the `migrate init` command.
#[derive(Debug, Clone)]
pub struct InitArgs {
    /// Project directory to initialize.
    pub project: PathBuf,
    /// Overwrite an existing `migrate.toml`.
    pub force: bool,
}

/// Template `migrate.toml`: SQL Server 2017 (compatibility level 140)
/// only; `default_author` is left empty on purpose so `migrate new`
/// fails with a clear message until it is set (or `--author` is passed).
const INIT_CONFIG_TEMPLATE: &str = r#"# tsql-util migration project configuration.
# Target: SQL Server 2017 (compatibility level 140) only.
# Author stamped into new migrations when --author is not given;
# left empty on purpose so `migrate new` fails with a clear message
# until it is set (or --author is passed).
default_author = ""

[engine]
kind = "sqlserver"
dialect = "tsql"
compatibility_level = 140

# Optional project-level soft-delete defaults; per-table values win.
# [soft_delete_defaults]
# deleted_value = "D"
# actor = "migrate"
# audit_clock = "server_utc"

# One entry per table that may appear in a data sync.
# [[data_tables]]
# table = "dbo.Gizmo"
# key_columns = ["GizmoId"]

# Object scope for snapshot capture: case-insensitive globs or `re:`
# regexes; an empty include selects everything, excludes always win.
# [objects]
# include = ["dbo.*"]
# exclude = ["dbo.Audit*"]

# Snapshot pair for `migrate new`: source = before, target = after.
# [snapshots]
# source = "_snap/before"
# target = "_snap/after"

# Database profiles: NAMES of environment variables holding the
# connection strings; the values are never stored in the project.
# [database.source]
# connection_env = "MIGRATE_SOURCE_CONNECTION"
# [database.target]
# connection_env = "MIGRATE_TARGET_CONNECTION"

# Generation policy: "error" (the default) fails the run when a change
# cannot be rendered; "warn" publishes a draft with manual markers.
# [generation]
# on_generation_error = "error"

# Per-operation templates; the binding applies to both directions.
# [generation.templates.alter_column]
# sql = "templates/alter_column.sql.j2"
# message = "templates/alter_column.md.j2"
"#;

/// README scaffolded by [`run_init`]: static project documentation of
/// the migration workflow and every `migrate.toml` setting. Never
/// regenerated — an existing `README.md` is kept, even with `--force`.
pub const README_TEMPLATE: &str = include_str!("../migration/readme_template.md");

/// Initialize a migration project: `migrate.toml`, `migrations/`, a
/// `.gitignore` covering `_diagnostics/` (local failure traces, T3-P7A)
/// and `.env` (connection settings), and a `README.md` explaining the
/// workflow. `--force` overwrites an existing `migrate.toml` but NEVER
/// an existing `README.md`: project documentation is preserved once
/// written.
pub fn run_init(args: InitArgs) -> Result<(), ToolError> {
    let project = &args.project;
    fs::create_dir_all(project)?;
    let config_path = project.join("migrate.toml");
    if config_path.exists() && !args.force {
        return Err(ToolError::Validation(format!(
            "{} already exists; use --force to overwrite",
            config_path.display()
        )));
    }
    fs::write(&config_path, INIT_CONFIG_TEMPLATE)?;
    let readme_path = project.join("README.md");
    if !readme_path.exists() {
        fs::write(&readme_path, README_TEMPLATE)?;
    }
    fs::create_dir_all(project.join("migrations"))?;
    ensure_gitignore(project)?;
    println!("initialized migration project in {}", project.display());
    Ok(())
}

/// Create or extend the project `.gitignore` so `_diagnostics/` and
/// `.env` are never committed; existing lines are kept untouched.
fn ensure_gitignore(project: &Path) -> Result<(), ToolError> {
    let path = project.join(".gitignore");
    let mut text = fs::read_to_string(&path).unwrap_or_default();
    for line in ["_diagnostics/", ".env"] {
        if !text.lines().any(|existing| existing.trim() == line) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
            text.push('\n');
        }
    }
    fs::write(&path, &text)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared project loading
// ---------------------------------------------------------------------------

/// Read and validate the project's `migrate.toml`, then discover every
/// migration file (fully parsed and validated) under its `migrations_dir`.
fn load_project(project: &Path) -> Result<(MigrationConfig, Vec<MigrationBundle>), ToolError> {
    if !project.join("migrate.toml").exists() {
        return Err(ToolError::Validation(format!(
            "no migrate.toml in {}; run `migrate init` first",
            project.display()
        )));
    }
    let cfg = crate::migration::read_migration_config(project)?;
    let files = discover_migrations(&project.join(&cfg.migrations_dir))?;
    Ok((cfg, files))
}

/// Version stamp of a bundle's file name (`YYYYMMDD_HHMMSS`).
fn file_version(bundle: &MigrationBundle) -> String {
    bundle
        .sql_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_migration_filename)
        .map(|(version, _)| version)
        .unwrap_or_default()
}

/// `dbo.Gizmo 2` -> `dbo_gizmo_2` (the reference slugify contract; the
/// slug must remain a safe lowercase file-name token).
fn slugify(name: &str) -> Result<String, ToolError> {
    let lowered = name.to_ascii_lowercase();
    let mut slug = String::new();
    let mut underscore = false;
    for byte in lowered.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            slug.push(byte as char);
            underscore = false;
        } else if !underscore && !slug.is_empty() {
            slug.push('_');
            underscore = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        return Err(ToolError::Validation(format!(
            "migration name {name:?} has no usable slug characters"
        )));
    }
    Ok(slug)
}

// ---------------------------------------------------------------------------
// new
// ---------------------------------------------------------------------------

/// Arguments of [`run_new`], as parsed from the `migrate new` command.
#[derive(Debug, Clone)]
pub struct NewArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Migration name (slugified into the file name).
    pub name: String,
    /// Source (before) description dir; requires `from_target`.
    pub from_source: Option<PathBuf>,
    /// Target (after) description dir; requires `from_source`.
    pub from_target: Option<PathBuf>,
    /// Author identity; defaults to the project's `default_author`.
    pub author: Option<String>,
    /// Write today's blank scaffold; refuses a snapshot pair and never
    /// runs the authoring pipeline.
    pub blank: bool,
}

/// Typed result of [`run_new`] so the CLI and TUI can present each
/// outcome differently (paths, pending manual work, or a plain
/// scaffold) without re-deriving it from stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewOutcome {
    /// Complete up SQL published as `migrations/<version>_<slug>.sql`;
    /// the draft was removed after publication.
    Published {
        /// The published migration file.
        sql: PathBuf,
        /// `_diff/<version>_<slug>.schema-diff.md`.
        report: PathBuf,
        /// `_generation/<run-id>.json`.
        record: PathBuf,
    },
    /// Incomplete up under the `warn` policy: the draft was rewritten
    /// with rendered SQL and manual markers; nothing was published.
    Draft {
        /// `_drafts/<version>_<slug>.draft.sql`.
        draft: PathBuf,
        /// `_diff/<version>_<slug>.schema-diff.md`.
        report: PathBuf,
        /// `_generation/<run-id>.json`.
        record: PathBuf,
        /// Number of unresolved manual steps.
        failures: usize,
    },
    /// The snapshots are identical: report and record written, no
    /// version published.
    NoChanges {
        /// `_diff/<version>_<slug>.schema-diff.md`.
        report: PathBuf,
        /// `_generation/<run-id>.json`.
        record: PathBuf,
    },
    /// No snapshot pair (or `--blank`): today's empty scaffold.
    Blank {
        /// The scaffolded migration file.
        sql: PathBuf,
    },
}

/// One authoring attempt's immutable context, stamped into the
/// generation record at the end.
struct NewAttempt {
    run_id: String,
    started_at: String,
    started: Instant,
    version: String,
    slug: String,
    mode: &'static str,
    source: String,
    target: String,
}

/// Write the generation record of a finished attempt.
fn finish_record(
    project: &Path,
    at: &NewAttempt,
    outcome: &str,
    artifacts: &[PathBuf],
    changes: usize,
    failures: usize,
    diagnostics: Vec<String>,
) -> Result<PathBuf, ToolError> {
    let rec = GenerationRecord {
        run_id: at.run_id.clone(),
        started_at: at.started_at.clone(),
        finished_at: utc_now_text(),
        duration_ms: at.started.elapsed().as_millis() as u64,
        version: at.version.clone(),
        slug: at.slug.clone(),
        mode: at.mode.to_string(),
        outcome: outcome.to_string(),
        source: at.source.clone(),
        target: at.target.clone(),
        artifacts: artifacts
            .iter()
            .map(|path| project_relative(project, path))
            .collect(),
        changes,
        failures,
        diagnostics,
    };
    write_generation_record(project, &rec)
}

/// Redacted label of a snapshot path: project-relative when the path is
/// inside the project, else the path as given. Never a credential.
fn project_relative(project: &Path, path: &Path) -> String {
    match path.strip_prefix(project) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// Split an assembled authoring text into its (up, down) section
/// bodies, dropping the header. Callers validate the marker structure
/// (exactly one of each, up first) before splitting.
fn split_assembled_sections(text: &str) -> (String, String) {
    let mut up = String::new();
    let mut down = String::new();
    let mut state = 0u8;
    for line in text.lines() {
        if line.trim().eq_ignore_ascii_case("-- migrate:up") {
            state = 1;
            continue;
        }
        if line.trim().eq_ignore_ascii_case("-- migrate:down") {
            state = 2;
            continue;
        }
        match state {
            1 => {
                up.push_str(line);
                up.push('\n');
            }
            2 => {
                down.push_str(line);
                down.push('\n');
            }
            _ => {}
        }
    }
    (up.trim().to_string(), down.trim().to_string())
}

/// Insert one extra line at the end of the up section (right before
/// the `-- migrate:down` marker) of an assembled authoring text.
fn insert_before_down_marker(text: &str, line: &str) -> String {
    let mut out = String::with_capacity(text.len() + line.len() + 2);
    let mut inserted = false;
    for current in text.lines() {
        if !inserted && current.trim().eq_ignore_ascii_case("-- migrate:down") {
            out.push_str(line);
            out.push('\n');
            inserted = true;
        }
        out.push_str(current);
        out.push('\n');
    }
    out
}

/// Author a new schema migration through the T7 authoring pipeline.
///
/// Input resolution: `--from-source`/`--from-target` (both or neither)
/// win over the `[snapshots]` pair in `migrate.toml` (which must be
/// complete when used); `--blank` refuses the flag pair and forces
/// today's empty scaffold. With a pair, the flow is fully offline:
/// validate inputs → scoped diff under `[objects]` → write the report
/// and the annotation-only draft → render → assemble → validate →
/// publish a runnable migration only when the up section is complete
/// (then remove the draft) → write the generation record. A database is
/// never connected to.
///
/// Outcomes: [`NewOutcome::Published`] (complete up; the down section
/// carries the real inverse only when fully reversible, else a
/// commented inverse plus one manual marker so the bundle reads as
/// irreversible), [`NewOutcome::Draft`] (incomplete up under the `warn`
/// policy: the draft is rewritten with rendered SQL and manual markers,
/// warnings on stderr), [`NewOutcome::NoChanges`] (identical
/// snapshots: report + record only) and [`NewOutcome::Blank`]. Under
/// the `error` policy an incomplete up records `failed` and returns an
/// `Err` whose message lists the report and draft paths.
pub fn run_new(args: NewArgs) -> Result<NewOutcome, ToolError> {
    let (cfg, _files) = load_project(&args.project)?;
    let author = match args.author.as_deref().map(str::trim) {
        Some(author) if !author.is_empty() => author.to_string(),
        _ => {
            let default = cfg.default_author.trim();
            if default.is_empty() {
                return Err(ToolError::Validation(
                    "no author: pass --author or set default_author in migrate.toml".into(),
                ));
            }
            default.to_string()
        }
    };
    let slug = slugify(&args.name)?;
    let version = utc_version_now();

    // Input validation: the flag pair must be complete, --blank refuses
    // it, and a config pair must be complete when it is the fallback.
    let flag_pair = match (&args.from_source, &args.from_target) {
        (Some(source), Some(target)) => Some((source.clone(), target.clone())),
        (None, None) => None,
        _ => {
            return Err(ToolError::Validation(
                "--from-source and --from-target must be given together".into(),
            ));
        }
    };
    if args.blank && flag_pair.is_some() {
        return Err(ToolError::Validation(
            "--blank cannot be combined with --from-source/--from-target".into(),
        ));
    }
    let pair = match flag_pair {
        Some(pair) => Some(pair),
        None => match (&cfg.snapshots.source, &cfg.snapshots.target) {
            (Some(source), Some(target)) => Some((source.clone(), target.clone())),
            (None, None) => None,
            _ => {
                return Err(ToolError::Validation(
                    "[snapshots] in migrate.toml must set both source and target".into(),
                ));
            }
        },
    };

    // No pair at all (or --blank): today's blank scaffold, published
    // straight away; the authoring pipeline and the generation log are
    // not involved.
    let Some((source_dir, target_dir)) = pair.filter(|_| !args.blank) else {
        let root = args.project.join(&cfg.migrations_dir);
        let sql = write_schema_migration(&root, &version, &slug, &author, "", "")?;
        return Ok(NewOutcome::Blank { sql });
    };

    // Missing snapshot directories are input errors; a database is
    // never connected to on this path.
    for (label, dir) in [("source", &source_dir), ("target", &target_dir)] {
        if !dir.is_dir() {
            return Err(ToolError::Validation(format!(
                "{label} snapshot directory does not exist: {}",
                dir.display()
            )));
        }
    }

    let selector = cfg.objects.selector()?;
    let diff = ScopedDiff::load(&source_dir, &target_dir, &selector)?;

    let attempt = NewAttempt {
        run_id: new_run_id(),
        started_at: utc_now_text(),
        started: Instant::now(),
        version: version.clone(),
        slug: slug.clone(),
        mode: if cfg.generation.on_generation_error == OnGenerationError::Warn {
            "warn"
        } else {
            "error"
        },
        source: project_relative(&args.project, &source_dir),
        target: project_relative(&args.project, &target_dir),
    };
    let ctx = ReportContext {
        version,
        slug,
        author,
        source_label: attempt.source.clone(),
        target_label: attempt.target.clone(),
        generated_at: attempt.started_at.clone(),
    };
    let mut diagnostics: Vec<String> = diff
        .missing_prerequisites
        .iter()
        .map(|missing| {
            format!(
                "missing prerequisite: {} requires {}",
                missing.object, missing.requires
            )
        })
        .collect();

    // No changes: report + record, nothing published, no draft.
    if diff.records.is_empty() {
        let report = write_report(&args.project, &ctx, &render_report(&diff, &ctx))?;
        let record = finish_record(
            &args.project,
            &attempt,
            "no_changes",
            &[report.clone()],
            0,
            0,
            diagnostics,
        )?;
        return Ok(NewOutcome::NoChanges { report, record });
    }

    // Review artifacts first: the report and the annotation-only draft
    // exist before any SQL is rendered, so a failure still leaves the
    // reviewable evidence on disk.
    let report_text = render_report(&diff, &ctx);
    let skeleton = draft_skeleton(&diff);
    let annotation_only = assemble_draft(&ctx, &skeleton, &BTreeMap::new(), &BTreeMap::new());
    let artifacts = write_report_and_draft(&args.project, &ctx, &report_text, &annotation_only)?;

    // Render under the configured policy and templates.
    let render = render_changes(&diff, &cfg.generation, &args.project);
    let failures = render.failures.len();
    for failure in &render.failures {
        diagnostics.push(format!("{}: {}", failure.change_id, failure.message));
    }
    for message in &render.messages {
        diagnostics.push(message.clone());
    }

    if render.up_complete {
        // Complete up: assemble with the rendered SQL, validate, publish
        // atomically, remove the draft, record the outcome.
        let empty = BTreeMap::new();
        let down_map = if render.down_complete {
            &render.down
        } else {
            &empty
        };
        let mut assembled = assemble_draft(&ctx, &skeleton, &render.up, down_map);
        if !render.down_complete {
            // Commented inverse plus one manual marker: the bundle reads
            // the down as unfinished work, i.e. irreversible.
            assembled.push_str(&format!(
                "{MANUAL_MARKER} down the automatic inverse is incomplete; author it by hand\n"
            ));
        }
        validate_assembled(&assembled, true)?;
        let (up_sql, down_sql) = split_assembled_sections(&assembled);
        let root = args.project.join(&cfg.migrations_dir);
        let sql = write_schema_migration(
            &root,
            &attempt.version,
            &attempt.slug,
            &ctx.author,
            &up_sql,
            &down_sql,
        )?;
        fs::remove_file(&artifacts.draft)?;
        let record = finish_record(
            &args.project,
            &attempt,
            "published",
            &[sql.clone(), artifacts.report.clone()],
            diff.records.len(),
            failures,
            diagnostics,
        )?;
        return Ok(NewOutcome::Published {
            sql,
            report: artifacts.report,
            record,
        });
    }

    // Incomplete up: rewrite the draft with the rendered SQL, the
    // manual markers of the failed changes and — under the error
    // policy — the list of change ids skipped after the first failure.
    let mut draft_text = assemble_draft(&ctx, &skeleton, &render.up, &BTreeMap::new());
    if !render.skipped.is_empty() {
        draft_text = insert_before_down_marker(
            &draft_text,
            &format!(
                "-- skipped after the first failure (policy error): {}",
                render.skipped.join(", ")
            ),
        );
    }
    rewrite_draft(&artifacts.draft, &draft_text)?;

    if cfg.generation.on_generation_error == OnGenerationError::Warn {
        for failure in &render.failures {
            eprintln!(
                "warning: change {} could not be rendered: {}",
                failure.change_id, failure.message
            );
        }
        let record = finish_record(
            &args.project,
            &attempt,
            "draft",
            &[artifacts.draft.clone(), artifacts.report.clone()],
            diff.records.len(),
            failures,
            diagnostics,
        )?;
        return Ok(NewOutcome::Draft {
            draft: artifacts.draft,
            report: artifacts.report,
            record,
            failures,
        });
    }

    // Error policy: record the failed attempt, then refuse with the
    // review artifacts named so the operator can finish them by hand.
    finish_record(
        &args.project,
        &attempt,
        "failed",
        &[artifacts.draft.clone(), artifacts.report.clone()],
        diff.records.len(),
        failures,
        diagnostics,
    )?;
    let failed_ids = render
        .failures
        .iter()
        .map(|failure| failure.change_id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(ToolError::Validation(format!(
        "migration generation failed with {failures} unresolved manual step(s) ({failed_ids}); \
         report: {}; draft: {}",
        artifacts.report.display(),
        artifacts.draft.display(),
    )))
}

// ---------------------------------------------------------------------------
// snapshot capture
// ---------------------------------------------------------------------------

/// One of the project's two configured snapshot slots. The same word
/// names a database profile (`--from`) and a snapshot destination
/// (`--as`); the two roles are independent, so capturing the target
/// database into the before-state slot is as valid as the conventional
/// pairing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SnapshotSlot {
    /// The before-state slot (`[snapshots].source`).
    Source,
    /// The after-state slot (`[snapshots].target`).
    Target,
}

impl SnapshotSlot {
    /// Section key in `migrate.toml` (`[snapshots].<key>` /
    /// `[database.<key>]`).
    fn key(self) -> &'static str {
        match self {
            SnapshotSlot::Source => "source",
            SnapshotSlot::Target => "target",
        }
    }
}

/// Arguments of [`run_snapshot`], as parsed from the `migrate snapshot`
/// command.
#[derive(Debug, Clone)]
pub struct SnapshotArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Database profile to capture from (`[database.<from>]`).
    pub from: SnapshotSlot,
    /// Snapshot slot to write into (`[snapshots].<into>`).
    pub into: SnapshotSlot,
}

/// Capture the `from` database profile's selected schema into the `into`
/// snapshot slot — schema only (no data, no manifest): the description
/// tree every authoring command consumes.
///
/// The profile (`[database.<from>]`) and the destination
/// (`[snapshots].<into>`) must both be configured — an error names the
/// missing section — and a non-empty destination is refused so an
/// existing state is never silently replaced. The `[objects]` selection
/// is applied through the one scoped extractor
/// (`extract_descriptions_selected`, P3A view fields included); an
/// explicit selection records `[coverage]`, and prerequisites outside
/// the selection are reported, never auto-added. The preview line names
/// the redacted label, never a credential.
pub async fn run_snapshot(args: SnapshotArgs) -> Result<PathBuf, ToolError> {
    let cfg = read_migration_config(&args.project)?;
    let role = match args.from {
        SnapshotSlot::Source => ConnectionRole::Source,
        SnapshotSlot::Target => ConnectionRole::Target,
    };
    let provider = provider_for_role(&cfg, role)?;
    let dest = snapshot_destination(&cfg, args.into)?;
    refuse_non_empty_destination(&dest)?;
    let selector = cfg.objects.selector()?;
    let state = if args.into == SnapshotSlot::Source {
        "before"
    } else {
        "after"
    };
    println!(
        "capturing {} (database.{}) into snapshot {} ({}) as the {} state",
        provider.label(),
        args.from.key(),
        args.into.key(),
        dest.display(),
        state
    );
    let mut session = provider.connect().await?;
    capture_snapshot_with_session(&mut session, &selector, &dest).await?;
    Ok(dest)
}

/// The capture body of [`run_snapshot`] against an existing session (the
/// test seam; the command itself connects through the profile
/// provider). Extracts the selected set, refuses an explicit selection
/// that matches nothing (an empty snapshot would poison every later
/// diff), warns about prerequisites outside the selection, records
/// `[coverage]` for an explicit selection, and writes the description
/// tree — creating `dest` only after every check passes.
pub async fn capture_snapshot_with_session(
    session: &mut impl DbSession,
    selector: &ObjectSelector,
    dest: &Path,
) -> Result<PathBuf, ToolError> {
    let (mut set, missing_prerequisites) = extract_descriptions_selected(session, selector).await?;
    refuse_empty_selection(selector, &set)?;
    for missing in &missing_prerequisites {
        eprintln!(
            "warning: {} requires {} (outside the selection)",
            missing.object, missing.requires
        );
    }
    let (include, exclude) = selector.patterns();
    if !(include.is_empty() && exclude.is_empty()) {
        let meta = set.meta.get_or_insert_with(MetaDescription::default);
        meta.coverage = Some(SchemaCoverage {
            include: include.to_vec(),
            exclude: exclude.to_vec(),
        });
    }
    fs::create_dir_all(dest)?;
    write_description(dest, &set)?;
    Ok(dest.to_path_buf())
}

/// The configured destination of one snapshot slot; an unconfigured
/// slot is an error naming the section.
fn snapshot_destination(cfg: &MigrationConfig, into: SnapshotSlot) -> Result<PathBuf, ToolError> {
    let slot = match into {
        SnapshotSlot::Source => &cfg.snapshots.source,
        SnapshotSlot::Target => &cfg.snapshots.target,
    };
    slot.clone().ok_or_else(|| {
        ToolError::Validation(format!(
            "[snapshots].{} is not configured in migrate.toml; add it to capture into the \
             {} snapshot",
            into.key(),
            into.key()
        ))
    })
}

/// Refuse a destination that already holds anything: a snapshot slot is
/// an operator-owned state, never silently replaced.
fn refuse_non_empty_destination(dest: &Path) -> Result<(), ToolError> {
    let non_empty = dest
        .is_dir()
        .then(|| fs::read_dir(dest).map(|mut entries| entries.next().is_some()))
        .unwrap_or(Ok(false))
        .unwrap_or(false);
    if non_empty {
        return Err(ToolError::Validation(format!(
            "snapshot destination {} is not empty; move it aside first",
            dest.display()
        )));
    }
    Ok(())
}

/// An explicit `[objects]` selection that matches no object publishes
/// nothing: the refusal precedes any directory creation.
fn refuse_empty_selection(
    selector: &ObjectSelector,
    set: &DescriptionSet,
) -> Result<(), ToolError> {
    let (include, exclude) = selector.patterns();
    let explicit = !(include.is_empty() && exclude.is_empty());
    let empty = set.tables.is_empty()
        && set.views.is_empty()
        && set.procedures.is_empty()
        && set.functions.is_empty()
        && set.indexes.is_empty()
        && set.types.is_empty()
        && set.synonyms.is_empty();
    if explicit && empty {
        return Err(ToolError::Validation(
            "no object matches the [objects] selection; refusing to publish an empty \
             snapshot"
                .into(),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// project target session
// ---------------------------------------------------------------------------

/// The database a project command connects to: `[database.target]` when
/// configured (its named variable only), otherwise the legacy
/// `DATABASE_CONNECTION` resolution.
#[derive(Debug)]
enum ProjectTarget {
    /// `[database.target]` configured: that env var only, no fallback.
    Profile(SqlServerProvider),
    /// Not configured: the legacy `DATABASE_CONNECTION` resolution.
    LegacyEnv(SqlServerProvider),
}

/// Resolve the project's target database without connecting. A
/// configured profile reads its named variable ONLY — a missing, empty
/// or unparsable value is an error naming the variable, never its value,
/// and never a fallback to `DATABASE_CONNECTION`. An unconfigured project
/// keeps the legacy resolution (same `.env` handling and error contract
/// as the backup commands).
fn resolve_project_target(cfg: &MigrationConfig) -> Result<ProjectTarget, ToolError> {
    match cfg.databases.target.as_deref() {
        Some(var) => Ok(ProjectTarget::Profile(SqlServerProvider::from_env_var(
            var,
        )?)),
        None => Ok(ProjectTarget::LegacyEnv(
            SqlServerProvider::from_default_env(None)?,
        )),
    }
}

impl ProjectTarget {
    /// The redacted `host,port/database` label; never a credential.
    fn label(&self) -> &str {
        match self {
            ProjectTarget::Profile(provider) | ProjectTarget::LegacyEnv(provider) => {
                provider.label()
            }
        }
    }

    /// Open one session with the resolved settings.
    async fn connect(&self) -> Result<SqlServerSession, ToolError> {
        match self {
            ProjectTarget::Profile(provider) | ProjectTarget::LegacyEnv(provider) => {
                provider.connect().await
            }
        }
    }
}

/// The session every project command runs against, plus the redacted
/// label for its messages. `[database.target]` configured → that env var
/// only (missing/empty/unparsable → error naming the variable, no
/// fallback); not configured → the existing `DATABASE_CONNECTION`
/// resolution. No error text can carry a credential.
pub(crate) async fn project_target_session(
    project: &Path,
    cfg: &MigrationConfig,
) -> Result<(SqlServerSession, String), ToolError> {
    // Resolution is config/env only today; the project stays in the
    // signature so per-project overrides can slot in without churn.
    let _ = project;
    let target = resolve_project_target(cfg)?;
    let label = target.label().to_string();
    let session = target.connect().await?;
    Ok((session, label))
}

// ---------------------------------------------------------------------------
// up
// ---------------------------------------------------------------------------

/// Arguments of [`run_up`], as parsed from the `migrate up` command.
#[derive(Debug, Clone)]
pub struct UpArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Keep applying after a failed migration; the exit code still
    /// reports the failures at the end.
    pub continue_on_error: bool,
}

/// Apply every pending migration in version order, each inside its own
/// transaction with its own tracker and history rows. Sidecar-free files
/// run through the schema runner, data bundles through the data runner.
///
/// On failure the run id and failing phase are printed; the detailed
/// error lives in the local `_diagnostics/<run-id>.json` file only.
pub async fn run_up(args: UpArgs) -> Result<(), ToolError> {
    let project = &args.project;
    let (cfg, files) = load_project(project)?;
    let target = resolve_project_target(&cfg)?;
    println!("target database: {}", target.label());
    let mut session = target.connect().await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let applied = read_applied(&mut session, &cfg).await?;
    let statuses = compute_status(&files, &applied);

    let mut failures = 0usize;
    let mut applied_any = false;
    for status in &statuses {
        if status.state != MigrationState::Pending {
            continue;
        }
        let Some(bundle) = files.iter().find(|b| file_version(b) == status.version) else {
            continue;
        };
        let result = if bundle.sidecars.is_empty() {
            apply_schema_up_in_project(project, &mut session, bundle, &cfg).await
        } else {
            apply_up_in_project(project, &mut session, bundle, &cfg).await
        };
        match result {
            Ok(report) => {
                applied_any = true;
                println!(
                    "applied {} (run {}, inserted {}, updated {}, soft-deleted {})",
                    report.version,
                    report.run_id,
                    report.counts.inserted,
                    report.counts.updated,
                    report.counts.soft_deleted
                );
            }
            Err(failure) => {
                failures += 1;
                // The console line carries only the run id, phase and
                // category; row values and detailed errors never reach it.
                eprintln!(
                    "migration {} failed at phase {} ({}); diagnostic: {}_diagnostics/{}.json",
                    failure.report.version,
                    failure.report.phase,
                    failure.report.error_category.as_deref().unwrap_or("error"),
                    if project == Path::new(".") {
                        String::new()
                    } else {
                        format!("{}{}", project.display(), std::path::MAIN_SEPARATOR)
                    },
                    failure.report.run_id
                );
                if !args.continue_on_error {
                    return Err(ToolError::Db(format!(
                        "migration {} failed at phase {}; see _diagnostics/{}.json",
                        failure.report.version, failure.report.phase, failure.report.run_id
                    )));
                }
            }
        }
    }

    if !applied_any && failures == 0 {
        println!("nothing to apply");
    }
    if failures > 0 {
        return Err(ToolError::Db(format!("{failures} migration(s) failed")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// rollback / down
// ---------------------------------------------------------------------------

/// Arguments of [`run_down`], as parsed from the `migrate rollback`
/// command (aliased `down`).
#[derive(Debug, Clone)]
pub struct DownArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Number of migrations to roll back (newest first).
    pub steps: u32,
}

/// Roll back the last `steps` applied migrations, newest first. An
/// applied version without a file on disk is refused: its down is not
/// provable. A schema file without a down section is refused by the
/// runner for the same reason.
pub async fn run_down(args: DownArgs) -> Result<(), ToolError> {
    if args.steps == 0 {
        return Err(ToolError::Validation("--steps must be at least 1".into()));
    }
    let (cfg, files) = load_project(&args.project)?;
    let target = resolve_project_target(&cfg)?;
    println!("target database: {}", target.label());
    let mut session = target.connect().await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let applied = read_applied(&mut session, &cfg).await?;

    let mut rolled = 0usize;
    for row in applied.iter().rev().take(args.steps as usize) {
        let Some(bundle) = files.iter().find(|b| file_version(b) == row.version) else {
            return Err(ToolError::Validation(format!(
                "applied migration {} ({}) has no file on disk; cannot roll back",
                row.version, row.name
            )));
        };
        let result = if bundle.sidecars.is_empty() {
            apply_schema_down_in_project(&args.project, &mut session, bundle, &cfg).await
        } else {
            apply_down_in_project(&args.project, &mut session, bundle, &cfg).await
        };
        match result {
            Ok(report) => {
                rolled += 1;
                println!(
                    "rolled back {} (run {}, updated {}, soft-deleted {})",
                    report.version,
                    report.run_id,
                    report.counts.updated,
                    report.counts.soft_deleted
                );
            }
            Err(failure) => {
                return Err(ToolError::Db(format!(
                    "rolling back {} failed at phase {}; see _diagnostics/{}.json",
                    failure.report.version, failure.report.phase, failure.report.run_id
                )));
            }
        }
    }
    if rolled == 0 {
        println!("nothing to roll back");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// preview / run-to-version (T7-P3C)
// ---------------------------------------------------------------------------

/// Live-tracker state as observed by a read-only preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackerState {
    /// The tracker table exists and was read.
    Known,
    /// Reachable target with no tracker table yet: nothing is applied,
    /// so every discovered file is pending.
    FreshTarget,
    /// The target was unreachable or refused the tracker read; the
    /// message never carries credentials. Unknown is never treated as
    /// empty, so no plan is built for this state.
    Unavailable(String),
}

/// Read-only preview of one target-version run, safe to show without a
/// confirmation step: it never creates the tracker or history tables
/// and never runs SQL beyond two read-only tracker queries.
#[derive(Debug, Clone)]
pub struct VersionPreview {
    /// Project directory the plan was built from.
    pub project: PathBuf,
    /// Display label of the target (`through V` / `revert-to V` /
    /// `baseline`).
    pub target_label: String,
    /// The planned steps, or every reason the target is unsafe. An
    /// `Err` carrying NO blocks means no plan was built at all
    /// (tracker [`TrackerState::Unavailable`]); [`run_to_version`]
    /// refuses any preview without an `Ok` plan.
    pub plan: Result<VersionPlan, Vec<PlanBlock>>,
    /// Live-tracker state the plan was built on.
    pub tracker_state: TrackerState,
}

/// Outcome of a confirmed range run: what committed, what failed (with
/// the failing phase and run id) and what was never attempted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeReport {
    /// Versions this run committed, in execution order.
    pub committed: Vec<String>,
    /// The failing step `(version, phase, run_id)`. An empty run id
    /// marks a step stopped at its preflight before any attempt was
    /// made (the tracker or the step's file changed mid-run); a
    /// non-empty run id correlates with the `_diagnostics/<run-id>.json`
    /// trace and the concise `failed` history row.
    pub failed: Option<(String, String, String)>,
    /// Planned versions never attempted, in execution order.
    pub remaining: Vec<String>,
}

/// Display label of a target.
fn target_label(target: &VersionTarget) -> String {
    match target {
        VersionTarget::Through(version) => format!("through {version}"),
        VersionTarget::RevertTo(version) => format!("revert-to {version}"),
        VersionTarget::Baseline => "baseline".to_string(),
    }
}

/// Read the live tracker WITHOUT creating anything (the preview
/// contract): a reachable target with no tracker table is a fresh
/// target, and a target that cannot be reached or refuses the read is
/// reported unavailable — never treated as an empty tracker.
async fn read_tracker_readonly(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
) -> (TrackerState, Vec<AppliedMigration>) {
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    let probe = match session
        .query(
            "SELECT OBJECT_ID(@P1) AS tracker_id",
            &[DbValue::Text(tracking)],
        )
        .await
    {
        Ok(rows) => rows,
        Err(source) => return (TrackerState::Unavailable(source.to_string()), Vec::new()),
    };
    let exists = probe
        .first()
        .and_then(|row| row.get("tracker_id"))
        .is_some_and(|value| !matches!(value, DbValue::Null));
    if !exists {
        return (TrackerState::FreshTarget, Vec::new());
    }
    match read_applied(session, cfg).await {
        Ok(applied) => (TrackerState::Known, applied),
        Err(source) => (TrackerState::Unavailable(source.to_string()), Vec::new()),
    }
}

/// Preview what `target` would run, read-only: the tracker is probed
/// and read, the plan is built from the live files, and nothing is
/// created or written. The caller (CLI/TUI) shows the plan for review;
/// [`run_to_version`] later refuses to act on a stale one.
///
/// Session resolution is the project target (`[database.target]` when
/// configured, otherwise the legacy `DATABASE_CONNECTION` path); a
/// target that cannot be reached — or a configured profile whose
/// variable is missing — still yields a preview carrying
/// [`TrackerState::Unavailable`] so the state is displayable.
pub async fn preview_to_version(
    project: &Path,
    target: VersionTarget,
) -> Result<VersionPreview, ToolError> {
    let (cfg, files) = load_project(project)?;
    let preview = match resolve_project_target(&cfg) {
        Ok(resolved) => match resolved.connect().await {
            Ok(mut session) => {
                preview_with_session(&mut session, project, &cfg, &files, &target).await
            }
            Err(source) => unavailable_preview(project, &target, source.to_string()),
        },
        Err(source) => unavailable_preview(project, &target, source.to_string()),
    };
    Ok(preview)
}

/// [`preview_to_version`] against an existing session (test seam; the
/// TUI passes its own session the same way).
pub async fn preview_to_version_with_session(
    session: &mut impl DbSession,
    project: &Path,
    target: VersionTarget,
) -> Result<VersionPreview, ToolError> {
    let (cfg, files) = load_project(project)?;
    Ok(preview_with_session(session, project, &cfg, &files, &target).await)
}

/// Build the preview from an open session: probe the tracker read-only,
/// then plan from the live files (an unreadable tracker builds no
/// plan).
async fn preview_with_session(
    session: &mut impl DbSession,
    project: &Path,
    cfg: &MigrationConfig,
    files: &[MigrationBundle],
    target: &VersionTarget,
) -> VersionPreview {
    let (tracker_state, applied) = read_tracker_readonly(session, cfg).await;
    // Unknown tracker state is never treated as empty: no plan is
    // built, and run_to_version refuses a preview without one.
    let plan = if matches!(tracker_state, TrackerState::Unavailable(_)) {
        Err(Vec::new())
    } else {
        plan_to_version(files, &applied, target)
    };
    VersionPreview {
        project: project.to_path_buf(),
        target_label: target_label(target),
        plan,
        tracker_state,
    }
}

/// A preview for a target whose tracker could not be read.
fn unavailable_preview(project: &Path, target: &VersionTarget, reason: String) -> VersionPreview {
    VersionPreview {
        project: project.to_path_buf(),
        target_label: target_label(target),
        plan: Err(Vec::new()),
        tracker_state: TrackerState::Unavailable(reason),
    }
}

/// Execute a confirmed version plan one migration at a time (the
/// project-target session wrapper used by the interface layer); see
/// [`run_to_version_with_session`] for the exact contract.
pub async fn run_to_version(preview: &VersionPreview) -> Result<RangeReport, ToolError> {
    let cfg = read_migration_config(&preview.project)?;
    let (mut session, _) = project_target_session(&preview.project, &cfg).await?;
    run_to_version_with_session(&mut session, preview).await
}

/// Execute a confirmed version plan one migration at a time, stopping
/// — never re-planning — when the target changes under the run:
///
/// * refuses unless the preview plan is `Ok`;
/// * re-reads the files and the tracker and refuses with no writes
///   when the recomputed plan no longer equals the confirmed one
///   (versions, order, checksums and the applied state it was built
///   on);
/// * before every step, re-reads the tracker (must equal the plan's
///   `applied_before` plus/minus the steps this run committed) and
///   re-checks the step's file checksum;
/// * runs each step through the existing per-migration runners (own
///   transaction, diagnostics and history) with the in-lock
///   `expected_next` guard: `up` refuses when a newer version is
///   already applied, `down` unless the step is the newest applied
///   version.
///
/// On any failure the committed prefix is reported together with the
/// failing step and the steps never attempted.
pub async fn run_to_version_with_session(
    session: &mut impl DbSession,
    preview: &VersionPreview,
) -> Result<RangeReport, ToolError> {
    let plan = match &preview.plan {
        Ok(plan) => plan,
        Err(_) => {
            return Err(ToolError::Validation(format!(
                "preview of {} has no confirmed plan to run; \
                 preview again and resolve its blocks first",
                preview.target_label
            )));
        }
    };
    let project = &preview.project;
    let (cfg, files) = load_project(project)?;

    // Re-read the files and the tracker, then require the recomputed
    // plan to be the confirmed one exactly. Nothing is written before
    // this comparison passes.
    let (tracker_state, applied) = read_tracker_readonly(session, &cfg).await;
    if let TrackerState::Unavailable(reason) = &tracker_state {
        return Err(ToolError::Validation(format!(
            "target changed since preview: the tracker is no longer readable: {reason}"
        )));
    }
    let recomputed = plan_to_version(&files, &applied, &plan.target).map_err(|blocks| {
        ToolError::Validation(format!(
            "target changed since preview: {} no longer resolves to a safe plan \
             ({} block(s))",
            preview.target_label,
            blocks.len()
        ))
    })?;
    if recomputed != *plan {
        return Err(ToolError::Validation(format!(
            "target changed since preview: the confirmed plan for {} no longer \
             matches the live files and tracker",
            preview.target_label
        )));
    }

    // The comparison passed, so the run may write: the tracking tables
    // must exist (a fresh target gets them here, exactly like a first
    // `migrate up`).
    ensure_tracking_schema(session, &cfg).await?;
    run_plan_steps(session, project, &cfg, &recomputed).await
}

/// One step at a time over a confirmed plan, with the per-step
/// re-checks that stop the run — never re-plan it — when the target
/// changes. Every step runs through the existing per-migration
/// runners, so transactions, diagnostics and history stay exactly as
/// they are for the bulk commands.
async fn run_plan_steps(
    session: &mut impl DbSession,
    project: &Path,
    cfg: &MigrationConfig,
    plan: &VersionPlan,
) -> Result<RangeReport, ToolError> {
    let mut report = RangeReport {
        committed: Vec::new(),
        failed: None,
        remaining: Vec::new(),
    };
    for (index, step) in plan.steps.iter().enumerate() {
        // 1. Live tracker must still equal the plan's starting state
        //    plus (up) / minus (down) the steps this run committed.
        let live = read_applied(session, cfg).await?;
        let mut expected = plan.applied_before.clone();
        match plan.direction {
            PlanDirection::Up => {
                for version in &report.committed {
                    if !expected.contains(version) {
                        expected.push(version.clone());
                    }
                }
            }
            PlanDirection::Down => {
                expected.retain(|version| !report.committed.contains(version));
            }
        }
        expected.sort();
        expected.dedup();
        let mut live_versions: Vec<String> = live.iter().map(|row| row.version.clone()).collect();
        live_versions.sort();
        live_versions.dedup();
        if live_versions != expected {
            // Another actor moved the tracker: stop before this step,
            // report the committed prefix, never re-plan.
            report.failed =
                Some((step.version.clone(), "preflight".to_string(), String::new()));
            report.remaining = plan.steps[index..]
                .iter()
                .map(|s| s.version.clone())
                .collect();
            return Ok(report);
        }

        // 2. The step's file must still carry the planned checksum.
        let files_now = discover_migrations(&project.join(&cfg.migrations_dir))?;
        let Some(bundle) = files_now
            .iter()
            .find(|bundle| file_version(bundle) == step.version)
            .filter(|bundle| bundle.checksum == step.checksum)
        else {
            report.failed =
                Some((step.version.clone(), "preflight".to_string(), String::new()));
            report.remaining = plan.steps[index..]
                .iter()
                .map(|s| s.version.clone())
                .collect();
            return Ok(report);
        };

        // 3. Run the step through the existing per-migration runner
        //    (own transaction, diagnostics and history) with the
        //    in-lock expected-next guard.
        let expected_next = ExpectedNext {
            direction: plan.direction,
            version: step.version.clone(),
        };
        let attempt = match (plan.direction, bundle.sidecars.is_empty()) {
            (PlanDirection::Up, true) => {
                apply_schema_up_in_project_expected(
                    project,
                    session,
                    bundle,
                    cfg,
                    &expected_next,
                )
                .await
            }
            (PlanDirection::Up, false) => {
                apply_up_in_project_expected(project, session, bundle, cfg, &expected_next).await
            }
            (PlanDirection::Down, true) => {
                apply_schema_down_in_project_expected(
                    project,
                    session,
                    bundle,
                    cfg,
                    &expected_next,
                )
                .await
            }
            (PlanDirection::Down, false) => {
                apply_down_in_project_expected(project, session, bundle, cfg, &expected_next).await
            }
        };
        match attempt {
            Ok(_) => report.committed.push(step.version.clone()),
            Err(failure) => {
                report.failed = Some((
                    failure.report.version.clone(),
                    failure.report.phase.clone(),
                    failure.report.run_id.clone(),
                ));
                report.remaining = plan.steps[index + 1..]
                    .iter()
                    .map(|s| s.version.clone())
                    .collect();
                return Ok(report);
            }
        }
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// Arguments of [`run_status`], as parsed from the `migrate status`
/// command.
#[derive(Debug, Clone)]
pub struct StatusArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Exit non-zero when anything is pending, drifted or missing.
    pub exit_code: bool,
    /// Print nothing; only the exit code reflects the state.
    pub quiet: bool,
}

/// List applied/pending/drifted/missing migrations against the live
/// tracker.
///
/// Works without a configured database (the smoke-test contract): with
/// no `DATABASE_CONNECTION` the tracker is treated as empty and every
/// discovered file is listed as pending, with a warning on stderr.
pub async fn run_status(args: StatusArgs) -> Result<(), ToolError> {
    let (cfg, files) = load_project(&args.project)?;
    let applied = if cfg.databases.target.is_some() || connection_configured() {
        // A configured [database.target] has no fallback: a missing or
        // unparsable variable errors naming the variable.
        let target = resolve_project_target(&cfg)?;
        if !args.quiet {
            println!("target database: {}", target.label());
        }
        let mut session = target.connect().await?;
        ensure_tracking_schema(&mut session, &cfg).await?;
        read_applied(&mut session, &cfg).await?
    } else {
        eprintln!(
            "warning: no DATABASE_CONNECTION; listing migration files \
             without tracker state"
        );
        Vec::new()
    };

    let statuses = compute_status(&files, &applied);
    let mut applied_n = 0usize;
    let mut pending = 0usize;
    let mut drifted = 0usize;
    let mut missing = 0usize;
    for status in &statuses {
        let label = match status.state {
            MigrationState::Applied => {
                applied_n += 1;
                "applied"
            }
            MigrationState::Pending => {
                pending += 1;
                "pending"
            }
            MigrationState::Drifted => {
                drifted += 1;
                "drifted"
            }
            MigrationState::Missing => {
                missing += 1;
                "missing"
            }
        };
        if !args.quiet {
            println!(
                "{:<17} {:<32} {}",
                status.version,
                status.name.as_deref().unwrap_or("-"),
                label
            );
        }
    }
    if !args.quiet {
        println!("{applied_n} applied, {pending} pending, {drifted} drifted, {missing} missing");
    }
    if args.exit_code && (pending + drifted + missing) > 0 {
        return Err(ToolError::Validation(format!(
            "migrations are not fully applied: {pending} pending, \
             {drifted} drifted, {missing} missing"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// load
// ---------------------------------------------------------------------------

/// Arguments of [`run_load`], as parsed from the `migrate load` command.
#[derive(Debug, Clone)]
pub struct LoadArgs {
    /// Migration project directory.
    pub project: PathBuf,
    /// Schema-only SQL script to execute first (e.g. a `diff` output).
    pub schema: Option<PathBuf>,
}

/// RECONSTRUCTION (reference repo absent; flagged for the T4-P5A docs):
/// `migrate load` semantics, reconstructed from the spec ("baselines
/// SCHEMA-only SQL and tracker rows") and the plan ("baselines
/// schema-only SQL and history without treating a data-sidecar migration
/// as applied when its data was never loaded"):
///
/// 1. With `--schema PATH`, the given SQL script is executed first, in
///    `GO` batches inside one transaction, bringing the database schema
///    to the baseline state. A data-bundle migration file is refused
///    here: its row payloads were never loaded.
/// 2. Every SCHEMA-only migration file of the project is then
///    baseline-stamped as applied (tracker row plus append-only history
///    row) WITHOUT executing it again — the schema is assumed present via
///    the script (or a restored backup).
/// 3. Data bundles (`.data` sidecars) are NEVER stamped: their data was
///    never loaded, so they stay pending for `migrate up`.
pub async fn run_load(args: LoadArgs) -> Result<(), ToolError> {
    let (cfg, files) = load_project(&args.project)?;
    let target = resolve_project_target(&cfg)?;
    println!("target database: {}", target.label());
    let mut session = target.connect().await?;
    ensure_tracking_schema(&mut session, &cfg).await?;

    if let Some(schema) = &args.schema {
        execute_schema_script(&mut session, schema, &files).await?;
        println!("loaded baseline schema from {}", schema.display());
    }

    let applied = read_applied(&mut session, &cfg).await?;
    let mut stamped = 0usize;
    let mut data_bundles = 0usize;
    for bundle in &files {
        // A data bundle whose data was never loaded must NOT be stamped
        // as applied.
        if !bundle.sidecars.is_empty() {
            data_bundles += 1;
            continue;
        }
        if applied
            .iter()
            .any(|row| row.version == file_version(bundle))
        {
            continue;
        }
        session.begin().await?;
        match stamp_baseline(&mut session, &cfg, bundle).await {
            Ok(()) => {
                session.commit().await?;
                stamped += 1;
            }
            Err(source) => {
                let _ = session.rollback().await;
                return Err(source);
            }
        }
    }

    println!("baselined {stamped} schema migration(s)");
    if data_bundles > 0 {
        println!(
            "{data_bundles} data bundle(s) left pending \
             (their data was never loaded; run `migrate up`)"
        );
    }
    Ok(())
}

/// Execute one schema-only SQL script in `GO` batches inside a single
/// transaction. Refuses a data-bundle migration file (its rows were
/// never loaded) and SQLCMD-only syntax; on any batch failure the
/// transaction is rolled back and nothing is claimed as loaded.
async fn execute_schema_script(
    session: &mut impl DbSession,
    path: &Path,
    files: &[MigrationBundle],
) -> Result<(), ToolError> {
    let text = fs::read_to_string(path)?;
    if let Some(bundle) = files.iter().find(|b| b.sql_path == path)
        && !bundle.sidecars.is_empty()
    {
        return Err(ToolError::Validation(format!(
            "{} is a data-bundle migration; refusing to baseline it as schema-only SQL",
            path.display()
        )));
    }
    split_go_batches(&text)?;
    crate::migration::file::reject_sqlcmd(&text)?;

    session.begin().await?;
    let result = async {
        for batch in split_go_batches(&text)? {
            if !batch.sql.trim().is_empty() {
                session.execute_batch(&batch.sql).await?;
            }
        }
        Ok::<(), ToolError>(())
    }
    .await;
    match result {
        Ok(()) => {
            session.commit().await?;
            Ok(())
        }
        Err(source) => {
            let _ = session.rollback().await;
            Err(source)
        }
    }
}

/// Baseline-stamp one schema-only migration as applied: tracker row plus
/// append-only history row, no SQL executed.
async fn stamp_baseline(
    session: &mut impl DbSession,
    cfg: &MigrationConfig,
    bundle: &MigrationBundle,
) -> Result<(), ToolError> {
    record_applied(session, cfg, bundle).await?;
    append_history(
        session,
        cfg,
        &HistoryEvent {
            run_id: new_run_id(),
            version: file_version(bundle),
            direction: "up".to_string(),
            outcome: "succeeded".to_string(),
            author: cfg.default_author.clone(),
            started_at: utc_now_text(),
            finished_at: utc_now_text(),
            checksum_kind: if bundle.checksum == legacy_up_checksum(bundle) {
                "legacy-up"
            } else {
                "bundle-sha256"
            }
            .to_string(),
            checksum: bundle.checksum.clone(),
            inserted: 0,
            updated: 0,
            soft_deleted: 0,
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// history
// ---------------------------------------------------------------------------

/// Arguments of [`run_history`], as parsed from the `migrate history`
/// command.
#[derive(Debug, Clone)]
pub struct HistoryArgs {
    /// Migration project directory.
    pub project: PathBuf,
}

/// List the append-only DB history rows; for failed ones, report whether
/// the local diagnostic file exists (the run id correlates both).
pub async fn run_history(args: HistoryArgs) -> Result<(), ToolError> {
    let (cfg, _files) = load_project(&args.project)?;
    let target = resolve_project_target(&cfg)?;
    println!("target database: {}", target.label());
    let mut session = target.connect().await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let rows = read_history(&mut session, &cfg).await?;
    if rows.is_empty() {
        println!("no migration history");
        return Ok(());
    }
    for row in &rows {
        print_history_row(row);
        if row.outcome == "failed" {
            // The run id correlates the DB row with the local trace.
            let diagnostic = args
                .project
                .join(DIAGNOSTICS_DIR)
                .join(format!("{}.json", row.run_id));
            if diagnostic.exists() {
                println!("  diagnostic: {}", diagnostic.display());
            } else {
                println!("  no local diagnostic ({})", diagnostic.display());
            }
        }
    }
    Ok(())
}

fn print_history_row(row: &HistoryRow) {
    println!(
        "{:<25} {:<17} {:<4} {:<10} {:<12} {:<20} ins={} upd={} sd={}",
        row.run_id,
        row.version,
        row.direction,
        row.outcome,
        row.author,
        row.finished_at,
        row.inserted,
        row.updated,
        row.soft_deleted
    );
}

// ---------------------------------------------------------------------------
// datasync
// ---------------------------------------------------------------------------

/// Combined input rows beyond which a table is planned through the
/// bounded-memory streaming planner instead of in-memory staging (also
/// forced for chunked snapshots, whatever their size).
pub const IN_MEMORY_PLAN_MAX_ROWS: u64 = 2_000_000;

/// Arguments of [`run_datasync`], as parsed from the `datasync` command.
#[derive(Debug, Clone)]
pub struct DatasyncArgs {
    /// Source (before) snapshot directory (`manifest.toml` + data files).
    pub source: PathBuf,
    /// Target (after) snapshot directory (`manifest.toml` + data files).
    pub target: PathBuf,
    /// Directory to write the migration bundle(s) into.
    pub output: PathBuf,
    /// Migration project directory (holds `migrate.toml`).
    pub project: PathBuf,
    /// Plan only tables whose qualified or bare name starts with this
    /// prefix.
    pub table_prefix: Option<String>,
    /// Do not plan tables matching these glob / `re:` regex patterns
    /// (see [`crate::table_filter`]).
    pub exclude_tables: Vec<String>,
    /// Number of parallel worker threads used to plan and write the
    /// per-table bundles (clamped to the table count; 1 = sequential).
    pub jobs: usize,
}

/// Plan the keyed data change between two validated snapshots and write
/// it as tool-managed migration bundle(s) (SQL + `.data/` sidecars).
///
/// INTENTIONAL DIFFERENCE from the Python tool (collected for the docs
/// task T4-P5A): the Python `datasync` emitted a single upsert-only
/// `MERGE` script; this implementation plans the keyed change and writes
/// an auditable format-2 bundle — staged
/// UPDATE, INSERT and soft-delete UPDATE executed by the runner with
/// bound parameters. No `MERGE` statement appears anywhere. Missing
/// `[[data_tables]]` keys config or a missing target description fails
/// closed.
pub fn run_datasync(args: DatasyncArgs) -> Result<(), ToolError> {
    let (cfg, _files) = load_project(&args.project)?;
    let author = cfg.default_author.trim().to_string();
    if author.is_empty() {
        return Err(ToolError::Validation(
            "datasync requires an author: set default_author in migrate.toml".into(),
        ));
    }
    let exclude = TableFilter::new(&args.exclude_tables)?;
    let before = validate_snapshot(&args.source)?;
    let after = validate_snapshot(&args.target)?;

    let selected: Vec<&TableSnapshot> = after
        .tables
        .iter()
        .filter(|entry| prefix_matches(&entry.table, args.table_prefix.as_deref()))
        .filter(|entry| !exclude.is_excluded_qualified(&entry.table))
        .collect();
    if selected.is_empty() {
        return Err(ToolError::Validation(format!(
            "target snapshot {} lists no table matching the selection",
            args.target.display()
        )));
    }

    // Validate every table and stamp its version BEFORE any worker
    // starts: the version is fixed by the list position (`base +
    // index`) exactly as in a sequential run, so file names and
    // versions never depend on thread timing, and a missing keys
    // config fails before any file is written.
    let base = unix_secs_now();
    let ui = crate::progress::session(
        "Data sync",
        &format!("{} -> {}", args.source.display(), args.target.display()),
    );
    let stage = ui.progress().stage("Planning data changes", "rows");
    let jobs: Vec<DatasyncJob> = selected
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            // Keys config comes from the validated project config,
            // never from the snapshot files.
            let policy = cfg
                .data_tables
                .iter()
                .find(|p| p.table == entry.table)
                .ok_or_else(|| {
                    ToolError::Validation(format!(
                        "table {}: no [[data_tables]] keys config in migrate.toml",
                        entry.table
                    ))
                })?;
            let before_entry = before.tables.iter().find(|t| t.table == entry.table);
            // Rows to read: both snapshots of the table.
            let rows = entry.row_count + before_entry.map_or(0, |b| b.row_count);
            // Memory strategy: complete Parquet inputs too large to stage
            // (or already chunked) go through the streaming planner.
            let complete_parquet = |e: &TableSnapshot| {
                matches!(
                    (e.mode, e.format),
                    (
                        crate::data::SnapshotMode::Complete,
                        crate::data::SnapshotFormat::Parquet
                    )
                )
            };
            let streamable = complete_parquet(entry) && before_entry.map_or(true, complete_parquet);
            let stream = streamable
                && (rows > IN_MEMORY_PLAN_MAX_ROWS
                    || entry.is_chunked()
                    || before_entry.is_some_and(|b| b.is_chunked()));
            Ok(DatasyncJob {
                entry,
                policy,
                before_entry,
                version: utc_version_from_unix(base + index as u64),
                bar: stage.task(&entry.table, Some(rows)),
                stream,
            })
        })
        .collect::<Result<Vec<_>, ToolError>>()?;

    // Scoped worker pool over a shared work index: each worker plans
    // and writes one table at a time, holding only that table's plan,
    // and records the small per-table outcome at its list position.
    // `thread::scope` joins every worker before this function
    // continues, so `run_datasync` stays synchronous.
    let outcomes: Vec<Mutex<Option<Result<DatasyncOutcome, ToolError>>>> =
        jobs.iter().map(|_| Mutex::new(None)).collect();
    let next_index = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let worker_count = args.jobs.min(jobs.len()).max(1);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    // Stop claiming new tables once any table has failed;
                    // tables already in flight still finish so their
                    // bundles can be rolled back below.
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let result = plan_and_write_job(&args, &author, &cfg.engine, job);
                    let mut slot = outcomes[index]
                        .lock()
                        .expect("datasync outcome slot poisoned");
                    if result.is_err() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    *slot = Some(result);
                }
            });
        }
    });

    // First error in table order, plus every bundle this run wrote.
    let mut first_error: Option<ToolError> = None;
    let mut written: Vec<DatasyncOutcome> = Vec::new();
    for slot in &outcomes {
        match slot.lock().expect("datasync outcome slot poisoned").take() {
            Some(Ok(outcome)) => written.push(outcome),
            Some(Err(error)) => first_error = first_error.or(Some(error)),
            None => {
                // Never dispatched because an earlier table failed.
            }
        }
    }

    if let Some(error) = first_error {
        // All-or-nothing: remove every bundle (SQL file plus its
        // same-name `.data/` sidecar dir) written by THIS run.
        for outcome in &written {
            let _ = fs::remove_file(&outcome.sql_path);
            let _ = fs::remove_dir_all(outcome.sql_path.with_extension("data"));
        }
        stage.fail();
        return Err(error);
    }
    stage.set_detail(&format!("{} bundle(s) written", written.len()));
    stage.finish();
    ui.finish();

    // Table-ordered summary, identical to a sequential run.
    for outcome in &written {
        println!(
            "wrote {} ({} insert(s), {} update(s), {} soft-delete(s))",
            outcome.sql_path.display(),
            outcome.inserts,
            outcome.updates,
            outcome.soft_deletes
        );
    }
    Ok(())
}

/// One selected table with its pre-resolved keys policy and its
/// pre-assigned version stamp (from the table's list position).
struct DatasyncJob<'a> {
    entry: &'a TableSnapshot,
    policy: &'a TablePolicy,
    before_entry: Option<&'a TableSnapshot>,
    version: String,
    bar: crate::progress::Task,
    /// Plan through the bounded-memory streaming writer (large or chunked
    /// complete-Parquet inputs) instead of in-memory staging.
    stream: bool,
}

/// The on-disk result of one finished table. Only this small summary
/// is kept per table, never the full plan.
struct DatasyncOutcome {
    sql_path: PathBuf,
    inserts: usize,
    updates: usize,
    soft_deletes: usize,
}

/// Plan one table and write its bundle. Runs on a worker thread; every
/// input is an immutable borrow owned by `run_datasync`, which
/// `thread::scope` guarantees outlives the worker.
fn plan_and_write_job(
    args: &DatasyncArgs,
    author: &str,
    engine: &Engine,
    job: &DatasyncJob,
) -> Result<DatasyncOutcome, ToolError> {
    job.bar.start();
    let meta = MigrationMeta {
        version: job.version.clone(),
        author: author.to_string(),
        engine: engine.clone(),
        kind: MigrationKind::Data,
        // The bundle's down restores before images and soft-deletes
        // inserted keys: a reviewed logical rollback.
        rollback: RollbackKind::Logical,
    };
    let (bundle, inserts, updates, soft_deletes) = if job.stream {
        let streamed = write_bundle_streaming(
            job.before_entry.map(|entry| (args.source.as_path(), entry)),
            (args.target.as_path(), job.entry),
            job.policy,
            &args.output,
            &meta,
            &|n| job.bar.inc(n),
        );
        match streamed {
            Ok((bundle, counts)) => (
                bundle,
                counts.inserts as usize,
                counts.updates as usize,
                counts.soft_deletes as usize,
            ),
            Err(e) => {
                job.bar.fail(&e.to_string());
                return Err(e);
            }
        }
    } else {
        let planned = plan_data_change_with_progress(
            job.before_entry.map(|entry| (args.source.as_path(), entry)),
            (args.target.as_path(), job.entry),
            job.policy,
            &|n| job.bar.inc(n),
        );
        let plan = match planned {
            Ok(plan) => plan,
            Err(e) => {
                job.bar.fail(&e.to_string());
                return Err(e);
            }
        };
        let counts = (
            plan.insert_count(),
            plan.update_count(),
            plan.soft_deleted_count(),
        );
        let bundle = match write_bundle(&plan, &args.output, &meta) {
            Ok(bundle) => bundle,
            Err(e) => {
                job.bar.fail(&e.to_string());
                return Err(e);
            }
        };
        (bundle, counts.0, counts.1, counts.2)
    };
    job.bar.finish();
    Ok(DatasyncOutcome {
        sql_path: bundle.sql_path,
        inserts,
        updates,
        soft_deletes,
    })
}

/// A table matches the optional prefix on its qualified or bare name
/// (the same contract as `backup --table-prefix`).
fn prefix_matches(table: &str, prefix: Option<&str>) -> bool {
    match prefix {
        None => true,
        Some(prefix) => {
            table.starts_with(prefix)
                || table
                    .split_once('.')
                    .is_some_and(|(_, name)| name.starts_with(prefix))
        }
    }
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// convert-csv
// ---------------------------------------------------------------------------

/// Arguments of [`run_convert_csv`], as parsed from the `convert-csv`
/// command.
#[derive(Debug, Clone)]
pub struct ConvertCsvArgs {
    /// Legacy complete CSV snapshot file.
    pub source_csv: PathBuf,
    /// TOML description file of the table.
    pub table: PathBuf,
    /// Snapshot directory to write the Parquet and manifest into.
    pub dest: PathBuf,
    /// Confirm the source CSV is a complete snapshot; without it nothing
    /// is written.
    pub confirm_complete: bool,
}

/// Explicit, confirmed conversion of one legacy complete CSV snapshot
/// into validated complete Parquet with a provenance manifest entry
/// (the `__NULL__`/base64 legacy encoding is decoded per the documented
/// rules; completeness is never inferred from the file name).
pub fn run_convert_csv(args: ConvertCsvArgs) -> Result<(), ToolError> {
    let text = fs::read_to_string(&args.table).map_err(|e| {
        ToolError::Validation(format!(
            "cannot read table description {}: {e}",
            args.table.display()
        ))
    })?;
    let table: TableDescription = toml::from_str(&text)
        .map_err(|e| ToolError::Toml(format!("{}: {e}", args.table.display())))?;
    let entry = convert_legacy_csv(&args.source_csv, &table, &args.dest, args.confirm_complete)?;
    println!(
        "converted {} -> {} ({} rows, complete parquet, provenance recorded)",
        args.source_csv.display(),
        args.dest.join(&entry.path).display(),
        entry.row_count
    );
    Ok(())
}
