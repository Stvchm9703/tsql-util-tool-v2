//! Terminal UI: lifecycle, event loop and execution of the confirmed
//! offline commands.
//!
//! The split: [`state`] owns every screen transition (pure, testable
//! headlessly), [`views`] only draws the current screen, and this module
//! owns the terminal itself plus all I/O — including the tolerant
//! schema-version probe whose results are fed back into the state machine
//! as [`UiEvent::VersionScanDone`] events. Confirmed commands call
//! [`crate::usecases::offline`] directly; the CLI process is never
//! spawned.

pub mod state;
pub mod views;

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use crossterm::event::{self, Event as TerminalEvent};
use crossterm::terminal::{self as term, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute};
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::data::bundle::{BundleManifest, BundleRole};
use crate::data::{SnapshotManifest, SnapshotMode};
use crate::db::{DbSession as _, DbValue, SqlServerConfig};
use crate::description::{DESCRIPTION_SCHEMA_VERSION, read_description};
use crate::error::ToolError;
use crate::migration::authoring::log::read_generation_log;
use crate::migration::diagnostics::DIAGNOSTICS_DIR;
use crate::migration::file::parse_migration_filename;
use crate::migration::plan::VersionTarget;
use crate::migration::repository::{AppliedMigration, HistoryRow, read_applied, read_history};
use crate::migration::{
    MigrationBundle, MigrationConfig, MigrationKind, MigrationState, RollbackKind, compute_status,
    discover_migrations, ensure_tracking_schema, read_migration_config,
};
use crate::object_selector::{ObjectSelector, select_description_set};
use crate::restore::{RestoreOptions, RestoreReport};
use crate::sql::format::format_sql_or_original;
use crate::usecases::live::{self, BackupArgs, connection_configured, session_from_env};
use crate::usecases::migrate::{
    ConvertCsvArgs, DatasyncArgs, DownArgs, InitArgs, LoadArgs, NewArgs, RangeReport, UpArgs,
    VersionPreview, preview_to_version, project_target_session, run_convert_csv, run_datasync,
    run_down, run_init, run_load, run_new, run_to_version, run_up,
};
use crate::usecases::offline;
use crate::usecases::parallel::default_jobs;
use state::{
    BackupOutcome, BackupSuccess, ConnectionSummary, DbHistoryState, FileState, GenerationRowView,
    HistoryRowView, HistoryView, MigrateArgs, MigrateOutcome, MigrationPreview,
    MigrationPreviewEntry, OfflineCommand, ProjectAction, ProjectView, RangeOutcome, RestoreArgs,
    RestoreOutcome, StatusRow, StatusView, UiAction, UiEvent, UiState,
};
use tokio::task::JoinHandle;

/// Run the interactive terminal UI rooted at `project` (the directory
/// that relative form paths resolve against).
///
/// Fails with a validation error BEFORE any terminal mode is changed when
/// stdin or stdout is not a TTY, so a piped invocation can never leave the
/// caller's terminal in raw mode. While the UI runs, a
/// [`TerminalGuard`] keeps raw mode and the alternate screen armed; its
/// `Drop` restores the terminal unconditionally — on the normal path, on
/// errors and while a panic unwinds.
pub async fn run_tui(project: &Path) -> Result<(), ToolError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(ToolError::Validation(
            "the TUI requires an interactive terminal: stdin and stdout must both be TTYs \
             (piping or redirection is not supported)"
                .to_string(),
        ));
    }

    let guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend)
        .map_err(|e| ToolError::Other(format!("cannot open the terminal: {e}")))?;

    let mut ui = UiState::new(project);
    let result = event_loop(&mut terminal, &mut ui).await;

    // Drop order matters: the backend must release stdout before the
    // guard leaves the alternate screen and raw mode.
    drop(terminal);
    drop(guard);
    result
}

