//! Per-instance activity, sync outcome and error details.

use crate::dashboard::sources::Sources;
use chrono::DateTime;
use lixun_ipc::{SourceStatus, SourceSyncState};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap},
};

// Identifiers and diagnostics are external input. Keep the original
// identifier for the request, but escape control characters on display.
pub(crate) fn display(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            out.extend(ch.escape_unicode());
        } else {
            out.push(ch);
        }
    }
    out
}

fn timestamp(value: Option<i64>, format: &str) -> String {
    value
        .and_then(DateTime::from_timestamp_secs)
        .map(|t| t.format(format).to_string())
        .unwrap_or_else(|| "—".into())
}

pub(crate) fn activity(row: &SourceStatus) -> &'static str {
    if row.running {
        "Running"
    } else if row.queued > 0 {
        "Queued"
    } else if row.last_failed {
        "Error"
    } else {
        "Idle"
    }
}

fn manual(state: SourceSyncState) -> (&'static str, Color) {
    match state {
        SourceSyncState::Idle => ("—", Color::Gray),
        SourceSyncState::Queued => ("Queued", Color::Yellow),
        SourceSyncState::Running => ("Running", Color::Cyan),
        SourceSyncState::Succeeded => ("Succeeded", Color::Green),
        SourceSyncState::Failed => ("Failed", Color::Red),
    }
}

pub(super) fn render(frame: &mut Frame, panel: &mut Sources) {
    let area = frame.area();
    let position = panel.table.selected().map_or(0, |i| i + 1);
    let block = Block::bordered()
        .title(format!(" Sources  {position}/{} ", panel.rows.len()))
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 34 || inner.height < 9 {
        panel.confirming = false;
        frame.render_widget(Paragraph::new("Resize terminal · Esc back"), inner);
        return;
    }
    let [body, keys] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    if panel.rows.is_empty() {
        let message = panel
            .message
            .as_deref()
            .unwrap_or("No sources available for sync.");
        frame.render_widget(
            Paragraph::new(display(message)).wrap(Wrap { trim: false }),
            body,
        );
        frame.render_widget(Paragraph::new("Esc back"), keys);
        return;
    }
    let [table, details] = Layout::vertical([
        Constraint::Min(2),
        Constraint::Length((body.height / 2).clamp(6, 11)),
    ])
    .areas(body);
    render_table(frame, panel, table);
    render_details(frame, panel, details);
    let action = if panel.confirming {
        "Sync only this instance? y/N"
    } else if panel.can_sync() {
        "↑↓ select   Enter sync   Esc back"
    } else {
        "↑↓ select   Sync busy   Esc back"
    };
    frame.render_widget(
        Paragraph::new(action).style(Style::default().fg(Color::Yellow)),
        keys,
    );
}

fn render_table(frame: &mut Frame, panel: &mut Sources, area: Rect) {
    let wide = area.width >= 68;
    let mut columns = vec!["Instance", "Activity", "Queued", "Manual"];
    let mut widths = vec![
        Constraint::Fill(1),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Length(9),
    ];
    if wide {
        columns.push("Last success (UTC)");
        widths.push(Constraint::Length(19));
    }
    let rows = panel.rows.iter().map(|source| {
        let (state, color) = manual(source.manual);
        let mut cells = vec![
            Cell::from(display(&source.instance_id)),
            Cell::from(activity(source)),
            Cell::from(source.queued.to_string()),
            Cell::from(state).style(Style::default().fg(color)),
        ];
        if wide {
            cells.push(Cell::from(timestamp(
                source.last_success,
                "%Y-%m-%d %H:%M:%S",
            )));
        }
        Row::new(cells)
    });
    let table = Table::new(rows, widths)
        .header(Row::new(columns).style(Style::default().fg(Color::Cyan)))
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(table, area, &mut panel.table);
}

// IDs and error messages can be longer than the terminal and contain
// wide characters. Wrap at cell boundaries so all details can be scrolled.
fn wrap_detail(lines: &mut Vec<Line<'static>>, text: String, width: usize, color: Color) {
    let mut line = String::new();
    let mut used = 0;
    let span = Span::raw(text);
    for glyph in span.styled_graphemes(Style::default()) {
        let cells = Span::raw(glyph.symbol).width();
        if used + cells > width {
            lines.push(Line::styled(
                std::mem::take(&mut line),
                Style::default().fg(color),
            ));
            used = 0;
        }
        line.push_str(glyph.symbol);
        used += cells;
    }
    lines.push(Line::styled(line, Style::default().fg(color)));
}

