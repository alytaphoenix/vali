//! Unified Approvals / NeedsYou queue across bots.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use crate::app::{App, NeedsYouItem};
use crate::theme;
use crate::ui::widgets::with_footer;

pub fn render(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let (body, footer) = with_footer(area);
    let title = format!(
        "Approvals / NeedsYou — {} item(s) across bots",
        app.needs_you.len()
    );

    if app.needs_you.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "Nothing needs your attention right now.\n\nPress Esc to return to the dashboard.",
            )
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false }),
            body,
        );
        frame.render_widget(
            Paragraph::new(app.status_message.clone()).style(theme::muted()),
            footer,
        );
        return;
    }

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(body);

    let items: Vec<ListItem<'_>> = app
        .needs_you
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let style = if idx == app.approvals_selected {
                theme::selected()
            } else {
                theme::needs_you_style()
            };
            match item {
                NeedsYouItem::CliRefusal {
                    bot_name, reason, ..
                } => ListItem::new(vec![
                    Line::styled(format!("[CLI refusal] {bot_name}"), style),
                    Line::styled(short(reason, 60), theme::muted()),
                ]),
                NeedsYouItem::ForsetiGate {
                    bot_name, summary, ..
                } => ListItem::new(vec![
                    Line::styled(format!("[Forseti gate] {bot_name}"), style),
                    Line::styled(short(summary, 60), theme::muted()),
                ]),
            }
        })
        .collect();

    frame.render_widget(
        List::new(items).block(Block::default().borders(Borders::ALL).title("Queue")),
        cols[0],
    );

    let detail = match app.needs_you.get(app.approvals_selected) {
        Some(NeedsYouItem::CliRefusal {
            bot_name,
            run_id,
            reason,
            ..
        }) => vec![
            Line::styled(
                format!("CLI bot '{bot_name}' — run {run_id}"),
                theme::accent(),
            ),
            Line::raw(
                "This process has EXITED. You cannot deliver a permission approval to a dead process.",
            ),
            Line::raw(""),
            Line::raw("What happened (refusal / headless ask):"),
            Line::raw(reason.clone()),
            Line::raw(""),
            Line::styled("Real actions available:", theme::accent()),
            Line::raw("  f  Retry with FullAccess (opens explicit confirmation; starts a new run)"),
            Line::raw("  e  Edit settings"),
            Line::raw("  d  Dismiss (clears refusal_reason and marks run Failed)"),
        ],
        Some(NeedsYouItem::ForsetiGate {
            bot_name, summary, ..
        }) => vec![
            Line::styled(
                format!("Forseti live gate on bot '{bot_name}'"),
                theme::accent(),
            ),
            Line::raw(summary.clone()),
            Line::raw(""),
            Line::styled("Live Forseti resolve actions:", theme::accent()),
            Line::raw("  y  Approve / resolve gate"),
            Line::raw("  n  Reject gate"),
            Line::raw("  e  Open bot editor"),
            Line::raw(
                "Note: Conflicts or stale gates are surfaced as errors, never reported as success.",
            ),
        ],
        None => vec![Line::raw("Select an item.")],
    };

    frame.render_widget(
        Paragraph::new(detail)
            .block(Block::default().borders(Borders::ALL).title("Actions"))
            .wrap(Wrap { trim: false }),
        cols[1],
    );

    frame.render_widget(
        Paragraph::new("Up/Down select | f: Retry FullAccess | d: Dismiss | e: Edit | y/n: resolve gate | Esc: back")
            .style(Style::default().fg(theme::MUTED)),
        footer,
    );
}

fn short(text: &str, n: usize) -> String {
    let mut s: String = text.chars().take(n).collect();
    if text.chars().count() > n {
        s.push('…');
    }
    s.replace('\n', " ")
}