/// The main loop: draw, answer version-probe, migration-preview and
/// connection-summary requests, poll the live task, then wait for keys.
async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    ui: &mut UiState,
) -> Result<(), ToolError> {
    let mut running: Option<LiveTask> = None;
    loop {
        terminal
            .draw(|frame| views::draw(frame, ui))
            .map_err(|e| ToolError::Other(format!("cannot draw the TUI: {e}")))?;

        // The preview screen may ask for a tolerant schema-version probe;
        // the loop owns all I/O and reports back via an event.
        if let Some(dirs) = ui.take_pending_scan() {
            ui.handle(UiEvent::VersionScanDone(describe_versions(&dirs)));
            continue; // redraw with the warnings before reading keys
        }

        // A guarded migration action is waiting for its preview. The
        // loop resolves it with the same read-only preflight reads as
        // the CLI (config, discovered files, tracker) — no database
        // write happens here, so a cancelled preview performs zero
        // writes — and reports back via an event.
        if let Some(args) = ui.take_pending_migrate_preview() {
            let event = resolve_migrate_preview(args).await;
            ui.handle(UiEvent::MigratePreview(event));
            continue; // redraw the confirm (or result) screen before keys
        }

        // A project overview is waiting to be built. Strictly
        // read-only: the tracking tables are probed, never created, so
        // opening a project performs zero database writes.
        if let Some(project) = ui.take_pending_project() {
            let event = project_view(&project)
                .await
                .map_err(|error| error.to_string());
            ui.handle(UiEvent::ProjectOpened(event));
            continue; // redraw the project screen before keys
        }

        // A project action is waiting for its read-only version
        // preview (`preview_to_version`: no writes, no schema
        // creation).
        if let Some((project, action)) = ui.take_pending_version_preview() {
            let event = resolve_version_preview(&project, &action).await;
            ui.handle(UiEvent::VersionPreviewed(event));
            continue; // redraw the plan review before keys
        }

        // Resolve the display-only connection summary before reading any
        // key, so the confirm screen is only ever answered after the
        // target server/database is shown. Parse only: this never opens a
        // database connection and never touches the password.
        if ui.take_pending_connection() {
            ui.handle(UiEvent::ConnectionSummary(describe_connection()));
            continue;
        }

        // A live task may have finished while we waited for keys.
        let done = running.as_mut().and_then(|task| task.poll_done());
        if let Some(event) = done {
            ui.handle(event);
            running = None;
            continue;
        }

        if !event::poll(Duration::from_millis(250))? {
            ui.handle(UiEvent::Tick);
            continue;
        }

        let Some(event) = translate(event::read()?) else {
            continue;
        };

        match ui.handle(event) {
            UiAction::Quit => {
                // Never leave a live task running against the restored
                // terminal: its output would land on the user's shell.
                if let Some(task) = running.take() {
                    task.abort();
                }
                return Ok(());
            }
            UiAction::RunOffline(command) => {
                let outcome = run_offline(&command);
                ui.handle(UiEvent::ActionFinished(outcome));
            }
            UiAction::RunBackup(args) => {
                running = Some(LiveTask::spawn_backup(args));
            }
            UiAction::RunRestore(args) => {
                running = Some(LiveTask::spawn_restore(args));
            }
            UiAction::RunMigrate(args) => {
                running = Some(LiveTask::spawn_migrate(args));
            }
            UiAction::RunRange(preview) => {
                running = Some(LiveTask::spawn_range(preview));
            }
            UiAction::CancelLive => {
                if let Some(task) = running.take() {
                    // Honest cancel: a result that landed before the
                    // abort took effect is reported as-is (complete or
                    // failed); only silence counts as cancelled.
                    ui.handle(task.cancel());
                }
            }
            UiAction::None => {}
        }
    }
}

/// Map a terminal event onto a UI event. Resizes and focus changes are
/// ignored: the next `draw` already repaints everything.
fn translate(event: TerminalEvent) -> Option<UiEvent> {
    match event {
        TerminalEvent::Key(key) => Some(UiEvent::Key(key)),
        _ => None,
    }
}