fn render_details(frame: &mut Frame, panel: &mut Sources, area: Rect) {
    let Some(row) = panel.selected() else { return };
    let mut lines = Vec::new();
    let mut push = |text, color| wrap_detail(&mut lines, text, area.width.into(), color);
    if let Some(message) = &panel.message {
        push(display(message), Color::Yellow);
    }
    push(
        format!("Instance  {}", display(&row.instance_id)),
        Color::Cyan,
    );
    push(
        format!(
            "Type      {}   ·   {}   ·   {} queued",
            display(&row.kind),
            activity(row),
            row.queued
        ),
        Color::White,
    );
    push(
        format!(
            "Last success  {}",
            timestamp(row.last_success, "%Y-%m-%d %H:%M:%S UTC")
        ),
        Color::White,
    );
    if let Some(error) = &row.last_error {
        push(
            format!(
                "Last error    {}",
                timestamp(row.last_error_at, "%Y-%m-%d %H:%M:%S UTC")
            ),
            Color::Red,
        );
        push(display(error), Color::Red);
    } else {
        push("Last error    —".into(), Color::Gray);
    }
    let available = usize::from(area.height.saturating_sub(1));
    panel.max_scroll = lines.len().saturating_sub(available);
    panel.detail_scroll = panel.detail_scroll.min(panel.max_scroll);
    let title = if panel.max_scroll > 0 {
        format!(
            " Details · PgUp/PgDn  {}/{} ",
            panel.detail_scroll + 1,
            panel.max_scroll + 1
        )
    } else {
        " Details ".to_string()
    };
    let block = Block::default()
        .borders(Borders::TOP)
        .title(title)
        .border_style(Style::default().fg(Color::Gray));
    let text = lines
        .into_iter()
        .skip(panel.detail_scroll)
        .take(available)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(text).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::{App, app::FocusedWidget, ui::render_dashboard};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    fn source(id: &str) -> SourceStatus {
        SourceStatus {
            instance_id: id.into(),
            kind: "archive".into(),
            ..Default::default()
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render_dashboard(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn confirm_only_the_selected_instance_across_polls() {
        let mut app = App::new();
        app.focused_widget = FocusedWidget::ReindexControls;
        assert!(screen(&mut app, 80, 24).contains("F2 Sources"));
        press(&mut app, KeyCode::F(2));
        assert!(screen(&mut app, 80, 24).contains("Loading sources"));
        app.sources.update(Ok(vec![source("one"), source("two")]));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.sources.take_pending().is_none());
        assert!(screen(&mut app, 80, 24).contains("Sync only this instance?"));
        app.sources.update(Ok(vec![source("two"), source("one")]));
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.sources.take_pending().as_deref(), Some("two"));
        assert!(app.sources.take_pending().is_none());
        assert!(!app.reindex_pending);
        app.sources.sync_result(Err("busy".into()));
        assert!(screen(&mut app, 80, 24).contains("Sync request failed: busy"));

        press(&mut app, KeyCode::Enter);
        app.sources.update(Ok(vec![source("one")]));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.sources.take_pending().is_none());
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert!(app.sources.is_open());
        press(&mut app, KeyCode::Esc);
        assert!(!app.sources.is_open());
    }

    #[test]
    fn scroll_and_retry_survive_long_errors_and_narrow_terminals() {
        let mut app = App::new();
        press(&mut app, KeyCode::F(2));
        let mut rows: Vec<_> = (0..24).map(|i| source(&format!("instance-{i}"))).collect();
        let row = rows.last_mut().unwrap();
        row.running = true;
        row.queued = 3;
        row.manual = SourceSyncState::Queued;
        row.last_success = Some(0);
        row.last_error_at = Some(60);
        row.last_error = Some(format!("offline\x1b[2J\r{}END42", "文".repeat(150)));
        app.sources.update(Ok(rows));
        press(&mut app, KeyCode::End);
        let wide = screen(&mut app, 96, 24);
        assert!(wide.contains("instance-23"));
        assert!(wide.contains("Running") && wide.contains("Queued"));
        assert!(wide.contains("3 queued"));
        assert!(wide.contains("1970-01-01 00:00:00 UTC"));
        assert!(wide.contains("1970-01-01 00:01:00 UTC"));
        assert!(wide.contains("offline") && !wide.contains('\x1b'));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('y'));
        assert!(app.sources.take_pending().is_none());

        assert!(screen(&mut app, 52, 13).contains("PgUp/PgDn"));
        for _ in 0..20 {
            press(&mut app, KeyCode::PageDown);
        }
        assert!(screen(&mut app, 52, 13).contains("END42"));
        assert!(screen(&mut app, 24, 8).contains("Resize"));
        app.sources.update(Err("daemon disconnected".into()));
        assert!(screen(&mut app, 80, 24).contains("daemon disconnected"));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('y'));
        assert!(app.sources.take_pending().is_none());
    }
}
