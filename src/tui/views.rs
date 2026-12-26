//! Read-only rendering of the current [`Screen`].
//!
//! This module never mutates the [`UiState`] and performs no I/O: it only
//! turns screens into widgets.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};

use std::path::Path;

use super::state::{
    BackupOutcome, ConnectionSummary, DbHistoryState, FieldValue, FileState, FormKind, HistoryView,
    MENU_ITEMS, MIGRATION_ACTIONS, MigrateArgs, MigrateOutcome, MigrationPreview, ProjectAction,
    ProjectView, RangeOutcome, RestoreArgs, RestoreOutcome, Screen, StatusView, UiState,
};
use crate::migration::diagnostics::DIAGNOSTICS_DIR;
use crate::migration::plan::{PlanBlock, PlanDirection};
use crate::usecases::migrate::{NewOutcome, VersionPreview};

/// Render the current screen: the main content plus a one-line key hint.
pub fn draw(frame: &mut Frame, state: &UiState) {
    let area = frame.area();
    let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(area);
    match state.screen() {
        Screen::Menu { selected } => draw_menu(frame, rows[0], *selected),
        Screen::Form {
            kind,
            values,
            cursor,
            error,
        } => draw_form(frame, rows[0], *kind, values, *cursor, error.as_deref()),
        Screen::Preview {
            command: _,
            lines,
            warnings,
            scan,
        } => draw_preview(frame, rows[0], lines, warnings, scan.is_some()),
        Screen::Running { title } => draw_running(frame, rows[0], title),
        Screen::Result { ok, message } => draw_result(frame, rows[0], *ok, message),
        Screen::Placeholder { name } => draw_placeholder(frame, rows[0], name),
        Screen::BackupProgress { summary } => draw_live_progress(
            frame,
            rows[0],
            " Backup ",
            "Backing up the live database...",
            summary.as_ref(),
        ),
        Screen::BackupResult { outcome } => draw_backup_result(frame, rows[0], outcome),
        Screen::RestoreConfirm {
            args,
            typed,
            summary,
            error,
        } => draw_restore_confirm(
            frame,
            rows[0],
            args,
            typed,
            summary.as_ref(),
            error.as_deref(),
        ),
        Screen::RestoreProgress { summary } => draw_live_progress(
            frame,
            rows[0],
            " Restore ",
            "Restoring objects into the live database...",
            summary.as_ref(),
        ),
        Screen::RestoreResult { outcome } => draw_restore_result(frame, rows[0], outcome),
        Screen::MigrationMenu { selected } => draw_migration_menu(frame, rows[0], *selected),
        Screen::MigrateResolving { args } => draw_migrate_resolving(frame, rows[0], args),
        Screen::MigrateConfirm {
            preview,
            typed,
            error,
        } => draw_migrate_confirm(frame, rows[0], preview, typed, error.as_deref()),
        Screen::MigrateProgress => draw_migrate_progress(frame, rows[0]),
        Screen::MigrateResult { outcome } => draw_migrate_result(frame, rows[0], outcome),
        Screen::MigrateStatus { view } => draw_migrate_status(frame, rows[0], view),
        Screen::MigrateHistory { view } => draw_migrate_history(frame, rows[0], view),
        Screen::ProjectOpening { .. } => draw_project_opening(frame, rows[0]),
        Screen::Project {
            view,
            selected,
            error,
            ..
        } => draw_project(frame, rows[0], view, *selected, error.as_deref()),
        Screen::ProjectPreviewing { action, .. } => draw_project_previewing(frame, rows[0], action),
        Screen::ProjectPreview {
            action,
            preview,
            typed,
            stale,
            error,
            ..
        } => draw_project_preview(
            frame,
            rows[0],
            action,
            preview,
            typed,
            stale.as_deref(),
            error.as_deref(),
        ),
        Screen::ProjectRunning { action, .. } => draw_project_running(frame, rows[0], action),
        Screen::ProjectResult { project, outcome } => {
            draw_project_result(frame, rows[0], project, outcome)
        }
    }
    frame.render_widget(
        Paragraph::new(footer_hint(state.screen())).style(Style::new().add_modifier(Modifier::DIM)),
        rows[1],
    );
}