/// Execute a confirmed offline command by calling `usecases::offline`
/// directly. Returns the message for the result screen.
///
/// The use cases print their own progress lines to stdout; those appear on
/// the alternate screen and are overwritten by the next draw.
fn run_offline(command: &OfflineCommand) -> Result<String, String> {
    let outcome: Result<String, ToolError> = match command {
        OfflineCommand::Parse {
            ddl_dir,
            output,
            db_name,
        } => offline::parse_to_dir(ddl_dir, output, db_name).map(|()| {
            format!(
                "parsed DDL from {} into {}",
                ddl_dir.display(),
                output.display()
            )
        }),
        OfflineCommand::Diff {
            source,
            target,
            output,
            strict,
        } => offline::diff_to_sql(source, target, *strict)
            .and_then(|sql| std::fs::write(output, sql).map_err(ToolError::from))
            .map(|()| {
                format!(
                    "wrote migration ({} -> {}) to {}",
                    source.display(),
                    target.display(),
                    output.display()
                )
            }),
        OfflineCommand::Generate {
            desc_dir,
            template_dir,
            output,
        } => offline::generate_from_dirs(desc_dir, template_dir, output)
            .map(|written| format!("generated {written} files to {}", output.display())),
        OfflineCommand::InitTemplate { output } => offline::init_template(output)
            .map(|()| format!("initialized example template in {}", output.display())),
        OfflineCommand::VersionCheck { source, target } => {
            offline::version_check(source, target).map(|()| "schema versions match".to_string())
        }
        OfflineCommand::PrismaOutput { desc_dir, output } => {
            offline::prisma_from_dir(desc_dir, output).map(|()| {
                format!(
                    "wrote Prisma schema from {} to {}",
                    desc_dir.display(),
                    output.display()
                )
            })
        }
    };
    outcome.map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// live backup / restore execution
// ---------------------------------------------------------------------------

/// A live (database) task spawned on the tokio runtime, plus what the
/// result screen needs to render its outcome.
enum LiveTask {
    Backup {
        handle: JoinHandle<()>,
        rx: Receiver<Result<SnapshotManifest, ToolError>>,
        output: PathBuf,
        skip_data: bool,
        emit_sql: bool,
        /// The run's selection, for the result screen's warnings about
        /// prerequisites outside an explicit selection.
        selector: ObjectSelector,
    },
    Restore {
        handle: JoinHandle<()>,
        rx: Receiver<Result<RestoreReport, ToolError>>,
    },
    /// A confirmed migration command executed by `usecases::migrate`.
    Migrate {
        handle: JoinHandle<()>,
        rx: Receiver<Result<MigrateOutcome, ToolError>>,
    },
    /// A confirmed version-range run executed by
    /// `usecases::migrate::run_to_version`.
    Range {
        handle: JoinHandle<()>,
        rx: Receiver<Result<RangeReport, ToolError>>,
    },
}

impl LiveTask {
    fn spawn_backup(args: BackupArgs) -> Self {
        let output = args.output.clone();
        let skip_data = args.skip_data;
        let emit_sql = args.emit_sql;
        // The form already validated the selection with the same helper;
        // the fallback only guards a programmatic spawn.
        let selector = live::backup_selector(&args).unwrap_or_else(|_| ObjectSelector::all());
        let (tx, rx) = mpsc::channel();
        // The use case prints its own summary lines; the TUI shows the
        // returned manifest on the result screen.
        let handle = tokio::spawn(async move {
            let _ = tx.send(live::run_backup(args).await);
        });
        LiveTask::Backup {
            handle,
            rx,
            output,
            skip_data,
            emit_sql,
            selector,
        }
    }

    fn spawn_restore(args: RestoreArgs) -> Self {
        let strict = args.strict;
        let exclude_tables = args.exclude_tables;
        let desc_dir = args.desc_dir;
        let (tx, rx) = mpsc::channel();
        let handle = tokio::spawn(async move {
            // The TUI form has no worker-count input yet; the default
            // worker limit applies (behavior stays sequential for now).
            let _ = tx.send(
                live::run_restore(
                    &desc_dir,
                    default_jobs(),
                    &RestoreOptions {
                        strict,
                        // The TUI restore form has no --skip-data toggle.
                        load_data: true,
                        exclude_tables,
                    },
                )
                .await,
            );
        });
        LiveTask::Restore { handle, rx }
    }

    fn spawn_migrate(args: MigrateArgs) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = tokio::spawn(async move {
            let _ = tx.send(run_migrate(args).await);
        });
        LiveTask::Migrate { handle, rx }
    }

    fn spawn_range(preview: VersionPreview) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = tokio::spawn(async move {
            let _ = tx.send(run_to_version(&preview).await);
        });
        LiveTask::Range { handle, rx }
    }

    fn abort(&self) {
        match self {
            LiveTask::Backup { handle, .. }
            | LiveTask::Restore { handle, .. }
            | LiveTask::Migrate { handle, .. }
            | LiveTask::Range { handle, .. } => handle.abort(),
        }
    }

    /// Non-blocking check for a finished task; `None` while it runs.
    fn poll_done(&mut self) -> Option<UiEvent> {
        match self {
            LiveTask::Backup {
                rx,
                output,
                skip_data,
                emit_sql,
                selector,
                ..
            } => rx.try_recv().ok().map(|result| {
                UiEvent::BackupDone(backup_outcome(
                    result, output, *skip_data, *emit_sql, selector,
                ))
            }),
            LiveTask::Restore { rx, .. } => rx
                .try_recv()
                .ok()
                .map(|result| UiEvent::RestoreDone(restore_outcome(result))),
            LiveTask::Migrate { rx, .. } => rx
                .try_recv()
                .ok()
                .map(|result| UiEvent::MigrateDone(migrate_outcome(result))),
            LiveTask::Range { rx, .. } => rx
                .try_recv()
                .ok()
                .map(|result| UiEvent::RangeDone(range_outcome(result))),
        }
    }

    /// Abort the task and build the done event. A result that landed
    /// before the abort took effect is reported honestly (complete or
    /// failed); a silent task counts as cancelled. Cancelling a backup
    /// mid-run leaves no manifest behind: `manifest.toml` is published
    /// only after every selected table succeeded (the T2-P3A
    /// guarantee).
    fn cancel(self) -> UiEvent {
        match self {
            LiveTask::Backup {
                handle,
                rx,
                output,
                skip_data,
                emit_sql,
                selector,
            } => {
                handle.abort();
                let outcome = match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => backup_outcome(result, &output, skip_data, emit_sql, &selector),
                    Err(_) => BackupOutcome::Cancelled,
                };
                UiEvent::BackupDone(outcome)
            }
            LiveTask::Restore { handle, rx } => {
                handle.abort();
                let outcome = match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => restore_outcome(result),
                    Err(_) => RestoreOutcome::Cancelled,
                };
                UiEvent::RestoreDone(outcome)
            }
            LiveTask::Migrate { handle, rx } => {
                handle.abort();
                // Honest cancel, like backup/restore: a result that
                // landed before the abort took effect is reported as-is.
                let outcome = match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => migrate_outcome(result),
                    Err(_) => MigrateOutcome::Cancelled,
                };
                UiEvent::MigrateDone(outcome)
            }
            LiveTask::Range { handle, rx } => {
                handle.abort();
                // Honest cancel, like the other live tasks: a result
                // that landed before the abort took effect is
                // reported as-is; only silence counts as cancelled.
                let outcome = match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => range_outcome(result),
                    Err(_) => RangeOutcome::Cancelled,
                };
                UiEvent::RangeDone(outcome)
            }
        }
    }
}

/// Translate a finished backup result into the result-screen outcome.
fn backup_outcome(
    result: Result<SnapshotManifest, ToolError>,
    output: &Path,
    skip_data: bool,
    emit_sql: bool,
    selector: &ObjectSelector,
) -> BackupOutcome {
    match result {
        Ok(manifest) => BackupOutcome::Complete(BackupSuccess {
            manifest_path: (!skip_data).then(|| output.join("manifest.toml")),
            tables: manifest
                .tables
                .iter()
                .map(|t| (t.table.clone(), mode_label(&t.mode), t.row_count))
                .collect(),
            warnings: backup_warnings(output, emit_sql, selector),
        }),
        Err(error) => BackupOutcome::Failed(error.to_string()),
    }
}

