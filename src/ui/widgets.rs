//! Shared widget helpers and text-labeled status badges.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, ListItem, Paragraph, Wrap};

use crate::bot::RuntimeKind;
use crate::theme;

/// Status label with text (never color-only).
pub fn status_label(text: &str, good: bool) -> Span<'static> {
    let style = if good {
        Style::default()
            .fg(theme::GOOD)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme::WARN)
            .add_modifier(Modifier::BOLD)
    };
    Span::styled(format!("[{text}]"), style)
}

pub fn runtime_label(kind: RuntimeKind) -> &'static str {
    kind.label()
}

pub fn titled_block(title: &str, focused: bool) -> Block<'_> {
    let border_style = if focused {
        theme::accent()
    } else {
        Style::default().fg(theme::MUTED)
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Span::styled(
            title.to_string(),
            if focused {
                theme::accent()
            } else {
                Style::default().fg(theme::FG)
            },
        ))
}

pub fn render_text_box(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    lines: Vec<Line<'static>>,
    title: &str,
) {
    let p = Paragraph::new(lines)
        .block(titled_block(title, false))
        .wrap(Wrap { trim: false });
    frame.render_widget(p, area);
}

pub fn list_items(lines: Vec<Line<'static>>) -> Vec<ListItem<'static>> {
    lines.into_iter().map(ListItem::new).collect()
}

/// 3-column horizontal layout (bot list / home / status rail).
pub fn three_columns(area: Rect) -> [Rect; 3] {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(28),
            Constraint::Percentage(44),
            Constraint::Percentage(28),
        ])
        .split(area);
    [cols[0], cols[1], cols[2]]
}

/// Top-bottom split with a footer status bar.
pub fn with_footer(area: Rect) -> (Rect, Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);
    (chunks[0], chunks[1])
}
