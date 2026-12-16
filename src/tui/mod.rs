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
use std::time::Duration;

use crossterm::event::{self, Event as TerminalEvent};
use crossterm::terminal::{self as term, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute};
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::description::DESCRIPTION_SCHEMA_VERSION;
use crate::error::ToolError;
use crate::usecases::offline;
use state::{OfflineCommand, UiAction, UiEvent, UiState};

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

/// The main loop: draw, answer version-probe requests, then wait for keys.
fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    ui: &mut UiState,
) -> Result<(), ToolError> {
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

        if !event::poll(Duration::from_millis(250))? {
            ui.handle(UiEvent::Tick);
            continue;
        }

        let Some(event) = translate(event::read()?) else {
            continue;
        };

        match ui.handle(event) {
            UiAction::Quit => return Ok(()),
            UiAction::RunOffline(command) => {
                let outcome = run_offline(&command);
                ui.handle(UiEvent::ActionFinished(outcome));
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