/// The warnings of a finished backup run: prerequisites outside an
/// explicit selection — recomputed from the published tree, the same
/// report the run itself printed through its progress warnings — plus
/// the formatter fallbacks when SQL sidecars were written.
fn backup_warnings(output: &Path, emit_sql: bool, selector: &ObjectSelector) -> Vec<String> {
    let mut warnings = Vec::new();
    let (include, exclude) = selector.patterns();
    if !include.is_empty() || !exclude.is_empty() {
        warnings.extend(missing_prerequisite_warnings(output, selector));
    }
    if emit_sql {
        warnings.extend(formatter_fallback_warnings(output).unwrap_or_default());
    }
    warnings
}

/// Prerequisites of the selection the published tree does not cover,
/// derived with the run's own `select_description_set` report.
fn missing_prerequisite_warnings(output: &Path, selector: &ObjectSelector) -> Vec<String> {
    let Ok(set) = read_description(output) else {
        return Vec::new();
    };
    select_description_set(&set, selector)
        .missing_prerequisites
        .iter()
        .map(|m| {
            format!(
                "{} requires {} (outside the selection)",
                m.object, m.requires
            )
        })
        .collect()
}

/// Translate a finished restore result into the result-screen outcome.
fn restore_outcome(result: Result<RestoreReport, ToolError>) -> RestoreOutcome {
    match result {
        Ok(report) => RestoreOutcome::Complete {
            created: report.created,
            failed: report.failed,
        },
        Err(error) => RestoreOutcome::Failed(error.to_string()),
    }
}

/// Translate a finished migration task into the result-screen outcome.
fn migrate_outcome(result: Result<MigrateOutcome, ToolError>) -> MigrateOutcome {
    match result {
        Ok(outcome) => outcome,
        Err(error) => MigrateOutcome::Failed(error.to_string()),
    }
}

/// Translate a finished version-range run into the result-screen
/// outcome.
fn range_outcome(result: Result<RangeReport, ToolError>) -> RangeOutcome {
    match result {
        Ok(report) => RangeOutcome::Done(report),
        Err(error) => RangeOutcome::Failed(error.to_string()),
    }
}

fn mode_label(mode: &SnapshotMode) -> &'static str {
    match mode {
        SnapshotMode::Complete => "complete",
        SnapshotMode::Partial => "partial",
    }
}

// ---------------------------------------------------------------------------
// migration execution
// ---------------------------------------------------------------------------

/// Execute a confirmed migration command by calling `usecases::migrate`
/// directly (never a subprocess) with the same preflight as the CLI.
/// Only the guarded confirm screen (or a read-only/file-only form) can
/// produce the [`UiAction::RunMigrate`] that reaches this function.
async fn run_migrate(args: MigrateArgs) -> Result<MigrateOutcome, ToolError> {
    match args {
        MigrateArgs::Init { project, force } => run_init(InitArgs { project, force })
            .map(|()| MigrateOutcome::Done("initialized the migration project".into())),
        MigrateArgs::New {
            project,
            name,
            author,
            from_source,
            from_target,
        } => run_new(NewArgs {
            project,
            name,
            author,
            from_source,
            from_target,
            // The TUI form has no blank toggle yet (T7-P7B owns the UI).
            blank: false,
        })
        .map(MigrateOutcome::New),
        MigrateArgs::Up {
            project,
            continue_on_error,
        } => run_up(UpArgs {
            project,
            continue_on_error,
        })
        .await
        .map(|()| MigrateOutcome::Done("migrations applied".into())),
        MigrateArgs::Rollback { project, steps } | MigrateArgs::Down { project, steps } => {
            run_down(DownArgs { project, steps })
                .await
                .map(|()| MigrateOutcome::Done("rollback complete".into()))
        }
        MigrateArgs::Status { project } => status_view(&project).await.map(MigrateOutcome::Status),
        MigrateArgs::Load { project, schema } => run_load(LoadArgs { project, schema })
            .await
            .map(|()| MigrateOutcome::Done("baseline loaded".into())),
        MigrateArgs::History { project } => {
            history_view(&project).await.map(MigrateOutcome::History)
        }
        MigrateArgs::Datasync {
            source,
            target,
            output,
            project,
            table_prefix,
            exclude_tables,
        } => run_datasync(DatasyncArgs {
            source,
            target,
            output,
            project,
            table_prefix,
            exclude_tables,
            // The TUI form has no worker-count input yet.
            jobs: default_jobs(),
        })
        .map(|()| MigrateOutcome::Done("data sync bundle(s) written".into())),
        MigrateArgs::ConvertCsv {
            source_csv,
            table,
            dest,
            confirm_complete,
        } => run_convert_csv(ConvertCsvArgs {
            source_csv,
            table,
            dest,
            confirm_complete,
        })
        .map(|()| MigrateOutcome::Done("legacy CSV converted to complete Parquet".into())),
    }
}

// ---------------------------------------------------------------------------
// guarded-migration preview resolution
// ---------------------------------------------------------------------------

/// Which side of the guard a previewed migration is on: up inserts /
/// updates / soft-deletes; down restores before images and marks
/// up-inserted keys deleted; load only stamps tracker rows.
#[derive(Clone, Copy)]
enum PreviewDirection {
    Up,
    Down,
    Load,
}

/// Resolve the preview of one guarded migration action with the same
/// preflight reads as the CLI (`read_migration_config`,
/// `discover_migrations`, the live tracker). Strictly READ-ONLY: unlike
/// `run_status` the tracking schema is never created here, so a
/// cancelled preview performs zero database writes.
async fn resolve_migrate_preview(args: MigrateArgs) -> Result<MigrationPreview, String> {
    resolve_migrate_preview_inner(args)
        .await
        .map_err(|error| error.to_string())
}

