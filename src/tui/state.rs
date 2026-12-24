//! Pure, terminal-independent UI state machine for the TUI.
//!
//! [`UiState::handle`] is the only place screens transition: it consumes
//! [`UiEvent`]s, returns a [`UiAction`] for the event loop and performs no
//! I/O of its own (schema-version probes are delivered as events by the
//! loop), so the whole state machine is testable without a terminal.
//! `views.rs` only reads the resulting [`Screen`]; `mod.rs` owns the
//! terminal lifecycle and all file access.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::migration::{MigrationKind, MigrationState, RollbackKind};
use crate::usecases::live::BackupArgs;

// ---------------------------------------------------------------------------
// events, actions and commands
// ---------------------------------------------------------------------------

/// An input event for the state machine.
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// A key was pressed.
    Key(KeyEvent),
    /// Periodic wakeup from the event loop (currently only a redraw).
    Tick,
    /// The event loop finished the tolerant schema-version probe of the
    /// preview paths and reports the lines to display.
    VersionScanDone(Vec<String>),
    /// The event loop finished executing a confirmed offline command.
    ActionFinished(Result<String, String>),
    /// The event loop resolved the display-only connection summary
    /// (parsed from `DATABASE_CONNECTION`; no database connection was
    /// made, and no secret is part of it).
    ConnectionSummary(Result<ConnectionSummary, String>),
    /// The event loop finished (or cancelled) the backup task.
    BackupDone(BackupOutcome),
    /// The event loop finished (or cancelled) the restore task.
    RestoreDone(RestoreOutcome),
    /// The event loop resolved the guarded-migration preview
    /// (`up`/`rollback`/`down`/`load`) from the same read-only preflight
    /// reads as the CLI; Ok moves to the confirm screen.
    MigratePreview(Result<MigrationPreview, String>),
    /// The event loop finished (or cancelled) a migration task.
    MigrateDone(MigrateOutcome),
}

/// A fully resolved offline command, produced only after the user pressed
/// confirm on the preview screen.
#[derive(Debug, Clone)]
pub enum OfflineCommand {
    /// `parse`: a DDL directory becomes a description directory.
    Parse {
        ddl_dir: PathBuf,
        output: PathBuf,
        db_name: String,
    },
    /// `diff`: two description directories become one migration SQL file.
    Diff {
        source: PathBuf,
        target: PathBuf,
        output: PathBuf,
        strict: bool,
    },
    /// `generate`: description and template directories become an output
    /// directory of rendered files.
    Generate {
        desc_dir: PathBuf,
        template_dir: PathBuf,
        output: PathBuf,
    },
    /// `init-template`: scaffold the example template directory.
    InitTemplate { output: PathBuf },
    /// `version-check`: compare two description schema versions.
    VersionCheck { source: PathBuf, target: PathBuf },
    /// Prisma export: a description directory becomes one schema file.
    PrismaOutput { desc_dir: PathBuf, output: PathBuf },
}

impl OfflineCommand {
    /// The short command name shown on the running screen.
    pub fn title(&self) -> &'static str {
        match self {
            OfflineCommand::Parse { .. } => "parse",
            OfflineCommand::Diff { .. } => "diff",
            OfflineCommand::Generate { .. } => "generate",
            OfflineCommand::InitTemplate { .. } => "init-template",
            OfflineCommand::VersionCheck { .. } => "version-check",
            OfflineCommand::PrismaOutput { .. } => "prisma output",
        }
    }
}

/// What the event loop must do after [`UiState::handle`] consumed an event.
#[derive(Debug)]
pub enum UiAction {
    /// Nothing; redraw the current screen.
    None,
    /// Leave the event loop and restore the terminal.
    Quit,
    /// Execute the confirmed offline command by calling
    /// `usecases::offline` directly (never a subprocess).
    RunOffline(OfflineCommand),
    /// Spawn the confirmed backup on the tokio runtime by calling
    /// `usecases::live::run_backup` directly (never a subprocess).
    RunBackup(BackupArgs),
    /// Spawn the confirmed restore on the tokio runtime by calling
    /// `usecases::live::run_restore` directly.
    RunRestore(RestoreArgs),
    /// Abort the running live task; the loop answers with the matching
    /// `BackupDone`/`RestoreDone` event.
    CancelLive,
    /// Spawn the confirmed migration command on the tokio runtime by
    /// calling `usecases::migrate` directly (never a subprocess).
    RunMigrate(MigrateArgs),
}

// ---------------------------------------------------------------------------
// main menu
// ---------------------------------------------------------------------------

/// One entry of the main menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    Parse,
    Diff,
    Generate,
    InitTemplate,
    VersionCheck,
    PrismaOutput,
    Backup,
    Restore,
    Datasync,
    Migrations,
    Quit,
}

/// The exact main-menu entries required by the task spec. `Datasync` and
/// `Migrations` are placeholders filled in by later TUI tasks; `Backup`
/// and `Restore` are live screens.
pub const MENU_ITEMS: &[(MenuItem, &str)] = &[
    (MenuItem::Parse, "Parse"),
    (MenuItem::Diff, "Diff"),
    (MenuItem::Generate, "Generate"),
    (MenuItem::InitTemplate, "Init template"),
    (MenuItem::VersionCheck, "Version check"),
    (MenuItem::PrismaOutput, "Prisma output"),
    (MenuItem::Backup, "Backup"),
    (MenuItem::Restore, "Restore"),
    (MenuItem::Datasync, "Datasync"),
    (MenuItem::Migrations, "Migrations"),
    (MenuItem::Quit, "Quit"),
];

fn menu_prev(selected: usize) -> usize {
    (selected + MENU_ITEMS.len() - 1) % MENU_ITEMS.len()
}

fn menu_next(selected: usize) -> usize {
    (selected + 1) % MENU_ITEMS.len()
}

// ---------------------------------------------------------------------------
// migration menu
// ---------------------------------------------------------------------------

/// One entry of the migration menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationAction {
    Init,
    New,
    Up,
    Rollback,
    Down,
    Status,
    Load,
    History,
    Datasync,
    ConvertCsv,
}

/// The exact migration-menu entries required by the task spec.
pub const MIGRATION_ACTIONS: &[(MigrationAction, &str)] = &[
    (MigrationAction::Init, "init"),
    (MigrationAction::New, "new"),
    (MigrationAction::Up, "up"),
    (MigrationAction::Rollback, "rollback"),
    (MigrationAction::Down, "down"),
    (MigrationAction::Status, "status"),
    (MigrationAction::Load, "load"),
    (MigrationAction::History, "history"),
    (MigrationAction::Datasync, "datasync"),
    (MigrationAction::ConvertCsv, "convert-csv"),
];

fn migration_prev(selected: usize) -> usize {
    (selected + MIGRATION_ACTIONS.len() - 1) % MIGRATION_ACTIONS.len()
}

fn migration_next(selected: usize) -> usize {
    (selected + 1) % MIGRATION_ACTIONS.len()
}

// ---------------------------------------------------------------------------
// input forms
// ---------------------------------------------------------------------------

/// One input field of a form: a label plus whether it is a bool toggle
/// (everything else is free text).
#[derive(Debug)]
pub(crate) struct FieldSpec {
    pub(crate) label: &'static str,
    toggle: bool,
}

const fn text(label: &'static str) -> FieldSpec {
    FieldSpec {
        label,
        toggle: false,
    }
}

const fn toggle(label: &'static str) -> FieldSpec {
    FieldSpec {
        label,
        toggle: true,
    }
}

const PARSE_FIELDS: &[FieldSpec] = &[
    text("DDL directory"),
    text("Output directory"),
    text("Database name"),
];
const DIFF_FIELDS: &[FieldSpec] = &[
    text("Source directory"),
    text("Target directory"),
    text("Output file"),
    toggle("Strict (fail on unreadable object files)"),
];
const GENERATE_FIELDS: &[FieldSpec] = &[
    text("Description directory"),
    text("Template directory"),
    text("Output directory"),
];
const INIT_TEMPLATE_FIELDS: &[FieldSpec] = &[text("Output directory")];
const VERSION_CHECK_FIELDS: &[FieldSpec] = &[text("Source directory"), text("Target directory")];
const PRISMA_FIELDS: &[FieldSpec] = &[text("Description directory"), text("Output file")];
const BACKUP_FIELDS: &[FieldSpec] = &[
    text("Output directory"),
    text("Database name (optional; overrides the connection)"),
    text("Table prefix (optional)"),
    text("Exclude tables (optional; glob * or re:<regex>; comma-separated)"),
    toggle("Skip data (descriptions only; no manifest)"),
    toggle("Emit SQL sidecars (formatted; original on formatter failure)"),
];
const RESTORE_FIELDS: &[FieldSpec] = &[
    text("Description directory"),
    toggle("Strict (abort on the first failing object)"),
    text("Exclude table data (optional; glob * or re:<regex>; comma-separated)"),
];
const MIGRATE_INIT_FIELDS: &[FieldSpec] = &[
    text("Project directory"),
    toggle("Force (overwrite an existing migrate.toml)"),
];
const MIGRATE_NEW_FIELDS: &[FieldSpec] = &[
    text("Project directory"),
    text("Migration name"),
    text("Author (optional; defaults to the project default_author)"),
    text("From source description (optional)"),
    text("From target description (optional)"),
];
const MIGRATE_UP_FIELDS: &[FieldSpec] = &[
    text("Project directory"),
    toggle("Continue after a failed migration"),
];
const MIGRATE_ROLLBACK_FIELDS: &[FieldSpec] =
    &[text("Project directory"), text("Steps (default 1)")];