fn draw_menu(frame: &mut Frame, area: Rect, selected: usize) {
    let items: Vec<ListItem<'_>> = MENU_ITEMS
        .iter()
        .map(|(_, label)| ListItem::new(*label))
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(" tsql-util - main menu "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol(">> ");
    let mut selection = ListState::default();
    selection.select(Some(selected));
    frame.render_stateful_widget(list, area, &mut selection);
}

fn draw_form(
    frame: &mut Frame,
    area: Rect,
    kind: FormKind,
    values: &[FieldValue],
    cursor: usize,
    error: Option<&str>,
) {
    let spec = kind.spec();
    let mut lines: Vec<Line> = Vec::new();
    for (index, field) in spec.iter().enumerate() {
        let Some(value) = values.get(index) else {
            break;
        };
        let style = if index == cursor {
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        let rendered = match value {
            FieldValue::Text(text) if text.is_empty() => {
                format!("{}: (empty)", field.label)
            }
            FieldValue::Text(text) => format!("{}: {text}", field.label),
            FieldValue::Bool(flag) => {
                format!("{}: {}", field.label, if *flag { "[x]" } else { "[ ]" })
            }
        };
        lines.push(Line::from(Span::styled(rendered, style)));
    }
    if let Some(error) = error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("error: {error}"),
            Style::new().fg(Color::Red),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(format!(" {} - input ", kind.title())))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_preview(
    frame: &mut Frame,
    area: Rect,
    lines: &[String],
    warnings: &[String],
    scanning: bool,
) {
    let mut out: Vec<Line> = lines.iter().map(|line| Line::from(line.as_str())).collect();
    if !warnings.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from(Span::styled(
            "schema versions:",
            Style::new().add_modifier(Modifier::BOLD),
        )));
        for warning in warnings {
            let style = if warning.starts_with("warning: ") {
                Style::new().fg(Color::Yellow)
            } else {
                Style::new()
            };
            out.push(Line::from(Span::styled(warning.clone(), style)));
        }
    } else if scanning {
        out.push(Line::from(""));
        out.push(Line::from(Span::styled(
            "(reading schema versions...)",
            Style::new().fg(Color::DarkGray),
        )));
    }
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "Enter: confirm - the files listed above are written",
        Style::new().fg(Color::Green),
    )));
    out.push(Line::from(Span::styled(
        "Esc: cancel - nothing is written",
        Style::new().fg(Color::Red),
    )));
    frame.render_widget(
        Paragraph::new(out)
            .block(Block::bordered().title(" Preview "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_running(frame: &mut Frame, area: Rect, title: &str) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(format!("Running {title}...")),
            Line::from("(the command may print its own output here)"),
        ])
        .block(Block::bordered().title(" Running "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_result(frame: &mut Frame, area: Rect, ok: bool, message: &str) {
    let (prefix, style) = if ok {
        ("Done: ", Style::new().fg(Color::Green))
    } else {
        ("Error: ", Style::new().fg(Color::Red))
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(format!("{prefix}{message}"), style)),
            Line::from(""),
            Line::from("press any key to return to the menu"),
        ])
        .block(Block::bordered().title(" Result "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_placeholder(frame: &mut Frame, area: Rect, name: &str) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(format!("{name} is not available yet.")),
            Line::from("It will be added by a later task of the interfaces plan."),
            Line::from(""),
            Line::from("press any key to return to the menu"),
        ])
        .block(Block::bordered().title(format!(" {name} ")))
        .wrap(Wrap { trim: false }),
        area,
    );
}

/// The connection-summary lines shared by the live screens. The summary
/// is parsed from the connection string only; the password is not part
/// of it and can never appear here.
fn summary_lines(summary: Option<&Result<ConnectionSummary, String>>) -> Vec<Line<'static>> {
    match summary {
        None => vec![Line::from(Span::styled(
            "(reading connection settings...)",
            Style::new().fg(Color::DarkGray),
        ))],
        Some(Ok(info)) => vec![
            Line::from(format!(
                "Target server  : {} (port {})",
                info.server, info.port
            )),
            Line::from(format!("Target database: {}", info.database)),
            Line::from("The password is never displayed."),
        ],
        Some(Err(message)) => vec![Line::from(Span::styled(
            format!("connection settings: {message}"),
            Style::new().fg(Color::Red),
        ))],
    }
}