async fn resolve_migrate_preview_inner(args: MigrateArgs) -> Result<MigrationPreview, ToolError> {
    let Some(project) = args.project() else {
        return Err(ToolError::Validation(
            "not a guarded migration action".into(),
        ));
    };
    let project = project.to_path_buf();
    if !project.join("migrate.toml").exists() {
        return Err(ToolError::Validation(format!(
            "no migrate.toml in {}; run `migrate init` first",
            project.display()
        )));
    }
    let cfg = read_migration_config(&project)?;
    let files = discover_migrations(&project.join(&cfg.migrations_dir))?;
    let (applied, tracker_note) = tracker_rows(&project, &cfg).await;
    let mut warnings = tracker_note.into_iter().collect::<Vec<_>>();

    let entries = match &args {
        MigrateArgs::Up { .. } => {
            let statuses = compute_status(&files, &applied);
            statuses
                .iter()
                .filter(|status| status.state == MigrationState::Pending)
                .filter_map(|status| {
                    files
                        .iter()
                        .find(|bundle| file_version_of(bundle) == status.version)
                })
                .map(|bundle| preview_entry(bundle, PreviewDirection::Up))
                .collect::<Vec<_>>()
        }
        MigrateArgs::Rollback { steps, .. } | MigrateArgs::Down { steps, .. } => {
            let mut selected = Vec::new();
            for row in applied.iter().rev().take(*steps as usize) {
                let Some(bundle) = files.iter().find(|b| file_version_of(b) == row.version) else {
                    return Err(ToolError::Validation(format!(
                        "applied migration {} ({}) has no file on disk; cannot roll back",
                        row.version, row.name
                    )));
                };
                selected.push(preview_entry(bundle, PreviewDirection::Down));
            }
            selected
        }
        MigrateArgs::Load { .. } => files
            .iter()
            .filter(|bundle| bundle.sidecars.is_empty())
            .filter(|bundle| {
                !applied
                    .iter()
                    .any(|row| row.version == file_version_of(bundle))
            })
            .map(|bundle| preview_entry(bundle, PreviewDirection::Load))
            .collect::<Vec<_>>(),
        _ => {
            return Err(ToolError::Validation(
                "not a guarded migration action".into(),
            ));
        }
    };

    // Load never stamps data bundles (their data was never loaded).
    if matches!(args, MigrateArgs::Load { .. }) {
        let bundles = files.iter().filter(|b| !b.sidecars.is_empty()).count();
        if bundles > 0 {
            warnings.push(format!(
                "{bundles} data bundle(s) stay pending (their data was never loaded; \
                 run `migrate up`)"
            ));
        }
    }

    Ok(MigrationPreview {
        args,
        entries,
        warnings,
    })
}

/// Read the applied tracker rows WITHOUT creating anything: a missing
/// tracking table (or no configured database) is a preview warning, not
/// an error — the confirmed run creates the table exactly like the CLI.
/// A configured `[database.target]` is honored with no fallback; its
/// failures are preview warnings, never credentials.
async fn tracker_rows(
    project: &Path,
    cfg: &MigrationConfig,
) -> (Vec<AppliedMigration>, Option<String>) {
    match cfg.databases.target.as_deref() {
        Some(_) => match project_target_session(project, cfg).await {
            Ok((mut session, _)) => match read_applied(&mut session, cfg).await {
                Ok(rows) => (rows, None),
                Err(_) => (
                    Vec::new(),
                    Some(
                        "tracker table not present yet; it will be created by the confirmed \
                         run"
                        .to_string(),
                    ),
                ),
            },
            Err(error) => (
                Vec::new(),
                Some(format!(
                    "tracker state unavailable: {error}; the confirmed run will fail if \
                     the database is unreachable"
                )),
            ),
        },
        None => {
            if !connection_configured() {
                return (
                    Vec::new(),
                    Some(
                        "no DATABASE_CONNECTION; tracker state unavailable (the confirmed \
                         run needs it)"
                            .to_string(),
                    ),
                );
            }
            match session_from_env(None).await {
                Ok((mut session, _)) => match read_applied(&mut session, cfg).await {
                    Ok(rows) => (rows, None),
                    Err(_) => (
                        Vec::new(),
                        Some(
                            "tracker table not present yet; it will be created by the \
                             confirmed run"
                                .to_string(),
                        ),
                    ),
                },
                Err(error) => (
                    Vec::new(),
                    Some(format!(
                        "tracker state unavailable: {error}; the confirmed run will fail \
                         if the database is unreachable"
                    )),
                ),
            }
        }
    }
}

/// Version stamp of a bundle's file name (`YYYYMMDD_HHMMSS`).
fn file_version_of(bundle: &MigrationBundle) -> String {
    bundle
        .sql_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_migration_filename)
        .map(|(version, _)| version)
        .unwrap_or_default()
}