const MIGRATE_DOWN_FIELDS: &[FieldSpec] = &[text("Project directory"), text("Steps (default 1)")];
const MIGRATE_STATUS_FIELDS: &[FieldSpec] = &[text("Project directory")];
const MIGRATE_LOAD_FIELDS: &[FieldSpec] = &[
    text("Project directory"),
    text("Baseline schema script (optional)"),
];
const MIGRATE_HISTORY_FIELDS: &[FieldSpec] = &[text("Project directory")];
const DATASYNC_FIELDS: &[FieldSpec] = &[
    text("Source snapshot directory"),
    text("Target snapshot directory"),
    text("Output directory"),
    text("Migration project directory"),
    text("Table prefix (optional)"),
    text("Exclude tables (optional; glob * or re:<regex>; comma-separated)"),
];
const CONVERT_CSV_FIELDS: &[FieldSpec] = &[
    text("Legacy CSV snapshot"),
    text("Table description TOML"),
    text("Destination snapshot directory"),
    toggle("Confirm the CSV is a complete snapshot (required to write)"),
];

/// Which offline command an input form collects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormKind {
    Parse,
    Diff,
    Generate,
    InitTemplate,
    VersionCheck,
    PrismaOutput,
    /// Live backup through `usecases::live::run_backup`.
    Backup,
    /// Live restore through `usecases::live::run_restore`, behind a
    /// mandatory typed confirmation.
    Restore,
    /// `migrate init` through `usecases::migrate::run_init`.
    MigrateInit,
    /// `migrate new` through `usecases::migrate::run_new`.
    MigrateNew,
    /// `migrate up`, behind the guarded preview + confirmation.
    MigrateUp,
    /// `migrate rollback`, behind the guarded preview + confirmation.
    MigrateRollback,
    /// `migrate down`, behind the guarded preview + confirmation (with
    /// the logical-down acknowledgement).
    MigrateDown,
    /// `migrate status` (read-only).
    MigrateStatus,
    /// `migrate load`, behind the guarded preview + confirmation.
    MigrateLoad,
    /// `migrate history` (read-only).
    MigrateHistory,
    /// `datasync` through `usecases::migrate::run_datasync`.
    Datasync,
    /// `convert-csv` through `usecases::migrate::run_convert_csv`.
    ConvertCsv,
}

impl FormKind {
    /// The screen title.
    pub fn title(self) -> &'static str {
        match self {
            FormKind::Parse => "Parse",
            FormKind::Diff => "Diff",
            FormKind::Generate => "Generate",
            FormKind::InitTemplate => "Init template",
            FormKind::VersionCheck => "Version check",
            FormKind::PrismaOutput => "Prisma output",
            FormKind::Backup => "Backup",
            FormKind::Restore => "Restore",
            FormKind::MigrateInit => "Migrate init",
            FormKind::MigrateNew => "Migrate new",
            FormKind::MigrateUp => "Migrate up",
            FormKind::MigrateRollback => "Migrate rollback",
            FormKind::MigrateDown => "Migrate down",
            FormKind::MigrateStatus => "Migrate status",
            FormKind::MigrateLoad => "Migrate load",
            FormKind::MigrateHistory => "Migrate history",
            FormKind::Datasync => "Datasync",
            FormKind::ConvertCsv => "Convert CSV",
        }
    }

    /// The fields of this form, in input order.
    pub(crate) fn spec(self) -> &'static [FieldSpec] {
        match self {
            FormKind::Parse => PARSE_FIELDS,
            FormKind::Diff => DIFF_FIELDS,
            FormKind::Generate => GENERATE_FIELDS,
            FormKind::InitTemplate => INIT_TEMPLATE_FIELDS,
            FormKind::VersionCheck => VERSION_CHECK_FIELDS,
            FormKind::PrismaOutput => PRISMA_FIELDS,
            FormKind::Backup => BACKUP_FIELDS,
            FormKind::Restore => RESTORE_FIELDS,
            FormKind::MigrateInit => MIGRATE_INIT_FIELDS,
            FormKind::MigrateNew => MIGRATE_NEW_FIELDS,
            FormKind::MigrateUp => MIGRATE_UP_FIELDS,
            FormKind::MigrateRollback => MIGRATE_ROLLBACK_FIELDS,
            FormKind::MigrateDown => MIGRATE_DOWN_FIELDS,
            FormKind::MigrateStatus => MIGRATE_STATUS_FIELDS,
            FormKind::MigrateLoad => MIGRATE_LOAD_FIELDS,
            FormKind::MigrateHistory => MIGRATE_HISTORY_FIELDS,
            FormKind::Datasync => DATASYNC_FIELDS,
            FormKind::ConvertCsv => CONVERT_CSV_FIELDS,
        }
    }

    /// The initial (empty) values for every field of this form.
    fn initial_values(self) -> Vec<FieldValue> {
        self.spec()
            .iter()
            .map(|field| {
                if field.toggle {
                    FieldValue::Bool(false)
                } else {
                    FieldValue::Text(String::new())
                }
            })
            .collect()
    }
}

/// The value of one form field.
#[derive(Debug, Clone)]
pub enum FieldValue {
    Text(String),
    Bool(bool),
}

// ---------------------------------------------------------------------------
// live backup / restore payloads
// ---------------------------------------------------------------------------

/// Display-only summary of the live connection target, parsed from
/// `DATABASE_CONNECTION`. The struct deliberately has no password field,
/// so a connection secret can never be rendered.
#[derive(Debug, Clone)]
pub struct ConnectionSummary {
    /// Server host name or address.
    pub server: String,
    /// TDS port (1433 by default).
    pub port: u16,
    /// Target database name.
    pub database: String,
}

/// A restore collected by the Restore form; it only becomes live after
/// the user typed `yes` on the confirm screen.
#[derive(Debug, Clone)]
pub struct RestoreArgs {
    /// Description directory to restore from.
    pub desc_dir: PathBuf,
    /// Abort on the first failing object instead of collecting failures.
    pub strict: bool,
    /// Tables whose data is not loaded (glob or `re:<regex>` patterns).
    pub exclude_tables: Vec<String>,
}

/// Terminal state of a backup run: cancelled, failed or complete.
#[derive(Debug, Clone)]
pub enum BackupOutcome {
    /// Esc was pressed while the backup ran. No complete manifest was
    /// written: the manifest is published only after every selected
    /// table succeeded, so an interrupted backup leaves none behind.
    Cancelled,
    /// The backup task returned an error.
    Failed(String),
    /// The backup finished.
    Complete(BackupSuccess),
}

/// What the backup result screen shows about a finished backup.
#[derive(Debug, Clone)]
pub struct BackupSuccess {
    /// Path of `manifest.toml`; `None` when `skip data` left no manifest.
    pub manifest_path: Option<PathBuf>,
    /// One entry per dumped table: `(schema.table,
    /// "complete"/"partial", row count)`.
    pub tables: Vec<(String, &'static str, u64)>,
    /// Formatter fallback warnings, e.g. `original SQL exported for
    /// dbo.proc`.
    pub warnings: Vec<String>,
}

/// Terminal state of a restore run: cancelled, failed or complete.
#[derive(Debug, Clone)]
pub enum RestoreOutcome {
    /// Esc was pressed while the restore ran. Restore is NOT atomic:
    /// objects created before the cancel remain created.
    Cancelled,
    /// The restore task returned an error.
    Failed(String),
    /// The restore finished (possibly with per-object failures when
    /// strict is off).
    Complete {
        /// Qualified names of the created objects, in creation order.
        created: Vec<String>,
        /// Failures as (object, error text).
        failed: Vec<(String, String)>,
    },
}

// ---------------------------------------------------------------------------
// migration payloads
// ---------------------------------------------------------------------------

/// One confirmed migration command, produced only after the guard
/// released it: the read-only actions (status/history) and file-only
/// actions (init/new/datasync/convert-csv) come straight from their
/// form, while up/rollback/down/load additionally require a confirmed
/// [`MigrationPreview`].
#[derive(Debug, Clone)]
pub enum MigrateArgs {
    /// `migrate init`: scaffold `migrate.toml` and `migrations/`.
    Init {
        /// Migration project directory.
        project: PathBuf,
        /// Overwrite an existing `migrate.toml`.
        force: bool,
    },
    /// `migrate new`: author a new schema migration file.
    New {
        /// Migration project directory.
        project: PathBuf,
        /// Migration name (slugified into the file name).
        name: String,
        /// Author identity; defaults to the project's `default_author`.
        author: Option<String>,
        /// Source (before) description dir; requires `from_target`.
        from_source: Option<PathBuf>,
        /// Target (after) description dir; requires `from_source`.
        from_target: Option<PathBuf>,
    },
    /// `migrate up`: apply every pending migration (guarded).
    Up {
        /// Migration project directory.
        project: PathBuf,
        /// Keep applying after a failed migration.
        continue_on_error: bool,
    },
    /// `migrate rollback`: roll back the newest applied migrations
    /// (guarded; aliased `down`).
    Rollback {
        /// Migration project directory.
        project: PathBuf,
        /// Number of migrations to roll back (newest first).
        steps: u32,
    },
    /// `migrate down`: alias of rollback (guarded).
    Down {
        /// Migration project directory.
        project: PathBuf,
        /// Number of migrations to roll back (newest first).
        steps: u32,
    },
    /// `migrate status`: applied/pending/drifted/missing listing.
    Status { project: PathBuf },
    /// `migrate load`: baseline schema SQL and tracker rows (guarded:
    /// it writes tracker and history rows).
    Load {
        /// Migration project directory.
        project: PathBuf,
        /// Schema-only SQL script to execute first.
        schema: Option<PathBuf>,
    },
    /// `migrate history`: the append-only DB history plus orphan local
    /// diagnostics.
    History { project: PathBuf },
    /// `datasync`: plan two snapshots into migration bundle(s).
    Datasync {
        /// Source (before) snapshot directory.
        source: PathBuf,
        /// Target (after) snapshot directory.
        target: PathBuf,
        /// Directory to write the migration bundle(s) into.
        output: PathBuf,
        /// Migration project directory (holds `migrate.toml`).
        project: PathBuf,
        /// Optional table-name prefix filter.
        table_prefix: Option<String>,
        /// Exclusion patterns (glob or `re:<regex>`).
        exclude_tables: Vec<String>,
    },
    /// `convert-csv`: explicit legacy complete-CSV conversion.
    ConvertCsv {
        /// Legacy complete CSV snapshot file.
        source_csv: PathBuf,
        /// TOML description file of the table.
        table: PathBuf,
        /// Snapshot directory to write the Parquet and manifest into.
        dest: PathBuf,
        /// Confirmed completeness; without it nothing is written.
        confirm_complete: bool,
    },
}

impl MigrateArgs {
    /// The action label shown on the resolving/progress/result screens.
    pub fn title(&self) -> &'static str {
        match self {
            MigrateArgs::Init { .. } => "migrate init",
            MigrateArgs::New { .. } => "migrate new",
            MigrateArgs::Up { .. } => "migrate up",
            MigrateArgs::Rollback { .. } => "migrate rollback",
            MigrateArgs::Down { .. } => "migrate down",
            MigrateArgs::Status { .. } => "migrate status",
            MigrateArgs::Load { .. } => "migrate load",
            MigrateArgs::History { .. } => "migrate history",
            MigrateArgs::Datasync { .. } => "datasync",
            MigrateArgs::ConvertCsv { .. } => "convert-csv",
        }
    }

