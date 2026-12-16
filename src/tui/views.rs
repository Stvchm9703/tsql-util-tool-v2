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

use super::state::{FieldValue, FormKind, MENU_ITEMS, Screen, UiState};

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

fn footer_hint(screen: &Screen) -> &'static str {
    match screen {
        Screen::Menu { .. } => "Up/Down: move  Enter: select  q/Esc: quit",
        Screen::Form { .. } => {
            "type to edit  Up/Down or Tab: next field  Space: toggle  Enter: preview  Esc: back"
        }
        Screen::Preview { .. } => "Enter: confirm  Esc: cancel (no files are written)",
        Screen::Running { .. } => "running the command...",
        Screen::Result { .. } => "press any key to return to the menu",
        Screen::Placeholder { .. } => "press any key to return to the menu",
    }
}
