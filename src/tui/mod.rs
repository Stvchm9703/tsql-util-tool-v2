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

use crate::data::{SnapshotManifest, SnapshotMode};
use crate::db::SqlServerConfig;
use crate::description::{DESCRIPTION_SCHEMA_VERSION, read_description};
use crate::error::ToolError;
use crate::restore::RestoreReport;
use crate::sql::format::format_sql_or_original;
use crate::usecases::live::{self, BackupArgs};
use crate::usecases::offline;
use state::{
    BackupOutcome, BackupSuccess, ConnectionSummary, OfflineCommand, RestoreArgs, RestoreOutcome,
    UiAction, UiEvent, UiState,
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
    let result = event_loop(&mut terminal, &mut ui);

    // Drop order matters: the backend must release stdout before the
    // guard leaves the alternate screen and raw mode.
    drop(terminal);
    drop(guard);
    result
}

/// The main loop: draw, answer version-probe and connection-summary
/// requests, poll the live task, then wait for keys.
fn event_loop(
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
    },
    Restore {
        handle: JoinHandle<()>,
        rx: Receiver<Result<RestoreReport, ToolError>>,
    },
}

impl LiveTask {
    fn spawn_backup(args: BackupArgs) -> Self {
        let output = args.output.clone();
        let skip_data = args.skip_data;
        let emit_sql = args.emit_sql;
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
        }
    }

    fn spawn_restore(args: RestoreArgs) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = tokio::spawn(async move {
            let _ = tx.send(live::run_restore(&args.desc_dir, args.strict).await);
        });
        LiveTask::Restore { handle, rx }
    }

    fn abort(&self) {
        match self {
            LiveTask::Backup { handle, .. } | LiveTask::Restore { handle, .. } => handle.abort(),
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
                ..
            } => rx.try_recv().ok().map(|result| {
                UiEvent::BackupDone(backup_outcome(result, output, *skip_data, *emit_sql))
            }),
            LiveTask::Restore { rx, .. } => rx
                .try_recv()
                .ok()
                .map(|result| UiEvent::RestoreDone(restore_outcome(result))),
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
            } => {
                handle.abort();
                let outcome = match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => backup_outcome(result, &output, skip_data, emit_sql),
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
        }
    }
}

/// Translate a finished backup result into the result-screen outcome.
fn backup_outcome(
    result: Result<SnapshotManifest, ToolError>,
    output: &Path,
    skip_data: bool,
    emit_sql: bool,
) -> BackupOutcome {
    match result {
        Ok(manifest) => BackupOutcome::Complete(BackupSuccess {
            manifest_path: (!skip_data).then(|| output.join("manifest.toml")),
            tables: manifest
                .tables
                .iter()
                .map(|t| (t.table.clone(), mode_label(&t.mode), t.row_count))
                .collect(),
            warnings: if emit_sql {
                formatter_fallback_warnings(output).unwrap_or_default()
            } else {
                Vec::new()
            },
        }),
        Err(error) => BackupOutcome::Failed(error.to_string()),
    }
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

fn mode_label(mode: &SnapshotMode) -> &'static str {
    match mode {
        SnapshotMode::Complete => "complete",
        SnapshotMode::Partial => "partial",
    }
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