    /// The migration project directory the action is rooted at, when
    /// it has one (`convert-csv` is rooted at its destination instead).
    pub fn project(&self) -> Option<&Path> {
        match self {
            MigrateArgs::ConvertCsv { .. } => None,
            MigrateArgs::Init { project, .. }
            | MigrateArgs::New { project, .. }
            | MigrateArgs::Up { project, .. }
            | MigrateArgs::Rollback { project, .. }
            | MigrateArgs::Down { project, .. }
            | MigrateArgs::Status { project }
            | MigrateArgs::Load { project, .. }
            | MigrateArgs::History { project }
            | MigrateArgs::Datasync { project, .. } => Some(project),
        }
    }
}

/// One affected migration of a guarded preview, built by the event loop
/// from the same preflight reads as the CLI.
#[derive(Debug, Clone)]
pub struct MigrationPreviewEntry {
    /// UTC timestamp version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// File slug, when known.
    pub name: Option<String>,
    /// Author stamped in the file header (`-` for legacy files).
    pub author: String,
    /// schema / data / mixed.
    pub kind: MigrationKind,
    /// Down reversibility class.
    pub rollback: RollbackKind,
    /// Rows the confirmed run would insert (down: always 0).
    pub inserts: u64,
    /// Rows the confirmed run would update (down: restored before rows).
    pub updates: u64,
    /// Rows the confirmed run would soft-delete (down: inserted keys
    /// marked deleted — never removed).
    pub soft_deletes: u64,
}

/// The preview a guarded migration action (up/rollback/down/load) must
/// show before anything is confirmed. The event loop owns all I/O and
/// builds it; the state machine only displays it and guards on it.
#[derive(Debug, Clone)]
pub struct MigrationPreview {
    /// The guarded action awaiting confirmation.
    pub args: MigrateArgs,
    /// One entry per affected migration (pending files for up, the
    /// newest `steps` applied ones for rollback/down, the schema-only
    /// files for load).
    pub entries: Vec<MigrationPreviewEntry>,
    /// Preflight warnings (e.g. the tracker table does not exist yet).
    pub warnings: Vec<String>,
}

impl MigrationPreview {
    /// The worst rollback class of a rollback/down batch: irreversible
    /// dominates logical, which dominates exact. Up/load previews have
    /// no down semantics of their own.
    fn down_class(&self) -> RollbackKind {
        self.entries
            .iter()
            .fold(RollbackKind::Exact, |class, entry| {
                match (class, entry.rollback) {
                    (_, RollbackKind::Irreversible) | (RollbackKind::Irreversible, _) => {
                        RollbackKind::Irreversible
                    }
                    (RollbackKind::Exact, RollbackKind::Logical) => RollbackKind::Logical,
                    (earlier, _) => earlier,
                }
            })
    }

    /// What the confirm screen asks the user to type: `yes`, the
    /// explicit `logical` acknowledgement for a logical down, or
    /// `None` when a down is irreversible and the action is
    /// unavailable.
    pub fn required_word(&self) -> Option<&'static str> {
        if matches!(
            self.args,
            MigrateArgs::Rollback { .. } | MigrateArgs::Down { .. }
        ) {
            match self.down_class() {
                RollbackKind::Irreversible => None,
                RollbackKind::Logical => Some("logical"),
                RollbackKind::Exact => Some("yes"),
            }
        } else {
            Some("yes")
        }
    }
}

/// What pressing Enter on the migration confirm screen does. This match
/// IS the guard: without [`ConfirmOutcome::Run`] the event loop is
/// never handed the command, so no database write can happen.
#[derive(Debug)]
pub(crate) enum ConfirmOutcome {
    /// Run the confirmed command.
    Run,
    /// Stay on the confirm screen and show this error.
    Stay(String),
}

/// The guarded-confirmation decision for one typed input.
pub(crate) fn confirm_outcome(preview: &MigrationPreview, typed: &str) -> ConfirmOutcome {
    match preview.required_word() {
        // Irreversible down: unavailable, no typed input can unlock it.
        None => ConfirmOutcome::Stay(
            "unavailable: this migration has no automatic down (irreversible); \
             refusing to roll it back"
                .to_string(),
        ),
        // Logical down: the explicit extra acknowledgement. A plain
        // `yes` is not enough.
        Some(word @ "logical") => {
            if typed.trim().eq_ignore_ascii_case(word) {
                ConfirmOutcome::Run
            } else {
                ConfirmOutcome::Stay(
                    "logical rollback: new rows will be marked deleted, not removed \
                     - type `logical` to acknowledge"
                        .to_string(),
                )
            }
        }
        Some(word) => {
            if typed.trim().eq_ignore_ascii_case(word) {
                ConfirmOutcome::Run
            } else {
                ConfirmOutcome::Stay("type `yes` to confirm".to_string())
            }
        }
    }
}

/// One row of the migration status screen.
#[derive(Debug, Clone)]
pub struct StatusRow {
    /// UTC timestamp version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// File slug or tracker name, when known.
    pub name: Option<String>,
    /// Lifecycle state relative to the live tracker.
    pub state: MigrationState,
}

/// What the status screen shows: the same preflight reads as
/// `migrate status`, rendered by `views.rs`.
#[derive(Debug, Clone)]
pub struct StatusView {
    /// One row per discovered file plus orphan tracker rows.
    pub rows: Vec<StatusRow>,
    /// Number of applied migrations.
    pub applied: usize,
    /// Number of pending migrations.
    pub pending: usize,
    /// Number of drifted migrations.
    pub drifted: usize,
    /// Number of tracker rows with no file on disk.
    pub missing: usize,
    /// Why tracker state is unavailable, when it is.
    pub note: Option<String>,
}

/// One DB history row of the history screen.
#[derive(Debug, Clone)]
pub struct HistoryRowView {
    /// Unique run identifier of one apply/rollback attempt.
    pub run_id: String,
    /// Migration version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// `up` or `down`.
    pub direction: String,
    /// `succeeded`, `failed`, or `logical`.
    pub outcome: String,
    /// Author identity (config-supplied, never a credential).
    pub author: String,
    /// Attempt finish time, text form.
    pub finished_at: String,
    /// Rows inserted by the attempt.
    pub inserted: i64,
    /// Rows updated by the attempt.
    pub updated: i64,
    /// Rows soft-deleted by the attempt (never hard-deleted).
    pub soft_deleted: i64,
    /// Local diagnostic file of a failed run, when it exists.
    pub diagnostic: Option<String>,
}

/// What the history screen shows.
#[derive(Debug, Clone, Default)]
pub struct HistoryView {
    /// The append-only DB history rows, oldest first.
    pub rows: Vec<HistoryRowView>,
    /// `local diagnostic only: _diagnostics/<run_id>.json` for every
    /// failed run that has a local diagnostic file but no DB history
    /// row (the row is written after the run, so a run that failed
    /// before its history insert stays visible locally).
    pub local_only: Vec<String>,
}

/// Terminal state of a migration task: cancelled, failed or complete.
#[derive(Debug, Clone)]
pub enum MigrateOutcome {
    /// Esc was pressed while the task ran.
    Cancelled,
    /// The command succeeded; message for the result screen.
    Done(String),
    /// The command failed. The terminal itself is restored by the
    /// `TerminalGuard` in `mod.rs`.
    Failed(String),
    /// `migrate status` result (rendered by its own screen).
    Status(StatusView),
    /// `migrate history` result (rendered by its own screen).
    History(HistoryView),
}

// ---------------------------------------------------------------------------
// screens and the state machine
// ---------------------------------------------------------------------------

