//! T7-P7B render contract tests: the project screens and the `migrate
//! new` result drawn into a fixed-size `TestBackend` buffer.
//!
//! The state machine is driven headlessly (no terminal, no database):
//! the same event flow as `tests/tui_migrate.rs`, then one `draw` into
//! a fixed 100x30 buffer whose text is asserted — so the renderers are
//! pinned without a TTY.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

use tsql_util_tool_v2::migration::plan::{
    PlanBlock, PlanDirection, PlannedStep, VersionPlan, VersionTarget,
};
use tsql_util_tool_v2::tui::state::{
    DbHistoryState, FileState, GenerationRowView, HistoryRowView, MigrateOutcome, ProjectAction,
    ProjectView, RangeOutcome, StatusRow, UiEvent, UiState,
};
use tsql_util_tool_v2::tui::views;
use tsql_util_tool_v2::usecases::migrate::{NewOutcome, RangeReport, TrackerState, VersionPreview};

const BASE: &str = r"C:\proj";
const WIDTH: u16 = 100;
const HEIGHT: u16 = 30;

/// A key-press event (presses are the only kind the state machine acts on).
fn press(code: KeyCode) -> UiEvent {
    UiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn type_text(ui: &mut UiState, text: &str) {
    for ch in text.chars() {
        ui.handle(press(KeyCode::Char(ch)));
    }
}

// ---------------------------------------------------------------------------
// fixtures
// ---------------------------------------------------------------------------

fn file_row(version: &str, state: FileState) -> StatusRow {
    StatusRow {
        version: version.to_string(),
        name: Some("add_gizmo".to_string()),
        state,
    }
}

fn generation_record() -> GenerationRowView {
    GenerationRowView {
        run_id: "run-1".to_string(),
        started_at: "2026-12-27T10:00:00Z".to_string(),
        finished_at: "2026-12-27T10:00:01Z".to_string(),
        version: "20261227_100000".to_string(),
        slug: "add_gizmo".to_string(),
        mode: "warn".to_string(),
        outcome: "published".to_string(),
        changes: 3,
        failures: 0,
        artifacts: vec!["migrations/20261227_100000_add_gizmo.sql".to_string()],
    }
}

fn history_row() -> HistoryRowView {
    HistoryRowView {
        run_id: "run-0".to_string(),
        version: "20261216_120000".to_string(),
        direction: "up".to_string(),
        outcome: "succeeded".to_string(),
        author: "op".to_string(),
        finished_at: "2026-12-16T12:00:05Z".to_string(),
        inserted: 3,
        updated: 0,
        soft_deleted: 0,
        diagnostic: None,
    }
}

fn project_view(files: Vec<StatusRow>, db: DbHistoryState) -> ProjectView {
    ProjectView {
        files,
        generation: vec![generation_record()],
        db_history: db,
        target_label: Some("srv,1433/demo".to_string()),
        warnings: Vec::new(),
    }
}

fn step(version: &str) -> PlannedStep {
    PlannedStep {
        version: version.to_string(),
        name: "add_gizmo".to_string(),
        checksum: "cafebabe".to_string(),
        sql_path: PathBuf::from(BASE)
            .join("migrations")
            .join(format!("{version}_add_gizmo.sql")),
    }
}

fn version_preview(label: &str, plan: Result<VersionPlan, Vec<PlanBlock>>) -> VersionPreview {
    VersionPreview {
        project: PathBuf::from(BASE),
        target_label: label.to_string(),
        plan,
        tracker_state: TrackerState::Known,
    }
}

fn up_plan(versions: &[&str]) -> VersionPlan {
    VersionPlan {
        target: VersionTarget::Through(versions.last().copied().unwrap().to_string()),
        direction: PlanDirection::Up,
        steps: versions.iter().map(|v| step(v)).collect(),
        applied_before: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// drivers
// ---------------------------------------------------------------------------

/// Drive the UI onto the project screen for `view`.
fn open_project(view: ProjectView) -> UiState {
    let mut ui = UiState::new(Path::new(BASE));
    for _ in 0..9 {
        ui.handle(press(KeyCode::Down)); // onto "Migrations"
    }
    ui.handle(press(KeyCode::Enter));
    for _ in 0..10 {
        ui.handle(press(KeyCode::Down)); // onto "project"
    }
    ui.handle(press(KeyCode::Enter));
    type_text(&mut ui, "proj");
    ui.handle(press(KeyCode::Enter)); // -> the loop builds the overview
    ui.handle(UiEvent::ProjectOpened(Ok(view)));
    ui
}

/// Drive the UI onto the plan-review screen for one confirmed-looking
/// preview of `action`.
fn at_project_preview(action: ProjectAction, preview: VersionPreview) -> UiState {
    let files = vec![file_row("20261216_120000", FileState::Pending)];
    let mut ui = open_project(project_view(files, DbHistoryState::FreshTarget));
    let key = match action {
        ProjectAction::ApplyThrough(_) => 'a',
        ProjectAction::RevertTo(_) => 'r',
        ProjectAction::RevertAll => 'R',
    };
    ui.handle(press(KeyCode::Char(key)));
    ui.handle(UiEvent::VersionPreviewed(Ok(preview)));
    ui
}

/// Render `ui` once into a fixed-size buffer and return its text
/// lines (right-trimmed).
fn render(ui: &UiState) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    terminal.draw(|frame| views::draw(frame, ui)).unwrap();
    let buffer = terminal.backend().buffer();
    let width = buffer.area.width as usize;
    buffer
        .content
        .chunks(width)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// The whole rendered screen as one newline-joined string.
fn screen_text(ui: &UiState) -> String {
    render(ui).join("\n")
}

// ---------------------------------------------------------------------------
// render tests
// ---------------------------------------------------------------------------

#[test]
fn tui_render_project_offline_shows_unknown_and_generation() {
    let files = vec![
        file_row("20261216_120000", FileState::Unknown),
        file_row("20261217_120000", FileState::Unknown),
    ];
    let ui = open_project(project_view(
        files,
        DbHistoryState::Unavailable("no DATABASE_CONNECTION".to_string()),
    ));
    let lines = render(&ui);
    let text = screen_text(&ui);
    // Offline rows read "unknown", never "pending".
    // (rows sit inside a bordered block, so the right border char trails
    // the state label: assert on contents, not the line suffix)
    assert!(
        lines
            .iter()
            .any(|line| line.contains("20261216_120000") && line.contains("unknown"))
    );
    assert!(
        lines
            .iter()
            .all(|line| !(line.contains("20261216_120000") && line.contains("pending")))
    );
    // The generation log is still shown.
    assert!(text.contains("generation log (local):"));
    assert!(text.contains("20261227_100000 add_gizmo warn (published)"));
    // The DB pane states the reason and the never-pending guarantee.
    assert!(text.contains("db history: unavailable (no DATABASE_CONNECTION)"));
    assert!(text.contains("file states are unknown (never assumed pending)"));
    // The target label is shown when one resolved.
    assert!(text.contains("target database: srv,1433/demo"));
    // The key hints are on screen.
    assert!(text.contains("a: apply through  r: revert to  R: revert all"));
}

#[test]
fn tui_render_project_fresh_target_and_history_rows() {
    let files = vec![file_row("20261216_120000", FileState::Applied)];
    let ui = open_project(project_view(
        files,
        DbHistoryState::Rows(vec![history_row()]),
    ));
    let text = screen_text(&ui);
    assert!(text.contains("applied"));
    assert!(text.contains("db execution history:"));
    assert!(text.contains("run-0 20261216_120000 up succeeded by op"));

    let files = vec![file_row("20261216_120000", FileState::Pending)];
    let ui = open_project(project_view(files, DbHistoryState::FreshTarget));
    let text = screen_text(&ui);
    assert!(text.contains("pending"));
    assert!(text.contains("db history: fresh target (no tracker table yet"));
}

#[test]
fn tui_render_project_preview_lists_steps_and_confirm() {
    let ui = at_project_preview(
        ProjectAction::ApplyThrough("20261216_120000".to_string()),
        version_preview(
            "through 20261216_120000",
            Ok(up_plan(&["20261216_120000", "20261217_120000"])),
        ),
    );
    let text = screen_text(&ui);
    assert!(text.contains("action: apply through 20261216_120000"));
    assert!(text.contains("target: through 20261216_120000"));
    assert!(text.contains("direction: up (ascending)"));
    assert!(text.contains("steps, in execution order:"));
    assert!(text.contains("20261216_120000 add_gizmo"));
    assert!(text.contains("20261217_120000 add_gizmo"));
    assert!(text.contains("type `yes` and press Enter to run"));
    assert!(text.contains("Esc: cancel - ZERO database writes"));
}

#[test]
fn tui_render_project_preview_blocked_lists_blocks() {
    let ui = at_project_preview(
        ProjectAction::RevertTo("20261216_120000".to_string()),
        version_preview(
            "revert-to 20261216_120000",
            Err(vec![PlanBlock::Irreversible("20261216_120000".to_string())]),
        ),
    );
    let text = screen_text(&ui);
    assert!(text.contains("blocked - confirm is unavailable until these are resolved:"));
    assert!(text.contains("20261216_120000 has no automatic down (irreversible)"));
    // No confirm line while the plan is blocked.
    assert!(!text.contains("type `yes` and press Enter to run"));
}

#[test]
fn tui_render_project_preview_already_at_target() {
    let ui = at_project_preview(
        ProjectAction::ApplyThrough("20261216_120000".to_string()),
        version_preview(
            "through 20261216_120000",
            Ok(VersionPlan {
                target: VersionTarget::Through("20261216_120000".to_string()),
                direction: PlanDirection::Up,
                steps: Vec::new(),
                applied_before: Vec::new(),
            }),
        ),
    );
    let text = screen_text(&ui);
    assert!(text.contains("already at target; nothing to run"));
    assert!(!text.contains("type `yes` and press Enter to run"));
}

#[test]
fn tui_render_project_preview_stale_message() {
    let files = vec![file_row("20261216_120000", FileState::Pending)];
    let mut ui = open_project(project_view(files, DbHistoryState::FreshTarget));
    ui.handle(press(KeyCode::Char('a')));
    ui.handle(UiEvent::VersionPreviewed(Ok(version_preview(
        "through 20261216_120000",
        Ok(up_plan(&["20261216_120000"])),
    ))));
    type_text(&mut ui, "yes");
    assert!(matches!(
        ui.handle(press(KeyCode::Enter)),
        tsql_util_tool_v2::tui::state::UiAction::RunRange(_)
    ));
    ui.handle(UiEvent::RangeDone(RangeOutcome::Failed(
        "target changed since preview: tracker unreadable".to_string(),
    )));
    let text = screen_text(&ui);
    assert!(text.contains(
        "the target changed since this preview: target changed since preview: \
         tracker unreadable"
    ));
    assert!(text.contains("Enter: re-resolve the preview (read-only)"));
}

#[test]
fn tui_render_project_result_partial_failure() {
    let files = vec![file_row("20261216_120000", FileState::Pending)];
    let mut ui = open_project(project_view(files, DbHistoryState::FreshTarget));
    ui.handle(press(KeyCode::Char('R'))); // revert all
    ui.handle(UiEvent::VersionPreviewed(Ok(version_preview(
        "baseline",
        Ok(VersionPlan {
            target: VersionTarget::Baseline,
            direction: PlanDirection::Down,
            steps: vec![step("20261217_120000"), step("20261216_120000")],
            applied_before: vec!["20261216_120000".to_string(), "20261217_120000".to_string()],
        }),
    ))));
    type_text(&mut ui, "yes");
    assert!(matches!(
        ui.handle(press(KeyCode::Enter)),
        tsql_util_tool_v2::tui::state::UiAction::RunRange(_)
    ));
    ui.handle(UiEvent::RangeDone(RangeOutcome::Done(RangeReport {
        committed: vec!["20261217_120000".to_string()],
        failed: Some((
            "20261216_120000".to_string(),
            "data".to_string(),
            "run-9".to_string(),
        )),
        remaining: vec![],
    })));
    let text = screen_text(&ui);
    assert!(text.contains("committed: 20261217_120000"));
    assert!(text.contains("failed: 20261216_120000 at phase data (run id run-9)"));
    assert!(text.contains(r"diagnostic: C:\proj\proj\_diagnostics\run-9.json"));
    assert!(text.contains("press any key to refresh the project view"));
}

#[test]
fn tui_render_new_result_shows_draft_paths() {
    let mut ui = UiState::new(Path::new(BASE));
    for _ in 0..9 {
        ui.handle(press(KeyCode::Down)); // onto "Migrations"
    }
    ui.handle(press(KeyCode::Enter));
    ui.handle(press(KeyCode::Down)); // onto "new"
    ui.handle(press(KeyCode::Enter));
    type_text(&mut ui, "proj");
    ui.handle(press(KeyCode::Tab));
    type_text(&mut ui, "add_gizmo");
    assert!(matches!(
        ui.handle(press(KeyCode::Enter)),
        tsql_util_tool_v2::tui::state::UiAction::RunMigrate(_)
    ));
    ui.handle(UiEvent::MigrateDone(MigrateOutcome::New(
        NewOutcome::Draft {
            draft: PathBuf::from(r"C:\proj\proj\_drafts\20261227_100000_add_gizmo.draft.sql"),
            report: PathBuf::from(r"C:\proj\proj\_diff\20261227_100000_add_gizmo.schema-diff.md"),
            record: PathBuf::from(r"C:\proj\proj\_generation\run-1.json"),
            failures: 2,
        },
    )));
    let text = screen_text(&ui);
    assert!(text.contains("kept the draft with 2 unresolved manual step(s):"));
    assert!(text.contains(r"C:\proj\proj\_drafts\20261227_100000_add_gizmo.draft.sql"));
    assert!(text.contains(r"C:\proj\proj\_diff\20261227_100000_add_gizmo.schema-diff.md"));
    assert!(text.contains(r"C:\proj\proj\_generation\run-1.json"));
}

#[test]
fn tui_render_new_result_published_and_blank() {
    // Published: the SQL, report and record paths are shown.
    let mut ui = UiState::new(Path::new(BASE));
    for _ in 0..9 {
        ui.handle(press(KeyCode::Down));
    }
    ui.handle(press(KeyCode::Enter));
    ui.handle(press(KeyCode::Down)); // onto "new"
    ui.handle(press(KeyCode::Enter));
    type_text(&mut ui, "proj");
    ui.handle(press(KeyCode::Tab));
    type_text(&mut ui, "add_gizmo");
    ui.handle(press(KeyCode::Enter)); // RunMigrate -> MigrateProgress
    ui.handle(UiEvent::MigrateDone(MigrateOutcome::New(
        NewOutcome::Published {
            sql: PathBuf::from(r"C:\proj\proj\migrations\20261227_100000_add_gizmo.sql"),
            report: PathBuf::from(r"C:\proj\proj\_diff\20261227_100000_add_gizmo.schema-diff.md"),
            record: PathBuf::from(r"C:\proj\proj\_generation\run-2.json"),
        },
    )));
    let text = screen_text(&ui);
    assert!(text.contains("published the migration:"));
    assert!(text.contains(r"C:\proj\proj\migrations\20261227_100000_add_gizmo.sql"));
    assert!(text.contains(r"C:\proj\proj\_generation\run-2.json"));

    // Blank: the scaffold path is shown.
    let mut ui = UiState::new(Path::new(BASE));
    for _ in 0..9 {
        ui.handle(press(KeyCode::Down));
    }
    ui.handle(press(KeyCode::Enter));
    ui.handle(press(KeyCode::Down));
    ui.handle(press(KeyCode::Enter));
    type_text(&mut ui, "proj");
    ui.handle(press(KeyCode::Tab));
    type_text(&mut ui, "add_gizmo");
    ui.handle(press(KeyCode::Enter));
    ui.handle(UiEvent::MigrateDone(MigrateOutcome::New(
        NewOutcome::Blank {
            sql: PathBuf::from(r"C:\proj\proj\migrations\20261227_100000_blank.sql"),
        },
    )));
    let text = screen_text(&ui);
    assert!(text.contains("created the blank scaffold:"));
    assert!(text.contains(r"C:\proj\proj\migrations\20261227_100000_blank.sql"));
}
