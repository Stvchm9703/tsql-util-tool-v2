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

/// The exact main-menu entries required by the task spec. `Backup`,
/// `Restore`, `Datasync` and `Migrations` are placeholders filled in by
/// later TUI tasks.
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

/// Which offline command an input form collects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormKind {
    Parse,
    Diff,
    Generate,
    InitTemplate,
    VersionCheck,
    PrismaOutput,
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

    /// The screen to draw.
    pub(crate) fn screen(&self) -> &Screen {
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
            KeyCode::Enter => match build_preview(kind, &values, base) {
                Ok(preview) => (preview, UiAction::None),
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
            },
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
    }
}

/// Open whatever the highlighted menu entry selects.
fn select_menu_item(selected: usize) -> (Screen, UiAction) {
    let (item, label) = MENU_ITEMS[selected];
    match item {
        MenuItem::Quit => (Screen::Menu { selected }, UiAction::Quit),
        MenuItem::Parse => open_form(FormKind::Parse),
        MenuItem::Diff => open_form(FormKind::Diff),
        MenuItem::Generate => open_form(FormKind::Generate),
        MenuItem::InitTemplate => open_form(FormKind::InitTemplate),
        MenuItem::VersionCheck => open_form(FormKind::VersionCheck),
        MenuItem::PrismaOutput => open_form(FormKind::PrismaOutput),
        MenuItem::Backup | MenuItem::Restore | MenuItem::Datasync | MenuItem::Migrations => {
            (Screen::Placeholder { name: label }, UiAction::None)
        }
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
    fn live_menu_entries_are_placeholders() {
        for (offset, name) in [
            (6usize, "Backup"),
            (7, "Restore"),
            (8, "Datasync"),
            (9, "Migrations"),
        ] {
            let mut ui = UiState::new(Path::new(BASE));
            for _ in 0..offset {
                ui.handle(press(KeyCode::Down));
            }
            ui.handle(press(KeyCode::Enter));
            match ui.screen() {
                Screen::Placeholder { name: shown } => assert_eq!(*shown, name),
                other => panic!("expected a placeholder, got {other:?}"),
            }
            // Any key returns to the menu.
            ui.handle(press(KeyCode::Char('x')));
            assert!(matches!(ui.screen(), Screen::Menu { .. }));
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
}