/// Best-effort preview facts for one migration file: version, author,
/// kind, rollback class and row counts. Presentation only — the
/// authoritative validation is `read_migration` (already run by
/// discovery) and the runner preflight; this helper just re-reads the
/// header and the bundle manifest.
fn preview_entry(bundle: &MigrationBundle, direction: PreviewDirection) -> MigrationPreviewEntry {
    let (version, name) = bundle
        .sql_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_migration_filename)
        .map(|(version, slug)| (version, Some(slug.to_string())))
        .unwrap_or_default();

    let text = std::fs::read_to_string(&bundle.sql_path).unwrap_or_default();
    let author = header_value(&text, "author").unwrap_or_else(|| "-".to_string());
    let kind = header_value(&text, "kind")
        .and_then(|token| MigrationKind::parse(&token).ok())
        .unwrap_or(MigrationKind::Schema);
    // A format-2 bundle declares its rollback class in the validated
    // header; a legacy/authored file claims reversibility only through
    // a non-empty down section (the `migrate new` template stamps free
    // text into the rollback comment, so the class must be derived
    // from the file contents, never from that note).
    let rollback = if header_value(&text, "migration-format").as_deref() == Some("2") {
        header_value(&text, "rollback")
            .and_then(|token| RollbackKind::parse(&token).ok())
            .unwrap_or(RollbackKind::Irreversible)
    } else if bundle.down_sql.is_some() {
        RollbackKind::Exact
    } else {
        RollbackKind::Irreversible
    };

    let (inserts, updates, soft_deletes) = bundle_counts(bundle, direction).unwrap_or((0, 0, 0));
    MigrationPreviewEntry {
        version,
        name,
        author,
        kind,
        rollback,
        inserts,
        updates,
        soft_deletes,
    }
}

/// Tolerant presentation-only header lookup: the first
/// `-- <key>: <value>` comment before the `-- migrate:up` marker. Never
/// fails; the file was already fully validated by `discover_migrations`.
fn header_value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .take_while(|line| !line.contains("-- migrate:up"))
        .find_map(|line| {
            let rest = line.trim().strip_prefix("--")?.trim();
            let (k, value) = rest.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(key)
                .then(|| value.trim().to_string())
        })
}

/// Row counts derived from the bundle manifest (presentation only; the
/// runner stages and counts the rows authoritatively). Counts come from
/// the manifest's role tags, summing every part file of a stream
/// (version-1 manifests without roles fall back to the documented
/// positional order: upserts, removed_keys, before): every Update keeps
/// one before image, every SoftDelete keeps a before image AND a
/// removed-keys row, so updates = before − removed and inserts =
/// upserts − updates.
fn bundle_counts(bundle: &MigrationBundle, direction: PreviewDirection) -> Option<(u64, u64, u64)> {
    if bundle.sidecars.is_empty() {
        return Some((0, 0, 0));
    }
    let manifest_path = bundle.sidecars.first()?.parent()?.join("manifest.toml");
    let manifest: BundleManifest =
        toml::from_str(&std::fs::read_to_string(manifest_path).ok()?).ok()?;
    let upserts = manifest.role_row_count(BundleRole::Upserts);
    let removed = manifest.role_row_count(BundleRole::RemovedKeys);
    let before = manifest.role_row_count(BundleRole::Before);
    let updates = before.saturating_sub(removed);
    Some(match direction {
        PreviewDirection::Up => (upserts.saturating_sub(updates), updates, removed),
        PreviewDirection::Down => (0, updates, upserts.saturating_sub(updates)),
        PreviewDirection::Load => (0, 0, 0),
    })
}

// ---------------------------------------------------------------------------
// migration status / history views
// ---------------------------------------------------------------------------

/// Build the status screen's view with the same preflight reads as
/// `migrate status`: config, discovered files, live tracker. Works
/// without a configured database, which leaves a note instead (the
/// smoke-test contract).
async fn status_view(project: &Path) -> Result<StatusView, ToolError> {
    let cfg = read_migration_config(project)?;
    let files = discover_migrations(&project.join(&cfg.migrations_dir))?;
    let (applied, note) = match cfg.databases.target.as_deref() {
        Some(_) => {
            let (mut session, _) = project_target_session(project, &cfg).await?;
            ensure_tracking_schema(&mut session, &cfg).await?;
            (read_applied(&mut session, &cfg).await?, None)
        }
        None if !connection_configured() => (
            Vec::new(),
            Some(
                "no DATABASE_CONNECTION; listing migration files without tracker \
                 state"
                    .to_string(),
            ),
        ),
        None => {
            let (mut session, _) = session_from_env(None).await?;
            ensure_tracking_schema(&mut session, &cfg).await?;
            (read_applied(&mut session, &cfg).await?, None)
        }
    };
    let statuses = compute_status(&files, &applied);
    let mut rows = Vec::new();
    let mut applied_n = 0usize;
    let mut pending = 0usize;
    let mut drifted = 0usize;
    let mut missing = 0usize;
    for status in statuses {
        match status.state {
            MigrationState::Applied => applied_n += 1,
            MigrationState::Pending => pending += 1,
            MigrationState::Drifted => drifted += 1,
            MigrationState::Missing => missing += 1,
        }
        rows.push(StatusRow {
            version: status.version,
            name: status.name,
            state: status.state.into(),
        });
    }
    Ok(StatusView {
        rows,
        applied: applied_n,
        pending,
        drifted,
        missing,
        note,
    })
}

