//! T4-P4A contract tests: the TUI migration workflows' guarded state
//! machine, driven headlessly (no terminal, no real database).
//!
//! The guarded-mutation logic is exercised through a fake
//! `usecases::migrate`: a closure over a write-counting fake database.
//! The only thing that can ever reach the fake is a confirmed
//! [`UiAction::RunMigrate`] released by the confirm screen, so counting
//! its invocations proves the guard: cancelling at the preview performs
//! zero database writes, and a logical down is blocked without its
//! explicit acknowledgement.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use tsql_util_tool_v2::migration::{MigrationKind, RollbackKind};
use tsql_util_tool_v2::tui::state::{
    MigrateArgs, MigrationPreview, MigrationPreviewEntry, Screen, UiAction, UiEvent, UiState,
};

const BASE: &str = r"C:\proj";

/// A key-press event (presses are the only kind the state machine acts on).
fn press(code: KeyCode) -> UiEvent {
    UiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn type_text(ui: &mut UiState, text: &str) {
    for ch in text.chars() {
        ui.handle(press(KeyCode::Char(ch)));
    }
}

/// The fake `usecases::migrate`: the TUI event loop only calls it with a
/// confirmed `RunMigrate` action, so counting invocations is counting
/// would-be database writes.
#[derive(Default)]
struct FakeDb {
    writes: usize,
}

impl FakeDb {
    fn writes(&self) -> usize {
        self.writes
    }
}

/// The fake execution side of the guard: exactly what the event loop
/// does with the returned action, minus the real database.
fn apply_confirmed(fake_db: &mut FakeDb, action: UiAction) {
    if let UiAction::RunMigrate(_) = action {
        fake_db.writes += 1;
    }
}

fn up_preview() -> MigrationPreview {
    MigrationPreview {
        args: MigrateArgs::Up {
            project: PathBuf::from(BASE),
            continue_on_error: false,
        },
        entries: vec![MigrationPreviewEntry {
            version: "20261216_120000".to_string(),
            name: Some("add_gizmo".to_string()),
            author: "op".to_string(),
            kind: MigrationKind::Data,
            rollback: RollbackKind::Logical,
            inserts: 3,
            updates: 2,
            soft_deletes: 1,
        }],
        warnings: Vec::new(),
    }
}

fn logical_down_preview() -> MigrationPreview {
    MigrationPreview {
        args: MigrateArgs::Down {
            project: PathBuf::from(BASE),
            steps: 1,
        },
        entries: vec![MigrationPreviewEntry {
            version: "20261216_120000".to_string(),
            name: Some("add_gizmo".to_string()),
            author: "op".to_string(),
            kind: MigrationKind::Data,
            rollback: RollbackKind::Logical,
            inserts: 0,
            updates: 2,
            soft_deletes: 3,
        }],
        warnings: Vec::new(),
    }
}

/// Drive the UI onto the migration confirm screen for `up`: main menu ->
/// Migrations -> `up` -> project form -> the loop's preview event.
fn up_at_confirm() -> UiState {
    let mut ui = UiState::new(Path::new(BASE));
    for _ in 0..9 {
        ui.handle(press(KeyCode::Down)); // onto "Migrations"
    }
    ui.handle(press(KeyCode::Enter));
    for _ in 0..2 {
        ui.handle(press(KeyCode::Down)); // onto "up"
    }
    ui.handle(press(KeyCode::Enter));
    type_text(&mut ui, "proj");
    ui.handle(press(KeyCode::Enter)); // -> the loop resolves the preview
    ui.handle(UiEvent::MigratePreview(Ok(up_preview())));
    ui
}

/// Drive the UI onto the migration confirm screen for `down` (steps 1).
fn down_at_confirm() -> UiState {
    let mut ui = UiState::new(Path::new(BASE));
    for _ in 0..9 {
        ui.handle(press(KeyCode::Down)); // onto "Migrations"
    }
    ui.handle(press(KeyCode::Enter));
    for _ in 0..4 {
        ui.handle(press(KeyCode::Down)); // onto "down"
    }
    ui.handle(press(KeyCode::Enter));
    type_text(&mut ui, "proj");
    ui.handle(press(KeyCode::Tab));
    type_text(&mut ui, "1");
    ui.handle(press(KeyCode::Enter)); // -> the loop resolves the preview
    ui.handle(UiEvent::MigratePreview(Ok(logical_down_preview())));
    ui
}

#[test]
fn cancel_before_apply_has_no_side_effects() {
    // Control: a CONFIRMED apply reaches the fake usecases exactly once.
    let mut confirmed = FakeDb::default();
    let mut ui = up_at_confirm();
    type_text(&mut ui, "yes");
    apply_confirmed(&mut confirmed, ui.handle(press(KeyCode::Enter)));
    assert_eq!(confirmed.writes(), 1);

    // Cancelling at the preview never reaches it: the guard releases no
    // RunMigrate action, so zero database writes happen.
    let mut fake_db = FakeDb::default();
    let mut ui = up_at_confirm();
    apply_confirmed(&mut fake_db, ui.handle(press(KeyCode::Esc)));
    assert_eq!(fake_db.writes(), 0);
    assert!(matches!(ui.screen(), Screen::Menu { .. }));
}

#[test]
fn logical_down_requires_acknowledgement() {
    let mut ui = down_at_confirm();

    // A plain `yes` is NOT enough: the action stays blocked.
    type_text(&mut ui, "yes");
    assert!(matches!(ui.handle(press(KeyCode::Enter)), UiAction::None));
    match ui.screen() {
        Screen::MigrateConfirm {
            error: Some(error), ..
        } => {
            assert!(error.contains("new rows will be marked deleted, not removed"));
        }
        other => panic!("expected the blocked confirm screen, got {other:?}"),
    }

    // The explicit acknowledgement releases the guarded action.
    for _ in 0..3 {
        ui.handle(press(KeyCode::Backspace));
    }
    type_text(&mut ui, "logical");
    let UiAction::RunMigrate(args) = ui.handle(press(KeyCode::Enter)) else {
        panic!("expected RunMigrate after the logical acknowledgement");
    };
    assert!(matches!(args, MigrateArgs::Down { steps: 1, .. }));
}