/// The current screen. `views.rs` reads the variant fields to draw.
#[derive(Debug)]
pub enum Screen {
    /// Main menu; `selected` indexes [`MENU_ITEMS`].
    Menu { selected: usize },
    /// Input form for one offline command.
    Form {
        kind: FormKind,
        values: Vec<FieldValue>,
        cursor: usize,
        error: Option<String>,
    },
    /// Confirmable preview: the exact resolved paths plus version
    /// warnings. `scan` holds the description directories the event loop
    /// must still probe for schema versions (taken before the warnings
    /// arrive).
    Preview {
        command: OfflineCommand,
        lines: Vec<String>,
        warnings: Vec<String>,
        scan: Option<Vec<PathBuf>>,
    },
    /// An offline command is being executed by the event loop.
    Running { title: String },
    /// Success or failure message of the last executed command.
    Result { ok: bool, message: String },
    /// Placeholder for a menu action that a later TUI task implements.
    Placeholder { name: &'static str },
    /// A backup task runs on the tokio runtime. `summary` is the
    /// display-only connection summary while it is still pending.
    BackupProgress {
        summary: Option<Result<ConnectionSummary, String>>,
    },
    /// Terminal state of a backup run.
    BackupResult { outcome: BackupOutcome },
    /// Mandatory confirmation before any restore. `typed` holds the
    /// confirmation input; only typing `yes` plus Enter starts the
    /// restore. `summary` is the parsed (never connected) target and
    /// carries no password. Cancelling here makes NO connection.
    RestoreConfirm {
        args: RestoreArgs,
        typed: String,
        summary: Option<Result<ConnectionSummary, String>>,
        error: Option<String>,
    },
    /// A restore task runs on the tokio runtime.
    RestoreProgress {
        summary: Option<Result<ConnectionSummary, String>>,
    },
    /// Terminal state of a restore run.
    RestoreResult { outcome: RestoreOutcome },
    /// The migration menu; `selected` indexes [`MIGRATION_ACTIONS`].
    MigrationMenu { selected: usize },
    /// The event loop resolves the guarded preview. No keys are
    /// accepted while it runs.
    MigrateResolving { args: MigrateArgs },
    /// Mandatory confirmation before any up/rollback/down/load.
    /// `typed` holds the confirmation input; only the word the guard
    /// requires plus Enter runs the command. Cancelling here performs
    /// ZERO database writes.
    MigrateConfirm {
        preview: MigrationPreview,
        typed: String,
        error: Option<String>,
    },
    /// A migration task runs on the tokio runtime.
    MigrateProgress,
    /// Terminal state of a migration task (status and history have
    /// their own screens).
    MigrateResult { outcome: MigrateOutcome },
    /// `migrate status` output.
    MigrateStatus { view: StatusView },
    /// `migrate history` output, including orphan local diagnostics.
    MigrateHistory { view: HistoryView },
}

/// Terminal-independent UI state.
#[derive(Debug)]
pub struct UiState {
    /// Project directory that relative form paths resolve against.
    base: PathBuf,
    screen: Screen,
}

impl UiState {
    /// A fresh UI rooted at `project`.
    pub fn new(project: &Path) -> Self {
        Self {
            base: project.to_path_buf(),
            screen: Screen::Menu { selected: 0 },
        }
    }

    /// Consume one event and tell the event loop what to do next.
    ///
    /// Pure: no terminal access and no file access happen here (the
    /// schema-version probe is fed back as [`UiEvent::VersionScanDone`]),
    /// so the whole state machine can be driven headlessly.
    pub fn handle(&mut self, event: UiEvent) -> UiAction {
        match event {
            UiEvent::Tick => UiAction::None,
            UiEvent::VersionScanDone(lines) => {
                if let Screen::Preview { warnings, scan, .. } = &mut self.screen {
                    *scan = None;
                    warnings.extend(lines);
                }
                UiAction::None
            }
            UiEvent::ActionFinished(outcome) => {
                let (ok, message) = match outcome {
                    Ok(message) => (true, message),
                    Err(message) => (false, message),
                };
                self.screen = Screen::Result { ok, message };
                UiAction::None
            }
            UiEvent::ConnectionSummary(summary) => {
                match &mut self.screen {
                    Screen::BackupProgress { summary: slot }
                    | Screen::RestoreProgress { summary: slot }
                    | Screen::RestoreConfirm { summary: slot, .. }
                        if slot.is_none() =>
                    {
                        *slot = Some(summary);
                    }
                    _ => {}
                }
                UiAction::None
            }
            UiEvent::BackupDone(outcome) => {
                if matches!(self.screen, Screen::BackupProgress { .. }) {
                    self.screen = Screen::BackupResult { outcome };
                }
                UiAction::None
            }
            UiEvent::RestoreDone(outcome) => {
                if matches!(self.screen, Screen::RestoreProgress { .. }) {
                    self.screen = Screen::RestoreResult { outcome };
                }
                UiAction::None
            }
            UiEvent::MigratePreview(outcome) => {
                if matches!(self.screen, Screen::MigrateResolving { .. }) {
                    self.screen = match outcome {
                        Ok(preview) => Screen::MigrateConfirm {
                            preview,
                            typed: String::new(),
                            error: None,
                        },
                        Err(message) => Screen::Result { ok: false, message },
                    };
                }
                UiAction::None
            }
            UiEvent::MigrateDone(outcome) => {
                if matches!(self.screen, Screen::MigrateProgress) {
                    self.screen = match outcome {
                        MigrateOutcome::Status(view) => Screen::MigrateStatus { view },
                        MigrateOutcome::History(view) => Screen::MigrateHistory { view },
                        other => Screen::MigrateResult { outcome: other },
                    };
                }
                UiAction::None
            }
            UiEvent::Key(key) => {
                // Windows reports key presses AND releases; only react to
                // presses so characters are not doubled.
                if key.kind != KeyEventKind::Press {
                    return UiAction::None;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    return UiAction::Quit;
                }
                let screen = std::mem::replace(&mut self.screen, Screen::Menu { selected: 0 });
                let (screen, action) = step(screen, key, &self.base);
                self.screen = screen;
                action
            }
        }
    }

    /// Take the directories the preview screen still wants probed for
    /// schema versions. Called by the event loop, which owns all I/O.
    pub(crate) fn take_pending_scan(&mut self) -> Option<Vec<PathBuf>> {
        match &mut self.screen {
            Screen::Preview { scan, .. } => scan.take(),
            _ => None,
        }
    }

    /// Whether the current screen still wants the display-only
    /// connection summary. Called by the event loop BEFORE reading keys;
    /// the loop answers with [`UiEvent::ConnectionSummary`]. Resolving it
    /// parses `DATABASE_CONNECTION` but never opens a database
    /// connection.
    pub(crate) fn take_pending_connection(&mut self) -> bool {
        matches!(
            &self.screen,
            Screen::BackupProgress { summary: None }
                | Screen::RestoreConfirm { summary: None, .. }
                | Screen::RestoreProgress { summary: None }
        )
    }

    /// The guarded-migration args whose preview the resolving screen is
    /// waiting for. Called by the event loop, which owns all I/O and
    /// answers with [`UiEvent::MigratePreview`]; building the preview is
    /// read-only preflight, so no database write can happen before the
    /// confirmation.
    pub(crate) fn take_pending_migrate_preview(&mut self) -> Option<MigrateArgs> {
        match &self.screen {
            Screen::MigrateResolving { args } => Some(args.clone()),
            _ => None,
        }
    }