/// Build the history screen's view: the append-only DB history rows plus
/// every local diagnostic file whose run id has no DB row — the
/// history row is written after the run, so a run that failed before
/// its history insert stays visible locally.
async fn history_view(project: &Path) -> Result<HistoryView, ToolError> {
    let cfg = read_migration_config(project)?;
    let (mut session, _) = project_target_session(project, &cfg).await?;
    ensure_tracking_schema(&mut session, &cfg).await?;
    let rows = read_history(&mut session, &cfg).await?;
    let mut view = HistoryView::default();
    view.rows = history_row_views(project, &rows);

    let diagnostics_dir = project.join(DIAGNOSTICS_DIR);
    if let Ok(entries) = std::fs::read_dir(&diagnostics_dir) {
        for entry in entries.flatten() {
            if let Some(run_id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                && !rows.iter().any(|row| row.run_id == run_id)
            {
                view.local_only
                    .push(format!("local diagnostic only: _diagnostics/{run_id}.json"));
            }
        }
    }
    view.local_only.sort();
    Ok(view)
}

// ---------------------------------------------------------------------------
// project view (T7-P7B)
// ---------------------------------------------------------------------------

/// The `HistoryRowView` mapping shared by the history screen and the
/// project overview's DB pane: one view row per DB row, plus the
/// local diagnostic file of every failed run that has one.
fn history_row_views(project: &Path, rows: &[HistoryRow]) -> Vec<HistoryRowView> {
    let diagnostics_dir = project.join(DIAGNOSTICS_DIR);
    rows.iter()
        .map(|row| {
            let diagnostic = (row.outcome == "failed")
                .then(|| {
                    let path = diagnostics_dir.join(format!("{}.json", row.run_id));
                    path.exists().then(|| path.display().to_string())
                })
                .flatten();
            HistoryRowView {
                run_id: row.run_id.clone(),
                version: row.version.clone(),
                direction: row.direction.clone(),
                outcome: row.outcome.clone(),
                author: row.author.clone(),
                finished_at: row.finished_at.clone(),
                inserted: row.inserted,
                updated: row.updated,
                soft_deleted: row.soft_deleted,
                diagnostic,
            }
        })
        .collect()
}

/// Build the read-only project overview: files with lifecycle state,
/// the local generation log and the DB execution history. STRICTLY
/// read-only: the tracking tables are probed with `OBJECT_ID`, never
/// created (a reachable target without them is a fresh target), so
/// opening a project performs zero database writes - and an
/// unreachable target never reads as "all pending" (every file stays
/// `Unknown`).
async fn project_view(project: &Path) -> Result<ProjectView, ToolError> {
    let cfg = read_migration_config(project)?;
    let files = discover_migrations(&project.join(&cfg.migrations_dir))?;
    let (records, unreadable) = read_generation_log(project);
    let generation = records
        .iter()
        .map(|rec| GenerationRowView {
            run_id: rec.run_id.clone(),
            started_at: rec.started_at.clone(),
            finished_at: rec.finished_at.clone(),
            version: rec.version.clone(),
            slug: rec.slug.clone(),
            mode: rec.mode.clone(),
            outcome: rec.outcome.clone(),
            changes: rec.changes,
            failures: rec.failures,
            artifacts: rec.artifacts.clone(),
        })
        .collect();
    let warnings: Vec<String> = unreadable
        .iter()
        .map(|name| format!("unreadable generation record: {name}"))
        .collect();

    // The DB pane, read-only: probe first (never ensure), so a fresh
    // target stays fresh and an unreachable one reports the reason.
    let (mut session, label) = match project_target_session(project, &cfg).await {
        Ok(pair) => pair,
        Err(error) => {
            return Ok(offline_project_view(
                &files,
                generation,
                warnings,
                None,
                error.to_string(),
            ));
        }
    };
    let tracking = format!("{}.{}", cfg.tracking_schema, cfg.tracking_table);
    let exists = match session
        .query(
            "SELECT OBJECT_ID(@P1) AS tracker_id",
            &[DbValue::Text(tracking)],
        )
        .await
    {
        Ok(rows) => rows
            .first()
            .and_then(|row| row.get("tracker_id"))
            .is_some_and(|value| !matches!(value, DbValue::Null)),
        Err(error) => {
            return Ok(offline_project_view(
                &files,
                generation,
                warnings,
                Some(label),
                error.to_string(),
            ));
        }
    };
    if !exists {
        // Fresh target: reachable, nothing applied - every discovered
        // file is legitimately pending.
        return Ok(ProjectView {
            files: tracked_rows(&files, &[]),
            generation,
            db_history: DbHistoryState::FreshTarget,
            target_label: Some(label),
            warnings,
        });
    }
    match read_applied(&mut session, &cfg).await {
        Ok(applied) => {
            let files = tracked_rows(&files, &applied);
            let db_history = match read_history(&mut session, &cfg).await {
                Ok(rows) => DbHistoryState::Rows(history_row_views(project, &rows)),
                Err(error) => DbHistoryState::Unavailable(error.to_string()),
            };
            Ok(ProjectView {
                files,
                generation,
                db_history,
                target_label: Some(label),
                warnings,
            })
        }
        Err(error) => Ok(offline_project_view(
            &files,
            generation,
            warnings,
            Some(label),
            error.to_string(),
        )),
    }
}

/// The project view of a target whose DB state could not be read:
/// every file `Unknown` (never pending), the DB pane unavailable with
/// the reason.
fn offline_project_view(
    files: &[MigrationBundle],
    generation: Vec<GenerationRowView>,
    warnings: Vec<String>,
    target_label: Option<String>,
    reason: String,
) -> ProjectView {
    ProjectView {
        files: file_rows(files, FileState::Unknown),
        generation,
        db_history: DbHistoryState::Unavailable(reason),
        target_label,
        warnings,
    }
}

/// Status rows from `compute_status`, mapped onto the TUI's
/// `FileState`.
fn tracked_rows(files: &[MigrationBundle], applied: &[AppliedMigration]) -> Vec<StatusRow> {
    compute_status(files, applied)
        .into_iter()
        .map(|status| StatusRow {
            version: status.version,
            name: status.name,
            state: status.state.into(),
        })
        .collect()
}

/// File rows with one fixed state: every file `Unknown` while the
/// tracker cannot be read (an offline target must never read as "all
/// pending").
fn file_rows(files: &[MigrationBundle], state: FileState) -> Vec<StatusRow> {
    files
        .iter()
        .filter_map(|bundle| {
            bundle
                .sql_path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(parse_migration_filename)
                .map(|(version, slug)| StatusRow {
                    version,
                    name: Some(slug),
                    state,
                })
        })
        .collect()
}

/// Resolve the read-only version preview of one project action: the
/// same `preview_to_version` the CLI uses (the tracker is probed
/// read-only; no writes, no schema creation). `RevertAll` plans the
/// baseline target.
async fn resolve_version_preview(
    project: &Path,
    action: &ProjectAction,
) -> Result<VersionPreview, String> {
    let target = match action {
        ProjectAction::ApplyThrough(version) => VersionTarget::Through(version.clone()),
        ProjectAction::RevertTo(version) => VersionTarget::RevertTo(version.clone()),
        ProjectAction::RevertAll => VersionTarget::Baseline,
    };
    preview_to_version(project, target)
        .await
        .map_err(|error| error.to_string())
}

/// The formatter fallback warnings `run_backup` prints to stderr: the
/// single formatting boundary (`format_sql_or_original`) is re-asked the
/// same question (same raw bodies, same engine, read back from the
/// description tree the backup just wrote), which reproduces exactly the
/// warnings the run itself produced. Presentation only; a cleaner API
/// would return the warnings from `run_backup`.
fn formatter_fallback_warnings(output: &Path) -> Result<Vec<String>, ToolError> {
    let set = read_description(output)?;
    let engine = set.engine()?;
    let mut warnings = Vec::new();
    let objects = set
        .views
        .iter()
        .map(|v| (v.schema.as_str(), v.name.as_str(), v.body.as_str()))
        .chain(
            set.procedures
                .iter()
                .map(|p| (p.schema.as_str(), p.name.as_str(), p.body.as_str())),
        )
        .chain(
            set.functions
                .iter()
                .map(|f| (f.schema.as_str(), f.name.as_str(), f.body.as_str())),
        );
    for (schema, name, body) in objects {
        if format_sql_or_original(body, &engine)?.warning.is_some() {
            warnings.push(format!("original SQL exported for {schema}.{name}"));
        }
    }
    Ok(warnings)
}

/// Resolve the connection summary shown on the confirm/progress screens.
///
/// Display only: the connection string is parsed, never connected to, and
/// `ConnectionSummary` has no password field, so no secret can be
/// rendered. `from_connection_string` errors never echo the string. The
/// lenient `.env` fallback of `usecases::live` is deliberately not
/// duplicated: if the variable cannot be resolved here, the run itself
/// reports the precise error through `usecases::live`.
fn describe_connection() -> Result<ConnectionSummary, String> {
    let _ = dotenvy::dotenv(); // best-effort, like the live path
    let value = std::env::var("DATABASE_CONNECTION")
        .map_err(|_| "DATABASE_CONNECTION is not set (export it or add it to .env)".to_string())?;
    let cfg = SqlServerConfig::from_connection_string(&value).map_err(|error| error.to_string())?;
    Ok(ConnectionSummary {
        server: cfg.host,
        port: cfg.port,
        database: cfg.database,
    })
}

/// One preview line per directory: its schema version, or a warning when
/// the version is unknown or drifted from the current tool version.
///
/// Presentation only — the actual version policy is enforced inside
/// `usecases::offline` when the command runs.
fn describe_versions(dirs: &[PathBuf]) -> Vec<String> {
    dirs.iter()
        .map(|dir| match read_schema_version(dir) {
            Some(version) if version == DESCRIPTION_SCHEMA_VERSION as i64 => {
                format!("{}: schema version {version} (current)", dir.display())
            }
            Some(version) => format!(
                "warning: {}: schema version {version} does not match the current tool schema \
                 version {DESCRIPTION_SCHEMA_VERSION}; the command may refuse the directory",
                dir.display()
            ),
            None => format!(
                "warning: {}: schema version unknown (no readable meta.toml); the command may \
                 refuse the directory",
                dir.display()
            ),
        })
        .collect()
}

/// Tolerantly read a description directory's schema version from its
/// `meta.toml` (missing or unreadable files yield no version).
fn read_schema_version(dir: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(dir.join("meta.toml")).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    value.get("schema_version")?.as_integer()
}

/// RAII guard over raw mode and the alternate screen.
///
/// `Drop` restores the terminal unconditionally — on the normal path, on
/// errors and while a panic unwinds — so a crashing or erroring TUI can
/// never leave the user's terminal in raw mode inside the alternate screen
/// buffer.
struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn new() -> Result<Self, ToolError> {
        term::enable_raw_mode()?;
        if let Err(error) = execute!(std::io::stdout(), EnterAlternateScreen, cursor::Hide) {
            // Never leave raw mode armed behind us.
            let _ = term::disable_raw_mode();
            return Err(error.into());
        }
        Ok(Self { active: true })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = term::disable_raw_mode();
            let _ = execute!(std::io::stdout(), LeaveAlternateScreen, cursor::Show);
        }
    }
}