fn draw_live_progress(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    what: &str,
    summary: Option<&Result<ConnectionSummary, String>>,
) {
    let mut lines = vec![Line::from(what), Line::from("")];
    lines.extend(summary_lines(summary));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Esc: cancel",
        Style::new().fg(Color::Red),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(title))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_restore_confirm(
    frame: &mut Frame,
    area: Rect,
    args: &RestoreArgs,
    typed: &str,
    summary: Option<&Result<ConnectionSummary, String>>,
    error: Option<&str>,
) {
    let mut lines = vec![
        Line::from(format!(
            "Description directory: {}",
            args.desc_dir.display()
        )),
        Line::from(format!(
            "Strict: {}",
            if args.strict {
                "yes (abort on the first failing object)"
            } else {
                "no (collect failures and continue)"
            }
        )),
        Line::from(""),
    ];
    lines.extend(summary_lines(summary));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Objects are CREATED on the target database listed above. Restore is NOT atomic: objects created before a failure remain created.",
        Style::new().fg(Color::Yellow),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(format!(
        "type `yes` and press Enter to confirm  (typed: {typed}_)"
    )));
    if let Some(error) = error {
        lines.push(Line::from(Span::styled(
            format!("error: {error}"),
            Style::new().fg(Color::Red),
        )));
    }
    lines.push(Line::from(Span::styled(
        "Esc: cancel - NO database connection is made",
        Style::new().fg(Color::Red),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Restore - confirm "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_backup_result(frame: &mut Frame, area: Rect, outcome: &BackupOutcome) {
    let mut lines = Vec::new();
    match outcome {
        BackupOutcome::Cancelled => {
            lines.push(Line::from(Span::styled(
                "backup cancelled",
                Style::new().fg(Color::Yellow),
            )));
            lines.push(Line::from(
                "no complete manifest was written (the manifest is published only after every selected table succeeded)",
            ));
        }
        BackupOutcome::Failed(message) => {
            lines.push(Line::from(Span::styled(
                format!("backup failed: {message}"),
                Style::new().fg(Color::Red),
            )));
        }
        BackupOutcome::Complete(success) => {
            lines.push(Line::from(Span::styled(
                "backup complete",
                Style::new().fg(Color::Green),
            )));
            match &success.manifest_path {
                Some(path) => lines.push(Line::from(format!("manifest: {}", path.display()))),
                None => lines.push(Line::from(
                    "descriptions only: no manifest was written (skip data)",
                )),
            }
            for (name, mode, rows) in &success.tables {
                lines.push(Line::from(format!("table {name}: {mode}, {rows} rows")));
            }
            for warning in &success.warnings {
                lines.push(Line::from(Span::styled(
                    format!("warning: {warning}"),
                    Style::new().fg(Color::Yellow),
                )));
            }
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from("press any key to return to the menu"));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Backup result "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_restore_result(frame: &mut Frame, area: Rect, outcome: &RestoreOutcome) {
    let mut lines = Vec::new();
    match outcome {
        RestoreOutcome::Cancelled => {
            lines.push(Line::from(Span::styled(
                "restore cancelled",
                Style::new().fg(Color::Yellow),
            )));
            lines.push(Line::from(
                "restore is not atomic: objects created before the cancel remain created",
            ));
        }
        RestoreOutcome::Failed(message) => {
            lines.push(Line::from(Span::styled(
                format!("restore failed: {message}"),
                Style::new().fg(Color::Red),
            )));
            lines.push(Line::from(
                "restore is not atomic: objects created before the failure remain created",
            ));
        }
        RestoreOutcome::Complete { created, failed } => {
            let style = if failed.is_empty() {
                Style::new().fg(Color::Green)
            } else {
                Style::new().fg(Color::Yellow)
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "restore finished: created {}, {} failed",
                    created.len(),
                    failed.len()
                ),
                style,
            )));
            for name in created {
                lines.push(Line::from(format!("created {name}")));
            }
            for (name, error) in failed {
                lines.push(Line::from(Span::styled(
                    format!("failed {name}: {error}"),
                    Style::new().fg(Color::Red),
                )));
            }
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from("press any key to return to the menu"));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Restore result "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_migration_menu(frame: &mut Frame, area: Rect, selected: usize) {
    let items: Vec<ListItem<'_>> = MIGRATION_ACTIONS
        .iter()
        .map(|(_, label)| ListItem::new(*label))
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(" Migrations "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol(">> ");
    let mut selection = ListState::default();
    selection.select(Some(selected));
    frame.render_stateful_widget(list, area, &mut selection);
}

fn draw_migrate_resolving(frame: &mut Frame, area: Rect, args: &MigrateArgs) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(format!("Resolving the {} preview...", args.title())),
            Line::from(
                "reading the project config, migration files and the live tracker; \
                 no database writes happen before the confirmation",
            ),
            Line::from(""),
        ])
        .block(Block::bordered().title(" Migrations - resolving "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_migrate_confirm(
    frame: &mut Frame,
    area: Rect,
    preview: &MigrationPreview,
    typed: &str,
    error: Option<&str>,
) {
    let mut lines = vec![
        Line::from(format!("Action: {}", preview.args.title())),
        Line::from(""),
    ];
    if let Some(project) = preview.args.project() {
        lines.push(Line::from(format!("Project: {}", project.display())));
    }
    lines.push(Line::from(""));
    if preview.entries.is_empty() {
        lines.push(Line::from(
            "(no affected migrations; the confirmed run reports \"nothing to apply\")",
        ));
    }
    for entry in &preview.entries {
        lines.push(Line::from(format!(
            "{} {}  author {}  kind {}  rollback {}",
            entry.version,
            entry.name.as_deref().unwrap_or("-"),
            entry.author,
            entry.kind.as_str(),
            entry.rollback.as_str()
        )));
        lines.push(Line::from(format!(
            "  inserts {}, updates {}, soft-deletes {}",
            entry.inserts, entry.updates, entry.soft_deletes
        )));
    }
    if !preview.warnings.is_empty() {
        lines.push(Line::from(""));
        for warning in &preview.warnings {
            lines.push(Line::from(Span::styled(
                format!("warning: {warning}"),
                Style::new().fg(Color::Yellow),
            )));
        }
    }
    lines.push(Line::from(""));
    match preview.required_word() {
        None => {
            lines.push(Line::from(Span::styled(
                "unavailable: this migration has no automatic down (irreversible)",
                Style::new().fg(Color::Red),
            )));
        }
        Some(word @ "logical") => {
            lines.push(Line::from(Span::styled(
                "logical rollback: new rows will be marked deleted, not removed",
                Style::new().fg(Color::Yellow),
            )));
            lines.push(Line::from(format!(
                "type `{word}` and press Enter to acknowledge  (typed: {typed}_)"
            )));
        }
        Some(word) => {
            lines.push(Line::from(format!(
                "type `{word}` and press Enter to confirm  (typed: {typed}_)"
            )));
        }
    }
    if let Some(error) = error {
        lines.push(Line::from(Span::styled(
            format!("error: {error}"),
            Style::new().fg(Color::Red),
        )));
    }
    lines.push(Line::from(Span::styled(
        "Esc: cancel - ZERO database writes",
        Style::new().fg(Color::Red),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Migrations - confirm "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_migrate_progress(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from("Running the migration command against the live database..."),
            Line::from(""),
            Line::from(Span::styled("Esc: cancel", Style::new().fg(Color::Red))),
        ])
        .block(Block::bordered().title(" Migrations - running "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_migrate_result(frame: &mut Frame, area: Rect, outcome: &MigrateOutcome) {
    let mut lines = Vec::new();
    match outcome {
        MigrateOutcome::Cancelled => {
            lines.push(Line::from(Span::styled(
                "migration action cancelled",
                Style::new().fg(Color::Yellow),
            )));
        }
        MigrateOutcome::Done(message) => {
            lines.push(Line::from(Span::styled(
                format!("done: {message}"),
                Style::new().fg(Color::Green),
            )));
        }
        MigrateOutcome::Failed(message) => {
            lines.push(Line::from(Span::styled(
                format!("migration command failed: {message}"),
                Style::new().fg(Color::Red),
            )));
            lines.push(Line::from(
                "detailed failure traces live in the local _diagnostics file named by \
                 the run id, when the failing run wrote one",
            ));
        }
        MigrateOutcome::New(outcome) => {
            lines.extend(new_outcome_lines(outcome));
        }
        MigrateOutcome::Status(_) | MigrateOutcome::History(_) => {
            unreachable!("status and history render on their own screens")
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from("press any key to return to the menu"));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Migrations - result "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_migrate_status(frame: &mut Frame, area: Rect, view: &StatusView) {
    let mut lines = Vec::new();
    for row in &view.rows {
        let label = file_state_label(row.state);
        lines.push(Line::from(format!(
            "{:<17} {:<32} {}",
            row.version,
            row.name.as_deref().unwrap_or("-"),
            label
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(format!(
        "{} applied, {} pending, {} drifted, {} missing",
        view.applied, view.pending, view.drifted, view.missing
    )));
    if let Some(note) = &view.note {
        lines.push(Line::from(Span::styled(
            format!("warning: {note}"),
            Style::new().fg(Color::Yellow),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("press any key to return to the menu"));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Migrations - status "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_migrate_history(frame: &mut Frame, area: Rect, view: &HistoryView) {
    let mut lines = Vec::new();
    if view.rows.is_empty() && view.local_only.is_empty() {
        lines.push(Line::from("no migration history"));
    }
    for row in &view.rows {
        lines.push(Line::from(format!(
            "{} {} {} {} by {}",
            row.run_id, row.version, row.direction, row.outcome, row.author
        )));
        lines.push(Line::from(format!(
            "  finished {}  inserted {}, updated {}, soft-deleted {}",
            row.finished_at, row.inserted, row.updated, row.soft_deleted
        )));
        if let Some(diagnostic) = &row.diagnostic {
            lines.push(Line::from(format!("  diagnostic: {diagnostic}")));
        }
    }
    for text in &view.local_only {
        lines.push(Line::from(Span::styled(
            text.clone(),
            Style::new().fg(Color::Yellow),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("press any key to return to the menu"));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Migrations - history "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn footer_hint(screen: &Screen) -> &'static str {
    match screen {
        Screen::Menu { .. } => "Up/Down: move  Enter: select  q/Esc: quit",
        Screen::Form { .. } => {
            "type to edit  Up/Down or Tab: next field  Space: toggle  Enter: preview  Esc: back"
        }
        Screen::Preview { .. } => "Enter: confirm  Esc: cancel (no files are written)",
        Screen::Running { .. } => "running the command...",
        Screen::RestoreConfirm { .. } => {
            "type `yes` + Enter: confirm  Esc: cancel (no connection is made)"
        }
        Screen::BackupProgress { .. } | Screen::RestoreProgress { .. } => "Esc: cancel",
        Screen::BackupResult { .. } | Screen::RestoreResult { .. } => {
            "press any key to return to the menu"
        }
        Screen::Result { .. } => "press any key to return to the menu",
        Screen::Placeholder { .. } => "press any key to return to the menu",
        Screen::MigrationMenu { .. } => "Up/Down: move  Enter: select  Esc: back",
        Screen::MigrateResolving { .. } => "resolving the migration preview...",
        Screen::MigrateConfirm { .. } => {
            "type the required word + Enter: confirm  Esc: cancel (zero database writes)"
        }
        Screen::MigrateProgress => "Esc: cancel",
        Screen::MigrateResult { .. }
        | Screen::MigrateStatus { .. }
        | Screen::MigrateHistory { .. } => "press any key to return to the menu",
        Screen::ProjectOpening { .. } => "building the read-only project overview...",
        Screen::Project { .. } => {
            "Up/Down: select  a: apply through  r: revert to  R: revert all  Esc: back"
        }
        Screen::ProjectPreviewing { .. } => "resolving the version preview (read-only)...",
        Screen::ProjectPreview { .. } => {
            "type `yes` + Enter: run  Esc: cancel (zero database writes)"
        }
        Screen::ProjectRunning { .. } => "Esc: cancel",
        Screen::ProjectResult { .. } => "press any key to refresh the project view",
    }
}

// ---------------------------------------------------------------------------
// project screens (T7-P7B)
// ---------------------------------------------------------------------------

/// Short label of one version action.
fn action_label(action: &ProjectAction) -> String {
    match action {
        ProjectAction::ApplyThrough(version) => format!("apply through {version}"),
        ProjectAction::RevertTo(version) => format!("revert to {version}"),
        ProjectAction::RevertAll => "revert all".to_string(),
    }
}

/// Lifecycle label of one file row (the status and project screens
/// share it).
fn file_state_label(state: FileState) -> &'static str {
    match state {
        FileState::Applied => "applied",
        FileState::Pending => "pending",
        FileState::Drifted => "drifted",
        FileState::Missing => "missing",
        FileState::Unknown => "unknown",
    }
}

/// One `PlanBlock` as a review line; all reasons are listed, never just
/// the first.
fn plan_block_text(block: &PlanBlock) -> String {
    match block {
        PlanBlock::UnknownTarget(version) => format!("unknown target version: {version}"),
        PlanBlock::MissingFile(version) => {
            format!("applied migration {version} has no file on disk")
        }
        PlanBlock::Drifted(version) => {
            format!("applied migration {version} is drifted (checksum mismatch)")
        }
        PlanBlock::DuplicateTrackerRow(version) => {
            format!("the tracker has duplicate rows for {version}")
        }
        PlanBlock::PendingBeforeApplied { pending, applied } => {
            format!("pending {pending} is older than applied {applied}")
        }
        PlanBlock::Irreversible(version) => {
            format!("{version} has no automatic down (irreversible)")
        }
        PlanBlock::TargetNotApplied(version) => {
            format!("revert-to target {version} is not recorded as applied")
        }
    }
}

/// The `migrate new` result lines: one heading per outcome plus the
/// artifact paths (published SQL, kept draft, diff report, generation
/// record or blank scaffold).
fn new_outcome_lines(outcome: &NewOutcome) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match outcome {
        NewOutcome::Published {
            sql,
            report,
            record,
        } => {
            lines.push(Line::from(Span::styled(
                "published the migration:",
                Style::new().fg(Color::Green),
            )));
            for path in [sql, report, record] {
                lines.push(Line::from(format!("  {}", path.display())));
            }
        }
        NewOutcome::Draft {
            draft,
            report,
            record,
            failures,
        } => {
            lines.push(Line::from(Span::styled(
                format!("kept the draft with {failures} unresolved manual step(s):"),
                Style::new().fg(Color::Yellow),
            )));
            for path in [draft, report, record] {
                lines.push(Line::from(format!("  {}", path.display())));
            }
        }
        NewOutcome::NoChanges { report, record } => {
            lines.push(Line::from(
                "no schema changes; nothing was published (report and record kept):",
            ));
            for path in [report, record] {
                lines.push(Line::from(format!("  {}", path.display())));
            }
        }
        NewOutcome::Blank { sql } => {
            lines.push(Line::from(Span::styled(
                "created the blank scaffold:",
                Style::new().fg(Color::Green),
            )));
            lines.push(Line::from(format!("  {}", sql.display())));
        }
    }
    lines
}

fn draw_project_opening(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from("Building the read-only project overview..."),
            Line::from(
                "(migration files, the generation log and the DB history are read; \
                 nothing is written)",
            ),
        ])
        .block(Block::bordered().title(" Project "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_project_previewing(frame: &mut Frame, area: Rect, action: &ProjectAction) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(format!("Resolving the {} preview...", action_label(action))),
            Line::from("(the tracker is probed read-only; nothing is written)"),
        ])
        .block(Block::bordered().title(" Project - resolving "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

/// The read-only project overview: target, files with lifecycle state
/// (selection-marked), the local generation log, the DB execution
/// history and the key hints. An unavailable DB pane never reads as
/// "all pending": the rows show `unknown` and the reason is printed.
fn draw_project(
    frame: &mut Frame,
    area: Rect,
    view: &ProjectView,
    selected: usize,
    error: Option<&str>,
) {
    let mut lines = Vec::new();
    match &view.target_label {
        Some(label) => lines.push(Line::from(format!("target database: {label}"))),
        None => lines.push(Line::from(Span::styled(
            "target database: unavailable",
            Style::new().fg(Color::Yellow),
        ))),
    }
    lines.push(Line::from(""));
    if view.files.is_empty() {
        lines.push(Line::from("(no migration files discovered)"));
    }
    for (index, row) in view.files.iter().enumerate() {
        let marker = if index == selected { ">> " } else { "   " };
        lines.push(Line::from(format!(
            "{marker}{:<17} {:<32} {}",
            row.version,
            row.name.as_deref().unwrap_or("-"),
            file_state_label(row.state),
        )));
    }
    lines.push(Line::from(""));
    if view.generation.is_empty() {
        lines.push(Line::from(Span::styled(
            "generation log: no records",
            Style::new().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "generation log (local):",
            Style::new().add_modifier(Modifier::BOLD),
        )));
        for rec in &view.generation {
            lines.push(Line::from(format!(
                "{} {} {} {} ({})",
                rec.started_at, rec.version, rec.slug, rec.mode, rec.outcome
            )));
        }
    }
    lines.push(Line::from(""));
    match &view.db_history {
        DbHistoryState::Rows(rows) => {
            if rows.is_empty() {
                lines.push(Line::from("db execution history: no rows yet"));
            } else {
                lines.push(Line::from(Span::styled(
                    "db execution history:",
                    Style::new().add_modifier(Modifier::BOLD),
                )));
                for row in rows {
                    lines.push(Line::from(format!(
                        "{} {} {} {} by {}",
                        row.run_id, row.version, row.direction, row.outcome, row.author
                    )));
                }
            }
        }
        DbHistoryState::FreshTarget => {
            lines.push(Line::from(Span::styled(
                "db history: fresh target (no tracker table yet; every file is pending)",
                Style::new().fg(Color::Green),
            )));
        }
        DbHistoryState::Unavailable(reason) => {
            lines.push(Line::from(Span::styled(
                format!("db history: unavailable ({reason})"),
                Style::new().fg(Color::Red),
            )));
            lines.push(Line::from(Span::styled(
                "file states are unknown (never assumed pending)",
                Style::new().fg(Color::Yellow),
            )));
        }
    }
    for warning in &view.warnings {
        lines.push(Line::from(Span::styled(
            format!("warning: {warning}"),
            Style::new().fg(Color::Yellow),
        )));
    }
    if let Some(error) = error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("error: {error}"),
            Style::new().fg(Color::Red),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "a: apply through  r: revert to  R: revert all  Up/Down: select  Esc: back",
        Style::new().fg(Color::Green),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Project "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The version-plan review: target, direction and the ordered steps -
/// or every `PlanBlock`, with confirm unavailable. A stale message
/// (changed since preview) switches Enter to re-resolve.
fn draw_project_preview(
    frame: &mut Frame,
    area: Rect,
    action: &ProjectAction,
    preview: &VersionPreview,
    typed: &str,
    stale: Option<&str>,
    error: Option<&str>,
) {
    let runnable = matches!(&preview.plan, Ok(plan) if !plan.steps.is_empty());
    let mut lines = vec![
        Line::from(format!("action: {}", action_label(action))),
        Line::from(format!("target: {}", preview.target_label)),
    ];
    match &preview.plan {
        Ok(plan) => {
            lines.push(Line::from(format!(
                "direction: {}",
                match plan.direction {
                    PlanDirection::Up => "up (ascending)",
                    PlanDirection::Down => "down (descending)",
                }
            )));
            if plan.steps.is_empty() {
                lines.push(Line::from(Span::styled(
                    "already at target; nothing to run",
                    Style::new().fg(Color::Green),
                )));
            } else {
                lines.push(Line::from("steps, in execution order:"));
                for step in &plan.steps {
                    lines.push(Line::from(format!("  {} {}", step.version, step.name)));
                }
            }
        }
        Err(blocks) if blocks.is_empty() => {
            lines.push(Line::from(Span::styled(
                "no plan: the tracker state could not be read",
                Style::new().fg(Color::Red),
            )));
        }
        Err(blocks) => {
            lines.push(Line::from(Span::styled(
                "blocked - confirm is unavailable until these are resolved:",
                Style::new().fg(Color::Red),
            )));
            for block in blocks {
                lines.push(Line::from(Span::styled(
                    format!("  - {}", plan_block_text(block)),
                    Style::new().fg(Color::Yellow),
                )));
            }
        }
    }
    if let Some(message) = stale {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("the target changed since this preview: {message}"),
            Style::new().fg(Color::Red),
        )));
        lines.push(Line::from(Span::styled(
            "Enter: re-resolve the preview (read-only)",
            Style::new().fg(Color::Green),
        )));
    } else {
        lines.push(Line::from(""));
        if runnable {
            lines.push(Line::from(format!(
                "type `yes` and press Enter to run  (typed: {typed}_)"
            )));
        }
        lines.push(Line::from(Span::styled(
            "Esc: cancel - ZERO database writes; the project view refreshes read-only",
            Style::new().fg(Color::Red),
        )));
    }
    if let Some(error) = error {
        lines.push(Line::from(Span::styled(
            format!("error: {error}"),
            Style::new().fg(Color::Red),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Project - preview "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_project_running(frame: &mut Frame, area: Rect, action: &ProjectAction) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(format!(
                "Running {} against the live database...",
                action_label(action)
            )),
            Line::from(
                "each migration runs in its own transaction; the run stops on the \
                 first failure",
            ),
            Line::from(""),
            Line::from(Span::styled("Esc: cancel", Style::new().fg(Color::Red))),
        ])
        .block(Block::bordered().title(" Project - running "))
        .wrap(Wrap { trim: false }),
        area,
    );
}

/// The range-run result: what committed, what failed (with the phase,
/// run id and diagnostic path) and what was never attempted. Any key
/// refreshes the project view.
fn draw_project_result(frame: &mut Frame, area: Rect, project: &Path, outcome: &RangeOutcome) {
    let mut lines = Vec::new();
    match outcome {
        RangeOutcome::Cancelled => {
            lines.push(Line::from(Span::styled(
                "range run cancelled",
                Style::new().fg(Color::Yellow),
            )));
        }
        RangeOutcome::Failed(message) => {
            lines.push(Line::from(Span::styled(
                format!("range run failed: {message}"),
                Style::new().fg(Color::Red),
            )));
        }
        RangeOutcome::Done(report) => {
            if report.committed.is_empty() {
                lines.push(Line::from("committed: (none)"));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("committed: {}", report.committed.join(", ")),
                    Style::new().fg(Color::Green),
                )));
            }
            if let Some((version, phase, run_id)) = &report.failed {
                lines.push(Line::from(Span::styled(
                    format!("failed: {version} at phase {phase} (run id {run_id})"),
                    Style::new().fg(Color::Red),
                )));
                if !run_id.is_empty() {
                    lines.push(Line::from(format!(
                        "  diagnostic: {}",
                        project
                            .join(DIAGNOSTICS_DIR)
                            .join(format!("{run_id}.json"))
                            .display()
                    )));
                }
            }
            if !report.remaining.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("never attempted: {}", report.remaining.join(", ")),
                    Style::new().fg(Color::Yellow),
                )));
            }
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from("press any key to refresh the project view"));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Project - result "))
            .wrap(Wrap { trim: false }),
        area,
    );
}