    /// The screen to draw.
    pub fn screen(&self) -> &Screen {
        &self.screen
    }
}

/// One pure state transition: a key press moves one screen to the next
/// and possibly requests work from the event loop.
fn step(screen: Screen, key: KeyEvent, base: &Path) -> (Screen, UiAction) {
    match screen {
        Screen::Menu { selected } => match key.code {
            KeyCode::Char('q') | KeyCode::Esc => (Screen::Menu { selected }, UiAction::Quit),
            KeyCode::Up | KeyCode::Char('k') => (
                Screen::Menu {
                    selected: menu_prev(selected),
                },
                UiAction::None,
            ),
            KeyCode::Down | KeyCode::Char('j') => (
                Screen::Menu {
                    selected: menu_next(selected),
                },
                UiAction::None,
            ),
            KeyCode::Enter => select_menu_item(selected),
            _ => (Screen::Menu { selected }, UiAction::None),
        },

        Screen::Form {
            kind,
            mut values,
            mut cursor,
            mut error,
        } => match key.code {
            KeyCode::Esc => (Screen::Menu { selected: 0 }, UiAction::None),
            KeyCode::Up => {
                cursor = (cursor + values.len() - 1) % values.len();
                error = None;
                (
                    Screen::Form {
                        kind,
                        values,
                        cursor,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Down | KeyCode::Tab => {
                cursor = (cursor + 1) % values.len();
                error = None;
                (
                    Screen::Form {
                        kind,
                        values,
                        cursor,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Backspace => {
                if let Some(FieldValue::Text(value)) = values.get_mut(cursor) {
                    value.pop();
                }
                (
                    Screen::Form {
                        kind,
                        values,
                        cursor,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Char(' ') => {
                match values.get_mut(cursor) {
                    Some(FieldValue::Bool(flag)) => *flag = !*flag,
                    Some(FieldValue::Text(value)) => value.push(' '),
                    None => {}
                }
                (
                    Screen::Form {
                        kind,
                        values,
                        cursor,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Char(c) => {
                if let Some(FieldValue::Text(value)) = values.get_mut(cursor) {
                    value.push(c);
                }
                (
                    Screen::Form {
                        kind,
                        values,
                        cursor,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Enter => {
                let built = match kind {
                    FormKind::Backup => build_backup(&values, base),
                    FormKind::Restore => build_restore_confirm(&values, base),
                    FormKind::MigrateInit
                    | FormKind::MigrateNew
                    | FormKind::MigrateUp
                    | FormKind::MigrateRollback
                    | FormKind::MigrateDown
                    | FormKind::MigrateStatus
                    | FormKind::MigrateLoad
                    | FormKind::MigrateHistory
                    | FormKind::Datasync
                    | FormKind::ConvertCsv => build_migrate(kind, &values, base),
                    _ => build_preview(kind, &values, base).map(|screen| (screen, UiAction::None)),
                };
                match built {
                    Ok((screen, action)) => (screen, action),
                    Err(message) => {
                        error = Some(message);
                        (
                            Screen::Form {
                                kind,
                                values,
                                cursor,
                                error,
                            },
                            UiAction::None,
                        )
                    }
                }
            }
            _ => (
                Screen::Form {
                    kind,
                    values,
                    cursor,
                    error,
                },
                UiAction::None,
            ),
        },

        Screen::Preview {
            command,
            lines,
            warnings,
            scan,
        } => match key.code {
            // Cancel: back to the menu, nothing was written.
            KeyCode::Esc => (Screen::Menu { selected: 0 }, UiAction::None),
            // Confirm: hand the resolved command to the event loop, which
            // calls `usecases::offline` directly.
            KeyCode::Enter => (
                Screen::Running {
                    title: command.title().to_string(),
                },
                UiAction::RunOffline(command),
            ),
            _ => (
                Screen::Preview {
                    command,
                    lines,
                    warnings,
                    scan,
                },
                UiAction::None,
            ),
        },

        // The event loop executes synchronously; keys are ignored.
        Screen::Running { title } => (Screen::Running { title }, UiAction::None),
        // Any key returns from the result screen to the menu.
        Screen::Result { .. } => (Screen::Menu { selected: 0 }, UiAction::None),
        Screen::Placeholder { .. } => (Screen::Menu { selected: 0 }, UiAction::None),

        // Esc aborts the running backup; the loop answers with a
        // `BackupDone` event that moves to the result screen. Other keys
        // are ignored while the task runs.
        Screen::BackupProgress { summary } => match key.code {
            KeyCode::Esc => (Screen::BackupProgress { summary }, UiAction::CancelLive),
            _ => (Screen::BackupProgress { summary }, UiAction::None),
        },
        Screen::BackupResult { .. } => (Screen::Menu { selected: 0 }, UiAction::None),

        // Cancel before the typed confirmation: NO database connection
        // was (or will be) made.
        Screen::RestoreConfirm {
            args,
            mut typed,
            summary,
            mut error,
        } => match key.code {
            KeyCode::Esc => (Screen::Menu { selected: 0 }, UiAction::None),
            KeyCode::Backspace => {
                typed.pop();
                error = None;
                (
                    Screen::RestoreConfirm {
                        args,
                        typed,
                        summary,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Char(c) => {
                typed.push(c);
                error = None;
                (
                    Screen::RestoreConfirm {
                        args,
                        typed,
                        summary,
                        error,
                    },
                    UiAction::None,
                )
            }
            // The restore only starts after the mandatory typed `yes`.
            KeyCode::Enter => {
                if typed.trim().eq_ignore_ascii_case("yes") {
                    (
                        Screen::RestoreProgress { summary },
                        UiAction::RunRestore(args),
                    )
                } else {
                    error = Some("type `yes` to confirm the restore".to_string());
                    (
                        Screen::RestoreConfirm {
                            args,
                            typed,
                            summary,
                            error,
                        },
                        UiAction::None,
                    )
                }
            }
            _ => (
                Screen::RestoreConfirm {
                    args,
                    typed,
                    summary,
                    error,
                },
                UiAction::None,
            ),
        },
        Screen::RestoreProgress { summary } => match key.code {
            KeyCode::Esc => (Screen::RestoreProgress { summary }, UiAction::CancelLive),
            _ => (Screen::RestoreProgress { summary }, UiAction::None),
        },
        Screen::RestoreResult { .. } => (Screen::Menu { selected: 0 }, UiAction::None),

        // The migration menu navigates like the main menu; Esc returns
        // with Migrations still highlighted.
        Screen::MigrationMenu { selected } => match key.code {
            KeyCode::Esc => (Screen::Menu { selected: 9 }, UiAction::None),
            KeyCode::Up | KeyCode::Char('k') => (
                Screen::MigrationMenu {
                    selected: migration_prev(selected),
                },
                UiAction::None,
            ),
            KeyCode::Down | KeyCode::Char('j') => (
                Screen::MigrationMenu {
                    selected: migration_next(selected),
                },
                UiAction::None,
            ),
            KeyCode::Enter => select_migration_action(selected),
            _ => (Screen::MigrationMenu { selected }, UiAction::None),
        },

        // The event loop resolves the preview; keys are ignored.
        Screen::MigrateResolving { args } => (Screen::MigrateResolving { args }, UiAction::None),

        // The guarded confirmation. Esc cancels with ZERO database
        // writes; only the guard's required word plus Enter can release
        // the RunMigrate action.
        Screen::MigrateConfirm {
            preview,
            mut typed,
            mut error,
        } => match key.code {
            KeyCode::Esc => (Screen::Menu { selected: 0 }, UiAction::None),
            KeyCode::Backspace => {
                typed.pop();
                error = None;
                (
                    Screen::MigrateConfirm {
                        preview,
                        typed,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Char(c) => {
                typed.push(c);
                error = None;
                (
                    Screen::MigrateConfirm {
                        preview,
                        typed,
                        error,
                    },
                    UiAction::None,
                )
            }
            KeyCode::Enter => match confirm_outcome(&preview, &typed) {
                ConfirmOutcome::Run => {
                    (Screen::MigrateProgress, UiAction::RunMigrate(preview.args))
                }
                ConfirmOutcome::Stay(message) => {
                    error = Some(message);
                    (
                        Screen::MigrateConfirm {
                            preview,
                            typed,
                            error,
                        },
                        UiAction::None,
                    )
                }
            },
            _ => (
                Screen::MigrateConfirm {
                    preview,
                    typed,
                    error,
                },
                UiAction::None,
            ),
        },

        // Esc aborts the running migration task; the loop answers with
        // a `MigrateDone` event that moves to the result screen.
        Screen::MigrateProgress => match key.code {
            KeyCode::Esc => (Screen::MigrateProgress, UiAction::CancelLive),
            _ => (Screen::MigrateProgress, UiAction::None),
        },
        Screen::MigrateResult { .. }
        | Screen::MigrateStatus { .. }
        | Screen::MigrateHistory { .. } => (Screen::Menu { selected: 0 }, UiAction::None),
    }
}

/// Open whatever the highlighted menu entry selects.
fn select_menu_item(selected: usize) -> (Screen, UiAction) {
    let (item, _) = MENU_ITEMS[selected];
    match item {
        MenuItem::Quit => (Screen::Menu { selected }, UiAction::Quit),
        MenuItem::Parse => open_form(FormKind::Parse),
        MenuItem::Diff => open_form(FormKind::Diff),
        MenuItem::Generate => open_form(FormKind::Generate),
        MenuItem::InitTemplate => open_form(FormKind::InitTemplate),
        MenuItem::VersionCheck => open_form(FormKind::VersionCheck),
        MenuItem::PrismaOutput => open_form(FormKind::PrismaOutput),
        MenuItem::Backup => open_form(FormKind::Backup),
        MenuItem::Restore => open_form(FormKind::Restore),
        MenuItem::Datasync => open_form(FormKind::Datasync),
        MenuItem::Migrations => (Screen::MigrationMenu { selected: 0 }, UiAction::None),
    }
}

/// Open whatever the highlighted migration-menu entry selects.
fn select_migration_action(selected: usize) -> (Screen, UiAction) {
    let (action, _) = MIGRATION_ACTIONS[selected];
    match action {
        MigrationAction::Init => open_form(FormKind::MigrateInit),
        MigrationAction::New => open_form(FormKind::MigrateNew),
        MigrationAction::Up => open_form(FormKind::MigrateUp),
        MigrationAction::Rollback => open_form(FormKind::MigrateRollback),
        MigrationAction::Down => open_form(FormKind::MigrateDown),
        MigrationAction::Status => open_form(FormKind::MigrateStatus),
        MigrationAction::Load => open_form(FormKind::MigrateLoad),
        MigrationAction::History => open_form(FormKind::MigrateHistory),
        MigrationAction::Datasync => open_form(FormKind::Datasync),
        MigrationAction::ConvertCsv => open_form(FormKind::ConvertCsv),
    }
}

fn open_form(kind: FormKind) -> (Screen, UiAction) {
    (
        Screen::Form {
            kind,
            values: kind.initial_values(),
            cursor: 0,
            error: None,
        },
        UiAction::None,
    )
}

/// Validate the form and build the preview screen with the exact resolved
/// paths. Fails (keeping the form open with an error) when a required
/// field is empty.
fn build_preview(kind: FormKind, values: &[FieldValue], base: &Path) -> Result<Screen, String> {
    let spec = kind.spec();
    let text = |index: usize| -> Result<String, String> {
        match values.get(index) {
            Some(FieldValue::Text(value)) if !value.trim().is_empty() => {
                Ok(value.trim().to_string())
            }
            _ => Err(format!("'{}' must not be empty", spec[index].label)),
        }
    };
    let flag = |index: usize| matches!(values.get(index), Some(FieldValue::Bool(true)));
    let resolve = |raw: &str| -> PathBuf {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            base.join(path)
        }
    };

    match kind {
        FormKind::Parse => {
            let ddl_dir = resolve(&text(0)?);
            let output = resolve(&text(1)?);
            let db_name = text(2)?;
            let command = OfflineCommand::Parse {
                ddl_dir: ddl_dir.clone(),
                output: output.clone(),
                db_name,
            };
            let lines = vec![
                format!("DDL directory  : {}", ddl_dir.display()),
                format!("Output directory: {}", output.display()),
            ];
            Ok(preview(command, lines, None))
        }
        FormKind::Diff => {
            let source = resolve(&text(0)?);
            let target = resolve(&text(1)?);
            let output = resolve(&text(2)?);
            let strict = flag(3);
            let command = OfflineCommand::Diff {
                source: source.clone(),
                target: target.clone(),
                output: output.clone(),
                strict,
            };
            let lines = vec![
                format!("Source directory: {}", source.display()),
                format!("Target directory: {}", target.display()),
                format!("Output file      : {}", output.display()),
                format!(
                    "Strict           : {}",
                    if strict {
                        "yes (fail on unreadable object files)"
                    } else {
                        "no (skip unreadable object files with a warning)"
                    }
                ),
            ];
            Ok(preview(command, lines, Some(vec![source, target])))
        }
        FormKind::Generate => {
            let desc_dir = resolve(&text(0)?);
            let template_dir = resolve(&text(1)?);
            let output = resolve(&text(2)?);
            let command = OfflineCommand::Generate {
                desc_dir: desc_dir.clone(),
                template_dir: template_dir.clone(),
                output: output.clone(),
            };
            let lines = vec![
                format!("Description directory: {}", desc_dir.display()),
                format!("Template directory   : {}", template_dir.display()),
                format!("Output directory      : {}", output.display()),
            ];
            Ok(preview(command, lines, Some(vec![desc_dir])))
        }
        FormKind::InitTemplate => {
            let output = resolve(&text(0)?);
            let command = OfflineCommand::InitTemplate {
                output: output.clone(),
            };
            let lines = vec![
                format!("Output directory: {}", output.display()),
                "Existing files are never overwritten; nothing is written \
                 unless every target path is free."
                    .to_string(),
            ];
            Ok(preview(command, lines, None))
        }
        FormKind::VersionCheck => {
            let source = resolve(&text(0)?);
            let target = resolve(&text(1)?);
            let command = OfflineCommand::VersionCheck {
                source: source.clone(),
                target: target.clone(),
            };
            let lines = vec![
                format!("Source directory: {}", source.display()),
                format!("Target directory: {}", target.display()),
                "No files are written; the schema versions are compared and \
                 reported."
                    .to_string(),
            ];
            Ok(preview(command, lines, Some(vec![source, target])))
        }
        FormKind::PrismaOutput => {
            let desc_dir = resolve(&text(0)?);
            let output = resolve(&text(1)?);
            let command = OfflineCommand::PrismaOutput {
                desc_dir: desc_dir.clone(),
                output: output.clone(),
            };
            let lines = vec![
                format!("Description directory: {}", desc_dir.display()),
                format!("Output file           : {}", output.display()),
            ];
            Ok(preview(command, lines, Some(vec![desc_dir])))
        }
        // Live and migration forms are routed to their own screens
        // before `build_preview` is ever called; these arms exist only
        // to keep the match exhaustive.
        FormKind::Backup
        | FormKind::Restore
        | FormKind::MigrateInit
        | FormKind::MigrateNew
        | FormKind::MigrateUp
        | FormKind::MigrateRollback
        | FormKind::MigrateDown
        | FormKind::MigrateStatus
        | FormKind::MigrateLoad
        | FormKind::MigrateHistory
        | FormKind::Datasync
        | FormKind::ConvertCsv => {
            unreachable!("live and migration forms do not build an offline preview")
        }
    }
}

fn preview(command: OfflineCommand, lines: Vec<String>, scan: Option<Vec<PathBuf>>) -> Screen {
    Screen::Preview {
        command,
        lines,
        warnings: Vec::new(),
        scan,
    }
}

/// Validate the Backup form and start the backup: the progress screen
/// plus the arguments the event loop passes to
/// `usecases::live::run_backup`. Fails (keeping the form open with an
/// error) when the output directory is empty.
/// Split a form's exclude-table text into patterns, rejecting an invalid
/// regex so the form can show the error instead of failing mid-run.
fn parse_excludes(text: Option<String>) -> Result<Vec<String>, String> {
    let patterns = crate::table_filter::split_patterns(text.as_deref().unwrap_or(""));
    crate::table_filter::TableFilter::new(&patterns).map_err(|e| e.to_string())?;
    Ok(patterns)
}

fn build_backup(values: &[FieldValue], base: &Path) -> Result<(Screen, UiAction), String> {
    let output = match values.first() {
        Some(FieldValue::Text(value)) if !value.trim().is_empty() => {
            let path = Path::new(value.trim());
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                base.join(path)
            }
        }
        _ => return Err("'Output directory' must not be empty".to_string()),
    };
    let optional = |index: usize| -> Option<String> {
        match values.get(index) {
            Some(FieldValue::Text(value)) => {
                let value = value.trim();
                (!value.is_empty()).then(|| value.to_string())
            }
            _ => None,
        }
    };
    let flag = |index: usize| matches!(values.get(index), Some(FieldValue::Bool(true)));
    let args = BackupArgs {
        output,
        db_name: optional(1),
        table_prefix: optional(2),
        exclude_tables: parse_excludes(optional(3))?,
        skip_data: flag(4),
        emit_sql: flag(5),
        // The TUI form has no worker-count input yet; the default
        // worker limit applies (behavior stays sequential for now).
        jobs: crate::usecases::parallel::default_jobs(),
        // The TUI form has no archive toggle; TUI backups stay
        // unarchived (the CLI's `--archive` packs them).
        archive: false,
        chunk_rows: crate::data::DEFAULT_CHUNK_ROWS,
        // The TUI form has no split toggle either; TUI backups keep one
        // whole-table job per table (the CLI's `--split-tables` splits).
        split_tables: false,
        // No snapshot toggle either; TUI backups read the live database
        // (the CLI's `--db-snapshot` backs up from a snapshot).
        db_snapshot: false,
    };
    Ok((
        Screen::BackupProgress { summary: None },
        UiAction::RunBackup(args),
    ))
}

/// Validate the Restore form and open the mandatory confirmation screen.
/// No action is returned: no database connection happens before the user
/// typed `yes`.
fn build_restore_confirm(values: &[FieldValue], base: &Path) -> Result<(Screen, UiAction), String> {
    let desc_dir = match values.first() {
        Some(FieldValue::Text(value)) if !value.trim().is_empty() => {
            let path = Path::new(value.trim());
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                base.join(path)
            }
        }
        _ => return Err("'Description directory' must not be empty".to_string()),
    };
    let strict = matches!(values.get(1), Some(FieldValue::Bool(true)));
    let exclude_tables = match values.get(2) {
        Some(FieldValue::Text(value)) => parse_excludes(Some(value.clone()))?,
        _ => Vec::new(),
    };
    Ok((
        Screen::RestoreConfirm {
            args: RestoreArgs {
                desc_dir,
                strict,
                exclude_tables,
            },
            typed: String::new(),
            summary: None,
            error: None,
        },
        UiAction::None,
    ))
}

/// Validate a migration form and either hand the command straight to
/// the event loop (read-only and file-only actions) or move to the
/// guarded `MigrateResolving` screen (up/rollback/down/load): those
/// reach the loop only after their preview was confirmed.
fn build_migrate(
    kind: FormKind,
    values: &[FieldValue],
    base: &Path,
) -> Result<(Screen, UiAction), String> {
    let spec = kind.spec();
    let text = |index: usize| -> Result<String, String> {
        match values.get(index) {
            Some(FieldValue::Text(value)) if !value.trim().is_empty() => {
                Ok(value.trim().to_string())
            }
            _ => Err(format!("'{}' must not be empty", spec[index].label)),
        }
    };
    let optional = |index: usize| -> Option<String> {
        match values.get(index) {
            Some(FieldValue::Text(value)) => {
                let value = value.trim();
                (!value.is_empty()).then(|| value.to_string())
            }
            _ => None,
        }
    };
    let flag = |index: usize| matches!(values.get(index), Some(FieldValue::Bool(true)));
    let resolve = |raw: &str| -> PathBuf {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            base.join(path)
        }
    };

    match kind {
        FormKind::MigrateInit => {
            let project = resolve(&text(0)?);
            Ok((
                Screen::MigrateProgress,
                UiAction::RunMigrate(MigrateArgs::Init {
                    project,
                    force: flag(1),
                }),
            ))
        }
        FormKind::MigrateNew => {
            let project = resolve(&text(0)?);
            let name = text(1)?;
            let author = optional(2);
            let from_source = optional(3).map(|p| resolve(&p));
            let from_target = optional(4).map(|p| resolve(&p));
            if from_source.is_some() != from_target.is_some() {
                return Err(
                    "'From source description' and 'From target description' must be given \
                     together"
                        .to_string(),
                );
            }
            Ok((
                Screen::MigrateProgress,
                UiAction::RunMigrate(MigrateArgs::New {
                    project,
                    name,
                    author,
                    from_source,
                    from_target,
                }),
            ))
        }
        FormKind::MigrateUp => {
            let project = resolve(&text(0)?);
            let args = MigrateArgs::Up {
                project,
                continue_on_error: flag(1),
            };
            Ok((Screen::MigrateResolving { args }, UiAction::None))
        }
        FormKind::MigrateRollback | FormKind::MigrateDown => {
            let project = resolve(&text(0)?);
            let steps = match optional(1).as_deref() {
                None | Some("") => 1,
                Some(raw) => raw
                    .parse::<u32>()
                    .map_err(|_| format!("'{}' must be a number", spec[1].label))?,
            };
            if steps == 0 {
                return Err(format!("'{}' must be at least 1", spec[1].label));
            }
            let args = if matches!(kind, FormKind::MigrateRollback) {
                MigrateArgs::Rollback { project, steps }
            } else {
                MigrateArgs::Down { project, steps }
            };
            Ok((Screen::MigrateResolving { args }, UiAction::None))
        }
        FormKind::MigrateStatus => {
            let project = resolve(&text(0)?);
            Ok((
                Screen::MigrateProgress,
                UiAction::RunMigrate(MigrateArgs::Status { project }),
            ))
        }
        FormKind::MigrateLoad => {
            let project = resolve(&text(0)?);
            let schema = optional(1).map(|p| resolve(&p));
            let args = MigrateArgs::Load { project, schema };
            Ok((Screen::MigrateResolving { args }, UiAction::None))
        }
        FormKind::MigrateHistory => {
            let project = resolve(&text(0)?);
            Ok((
                Screen::MigrateProgress,
                UiAction::RunMigrate(MigrateArgs::History { project }),
            ))
        }
        FormKind::Datasync => {
            let source = resolve(&text(0)?);
            let target = resolve(&text(1)?);
            let output = resolve(&text(2)?);
            let project = resolve(&text(3)?);
            let table_prefix = optional(4);
            let exclude_tables = parse_excludes(optional(5))?;
            Ok((
                Screen::MigrateProgress,
                UiAction::RunMigrate(MigrateArgs::Datasync {
                    source,
                    target,
                    output,
                    project,
                    table_prefix,
                    exclude_tables,
                }),
            ))
        }
        FormKind::ConvertCsv => {
            let source_csv = resolve(&text(0)?);
            let table = resolve(&text(1)?);
            let dest = resolve(&text(2)?);
            Ok((
                Screen::MigrateProgress,
                UiAction::RunMigrate(MigrateArgs::ConvertCsv {
                    source_csv,
                    table,
                    dest,
                    confirm_complete: flag(3),
                }),
            ))
        }
        _ => unreachable!("non-migration forms never reach build_migrate"),
    }
}

// ---------------------------------------------------------------------------
// headless tests: `handle` needs no terminal and no files
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    const BASE: &str = r"C:\proj";

    fn press(code: KeyCode) -> UiEvent {
        UiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(ui: &mut UiState, text: &str) {
        for ch in text.chars() {
            ui.handle(press(KeyCode::Char(ch)));
        }
    }

    /// Drive the default-selected "Parse" form to a preview.
    fn parse_preview(ddl: &str, output: &str, db_name: &str) -> UiState {
        let mut ui = UiState::new(Path::new(BASE));
        ui.handle(press(KeyCode::Enter)); // "Parse" is selected by default
        type_text(&mut ui, ddl);
        ui.handle(press(KeyCode::Tab));
        type_text(&mut ui, output);
        ui.handle(press(KeyCode::Tab));
        type_text(&mut ui, db_name);
        ui.handle(press(KeyCode::Enter));
        ui
    }

    #[test]
    fn menu_lists_exactly_the_required_entries() {
        let labels: Vec<&str> = MENU_ITEMS.iter().map(|(_, label)| *label).collect();
        assert_eq!(
            labels,
            [
                "Parse",
                "Diff",
                "Generate",
                "Init template",
                "Version check",
                "Prisma output",
                "Backup",
                "Restore",
                "Datasync",
                "Migrations",
                "Quit",
            ]
        );
    }

    #[test]
    fn menu_selection_wraps_and_quits() {
        let mut ui = UiState::new(Path::new(BASE));
        ui.handle(press(KeyCode::Up)); // wraps onto "Quit"
        assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::Quit));

        let mut ui = UiState::new(Path::new(BASE));
        assert!(matches!(
            ui.handle(press(KeyCode::Char('q'))),
            UiAction::Quit
        ));
    }

    #[test]
    fn parse_form_resolves_relative_paths_against_the_project() {
        let ui = parse_preview("ddl", "out", "demo");
        match ui.screen() {
            Screen::Preview { command, scan, .. } => {
                let OfflineCommand::Parse {
                    ddl_dir,
                    output,
                    db_name,
                } = command
                else {
                    unreachable!("expected a parse command");
                };
                assert_eq!(ddl_dir, &PathBuf::from(r"C:\proj\ddl"));
                assert_eq!(output, &PathBuf::from(r"C:\proj\out"));
                assert_eq!(db_name, "demo");
                assert!(scan.is_none()); // DDL input is not a description dir
            }
            other => panic!("expected a preview, got {other:?}"),
        }
    }

    #[test]
    fn cancel_from_preview_returns_to_menu_with_no_action() {
        let mut ui = parse_preview("ddl", "out", "demo");
        assert!(matches!(ui.handle(press(KeyCode::Esc)), UiAction::None));
        assert!(matches!(ui.screen(), Screen::Menu { .. }));
    }

    #[test]
    fn confirm_returns_run_offline_and_switches_to_running() {
        let mut ui = parse_preview("ddl", "out", "demo");
        let UiAction::RunOffline(command) = ui.handle(press(KeyCode::Enter)) else {
            panic!("expected RunOffline after confirm");
        };
        assert!(matches!(command, OfflineCommand::Parse { .. }));
        assert!(matches!(ui.screen(), Screen::Running { .. }));
    }

    #[test]
    fn empty_required_field_keeps_the_form_with_an_error() {
        let mut ui = UiState::new(Path::new(BASE));
        ui.handle(press(KeyCode::Enter)); // open the Parse form
        assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::None));
        match ui.screen() {
            Screen::Form { error: Some(_), .. } => {}
            other => panic!("expected a form error, got {other:?}"),
        }
    }

    #[test]
    fn preview_requests_and_accepts_the_version_scan() {
        let mut ui = UiState::new(Path::new(BASE));
        for _ in 0..4 {
            ui.handle(press(KeyCode::Down)); // onto "Version check"
        }
        ui.handle(press(KeyCode::Enter));
        type_text(&mut ui, "a");
        ui.handle(press(KeyCode::Tab));
        type_text(&mut ui, "b");
        ui.handle(press(KeyCode::Enter));

        let dirs = ui.take_pending_scan().expect("the preview wants a scan");
        assert_eq!(
            dirs,
            vec![PathBuf::from(r"C:\proj\a"), PathBuf::from(r"C:\proj\b")]
        );

        ui.handle(UiEvent::VersionScanDone(vec![
            "warning: b: schema version unknown".to_string(),
        ]));
        match ui.screen() {
            Screen::Preview { warnings, scan, .. } => {
                assert_eq!(warnings.len(), 1);
                assert!(scan.is_none()); // the scan was consumed
            }
            other => panic!("expected a preview, got {other:?}"),
        }
    }

    #[test]
    fn diff_form_toggles_strict_with_space() {
        let mut ui = UiState::new(Path::new(BASE));
        for _ in 0..1 {
            ui.handle(press(KeyCode::Down)); // onto "Diff"
        }
        ui.handle(press(KeyCode::Enter));
        for _ in 0..3 {
            ui.handle(press(KeyCode::Tab)); // onto the strict toggle
        }
        ui.handle(press(KeyCode::Char(' ')));
        ui.handle(press(KeyCode::Char(' ')));
        // Source/target/output are still empty, so Enter keeps the form.
        assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::None));
        match ui.screen() {
            Screen::Form { error: Some(_), .. } => {}
            other => panic!("expected a form error, got {other:?}"),
        }
    }

    #[test]
    fn action_finished_shows_the_result_screen() {
        let mut ui = UiState::new(Path::new(BASE));
        ui.handle(UiEvent::ActionFinished(Ok("parsed 3 objects".to_string())));
        match ui.screen() {
            Screen::Result { ok, message } => {
                assert!(*ok);
                assert_eq!(message, "parsed 3 objects");
            }
            other => panic!("expected a result, got {other:?}"),
        }
        ui.handle(press(KeyCode::Enter)); // any key returns to the menu
        assert!(matches!(ui.screen(), Screen::Menu { .. }));

        ui.handle(UiEvent::ActionFinished(Err("boom".to_string())));
        match ui.screen() {
            Screen::Result { ok, .. } => assert!(!*ok),
            other => panic!("expected a result, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------
    // live backup / restore screens
    // -------------------------------------------------------------------

    /// Open the Backup form (menu offset 6) and fill every field; both
    /// toggles are switched on.
    fn backup_form(output: &str, db_name: &str, prefix: &str) -> UiState {
        let mut ui = UiState::new(Path::new(BASE));
        for _ in 0..6 {
            ui.handle(press(KeyCode::Down)); // onto "Backup"
        }
        ui.handle(press(KeyCode::Enter));
        type_text(&mut ui, output);
        ui.handle(press(KeyCode::Tab));
        type_text(&mut ui, db_name);
        ui.handle(press(KeyCode::Tab));
        type_text(&mut ui, prefix);
        ui.handle(press(KeyCode::Tab));
        type_text(&mut ui, r"dbo.Log*,re:_bk_\d{2,8}$");
        ui.handle(press(KeyCode::Tab));
        ui.handle(press(KeyCode::Char(' '))); // skip data on
        ui.handle(press(KeyCode::Tab));
        ui.handle(press(KeyCode::Char(' '))); // emit sql on
        ui
    }

    /// Open the Restore form (menu offset 7), fill the directory and
    /// move to the confirmation screen.
    fn restore_confirm(dir: &str, strict: bool) -> UiState {
        let mut ui = UiState::new(Path::new(BASE));
        for _ in 0..7 {
            ui.handle(press(KeyCode::Down)); // onto "Restore"
        }
        ui.handle(press(KeyCode::Enter));
        type_text(&mut ui, dir);
        if strict {
            ui.handle(press(KeyCode::Tab));
            ui.handle(press(KeyCode::Char(' ')));
        }
        ui.handle(press(KeyCode::Enter));
        ui
    }

    #[test]
    fn backup_form_starts_run_backup_with_the_collected_options() {
        let mut ui = backup_form("out", "mydb", "dbo.A");
        let UiAction::RunBackup(args) = ui.handle(press(KeyCode::Enter)) else {
            panic!("expected RunBackup after confirm");
        };
        assert_eq!(args.output, PathBuf::from(r"C:\proj\out"));
        assert_eq!(args.db_name.as_deref(), Some("mydb"));
        assert_eq!(args.table_prefix.as_deref(), Some("dbo.A"));
        assert_eq!(args.exclude_tables, vec!["dbo.Log*", r"re:_bk_\d{2,8}$"]);
        assert!(args.skip_data);
        assert!(args.emit_sql);
        assert!(matches!(ui.screen(), Screen::BackupProgress { .. }));
    }

    #[test]
    fn backup_empty_output_keeps_the_form_with_an_error() {
        let mut ui = UiState::new(Path::new(BASE));
        for _ in 0..6 {
            ui.handle(press(KeyCode::Down)); // onto "Backup"
        }
        ui.handle(press(KeyCode::Enter));
        assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::None));
        match ui.screen() {
            Screen::Form { error: Some(_), .. } => {}
            other => panic!("expected a form error, got {other:?}"),
        }
    }

    #[test]
    fn backup_progress_escape_cancels_and_the_result_says_cancelled() {
        let mut ui = backup_form("out", "", "");
        assert!(matches!(
            ui.handle(press(KeyCode::Enter)),
            UiAction::RunBackup(_)
        ));
        assert!(matches!(
            ui.handle(press(KeyCode::Esc)),
            UiAction::CancelLive
        ));
        // The loop aborts the task and answers:
        assert!(matches!(
            ui.handle(UiEvent::BackupDone(BackupOutcome::Cancelled)),
            UiAction::None
        ));
        match ui.screen() {
            Screen::BackupResult { outcome } => {
                // Cancelled, NOT complete — and a cancelled backup has no
                // manifest to show.
                assert!(matches!(outcome, BackupOutcome::Cancelled));
            }
            other => panic!("expected a backup result, got {other:?}"),
        }
        ui.handle(press(KeyCode::Enter));
        assert!(matches!(ui.screen(), Screen::Menu { .. }));
    }

    #[test]
    fn backup_complete_result_carries_manifest_modes_and_warnings() {
        let mut ui = backup_form("out", "", "");
        ui.handle(press(KeyCode::Enter)); // RunBackup
        let done = BackupOutcome::Complete(BackupSuccess {
            manifest_path: Some(PathBuf::from(r"C:\proj\out\manifest.toml")),
            tables: vec![
                ("dbo.A".to_string(), "complete", 7),
                ("dbo.B".to_string(), "partial", 0),
            ],
            warnings: vec!["original SQL exported for dbo.proc1".to_string()],
        });
        ui.handle(UiEvent::BackupDone(done));
        match ui.screen() {
            Screen::BackupResult { outcome } => match outcome {
                BackupOutcome::Complete(success) => {
                    assert_eq!(
                        success.manifest_path.as_deref(),
                        Some(Path::new(r"C:\proj\out\manifest.toml"))
                    );
                    assert_eq!(success.tables.len(), 2);
                    assert_eq!(success.tables[0].0, "dbo.A");
                    assert_eq!(success.tables[0].1, "complete");
                    assert_eq!(success.tables[0].2, 7);
                    assert_eq!(success.tables[1].1, "partial");
                    assert_eq!(
                        success.warnings,
                        vec!["original SQL exported for dbo.proc1".to_string()]
                    );
                }
                other => panic!("expected a complete backup, got {other:?}"),
            },
            other => panic!("expected a backup result, got {other:?}"),
        }
    }

    #[test]
    fn backup_done_without_a_running_backup_is_ignored() {
        let mut ui = UiState::new(Path::new(BASE));
        ui.handle(UiEvent::BackupDone(BackupOutcome::Failed("x".to_string())));
        assert!(matches!(ui.screen(), Screen::Menu { .. }));
        ui.handle(UiEvent::RestoreDone(RestoreOutcome::Failed(
            "y".to_string(),
        )));
        assert!(matches!(ui.screen(), Screen::Menu { .. }));
    }

    #[test]
    fn restore_confirm_shows_the_summary_and_cancel_makes_no_connection() {
        let mut ui = restore_confirm("desc", true);
        assert!(matches!(
            ui.screen(),
            Screen::RestoreConfirm { error: None, .. }
        ));
        assert!(ui.take_pending_connection());
        ui.handle(UiEvent::ConnectionSummary(Ok(ConnectionSummary {
            server: "srv".to_string(),
            port: 1433,
            database: "demo".to_string(),
        })));
        assert!(!ui.take_pending_connection()); // consumed exactly once
        match ui.screen() {
            Screen::RestoreConfirm {
                args,
                summary,
                error,
                ..
            } => {
                assert_eq!(args.desc_dir, PathBuf::from(r"C:\proj\desc"));
                assert!(args.strict);
                assert!(error.is_none());
                let Ok(info) = summary.as_ref().expect("the summary arrived") else {
                    unreachable!("expected a resolved summary");
                };
                assert_eq!(info.server, "srv");
                assert_eq!(info.database, "demo");
            }
            other => panic!("expected a confirm screen, got {other:?}"),
        }
        // Cancel before the typed confirmation: back to the menu, and no
        // RunRestore action was ever requested — no connection happened.
        assert!(matches!(ui.handle(press(KeyCode::Esc)), UiAction::None));
        assert!(matches!(ui.screen(), Screen::Menu { .. }));
    }

    #[test]
    fn restore_requires_typing_yes() {
        let mut ui = restore_confirm("desc", false);
        // Empty input keeps the confirm screen.
        assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::None));
        assert!(matches!(
            ui.screen(),
            Screen::RestoreConfirm { error: Some(_), .. }
        ));
        // Typing "no" is not enough.
        type_text(&mut ui, "no");
        assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::None));
        assert!(matches!(
            ui.screen(),
            Screen::RestoreConfirm { error: Some(_), .. }
        ));
        // "YES" (any case) is.
        for _ in 0..2 {
            ui.handle(press(KeyCode::Backspace));
        }
        type_text(&mut ui, "YES");
        let UiAction::RunRestore(args) = ui.handle(press(KeyCode::Enter)) else {
            panic!("expected RunRestore after typing yes");
        };
        assert_eq!(args.desc_dir, PathBuf::from(r"C:\proj\desc"));
        assert!(!args.strict);
        assert!(matches!(ui.screen(), Screen::RestoreProgress { .. }));
    }

    #[test]
    fn restore_progress_escape_cancels_and_the_result_says_cancelled() {
        let mut ui = restore_confirm("desc", false);
        type_text(&mut ui, "yes");
        assert!(matches!(
            ui.handle(press(KeyCode::Enter)),
            UiAction::RunRestore(_)
        ));
        assert!(matches!(
            ui.handle(press(KeyCode::Esc)),
            UiAction::CancelLive
        ));
        assert!(matches!(
            ui.handle(UiEvent::RestoreDone(RestoreOutcome::Cancelled)),
            UiAction::None
        ));
        match ui.screen() {
            Screen::RestoreResult { outcome } => {
                assert!(matches!(outcome, RestoreOutcome::Cancelled));
            }
            other => panic!("expected a restore result, got {other:?}"),
        }
    }

    #[test]
    fn restore_complete_result_lists_created_and_failed_objects() {
        let mut ui = restore_confirm("desc", false);
        type_text(&mut ui, "yes");
        ui.handle(press(KeyCode::Enter)); // RunRestore
        ui.handle(UiEvent::RestoreDone(RestoreOutcome::Complete {
            created: vec!["dbo.a".to_string(), "dbo.b".to_string()],
            failed: vec![("dbo.c".to_string(), "already exists".to_string())],
        }));
        match ui.screen() {
            Screen::RestoreResult { outcome } => match outcome {
                RestoreOutcome::Complete { created, failed } => {
                    assert_eq!(created, &vec!["dbo.a".to_string(), "dbo.b".to_string()]);
                    assert_eq!(failed.len(), 1);
                    assert_eq!(failed[0].0, "dbo.c");
                }
                other => panic!("expected a complete restore, got {other:?}"),
            },
            other => panic!("expected a restore result, got {other:?}"),
        }
        ui.handle(press(KeyCode::Enter)); // back to the menu
        assert!(matches!(ui.screen(), Screen::Menu { .. }));
    }

    #[test]
    fn failed_live_results_show_the_error() {
        // backup
        let mut ui = backup_form("out", "", "");
        ui.handle(press(KeyCode::Enter)); // RunBackup
        ui.handle(UiEvent::BackupDone(BackupOutcome::Failed(
            "connection refused".to_string(),
        )));
        match ui.screen() {
            Screen::BackupResult { outcome } => {
                assert!(matches!(outcome, BackupOutcome::Failed(_)));
            }
            other => panic!("expected a backup result, got {other:?}"),
        }
        // restore
        let mut ui = restore_confirm("desc", false);
        type_text(&mut ui, "yes");
        ui.handle(press(KeyCode::Enter)); // RunRestore
        ui.handle(UiEvent::RestoreDone(RestoreOutcome::Failed(
            "connection refused".to_string(),
        )));
        match ui.screen() {
            Screen::RestoreResult { outcome } => {
                assert!(matches!(outcome, RestoreOutcome::Failed(_)));
            }
            other => panic!("expected a restore result, got {other:?}"),
        }
    }
}
