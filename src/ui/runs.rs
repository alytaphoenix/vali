//! Runs history rendering: newest first, details, IDs, cancel/retry.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Wrap,
};

use crate::app::App;
use crate::runtime::RunStatus;
use crate::theme;
use crate::ui::widgets::with_footer;

pub fn render(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let (body, footer) = with_footer(area);
    let bot_label = app
        .selected_bot()
        .map(|b| b.name.as_str())
        .unwrap_or("no bot");
    let title = format!("Runs — {bot_label} (newest first; s/x cancel, R retry, Esc back)");

    let runs: Vec<crate::runtime::RunRecord> = app
        .selected_bot()
        .and_then(|b| app.runs_by_bot.get(&b.id).cloned())
        .unwrap_or_default();

    if runs.is_empty() {
        frame.render_widget(
            Paragraph::new("No runs recorded yet for this bot.")
                .block(Block::default().borders(Borders::ALL).title(title)),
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
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(body);

    let items: Vec<ListItem<'_>> = runs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let time = chrono::DateTime::from_timestamp_millis(r.created_at_ms)
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| "?".to_string());
            let style = if i == app.runs_selected {
                theme::selected()
            } else {
                theme::status_style(r.status)
            };
            ListItem::new(vec![
                Line::styled(
                    format!("[{}] {}", r.status.label(), App::trigger_label(&r.trigger)),
                    style,
                ),
                Line::styled(
                    format!(
                        "{} | {} | {}",
                        time,
                        r.runtime.label(),
                        short(&r.prompt, 40)
                    ),
                    theme::muted(),
                ),
            ])
        })
        .collect();

    frame.render_widget(
        List::new(items).block(Block::default().borders(Borders::ALL).title("History")),
        cols[0],
    );

    let sel = app.runs_selected.min(runs.len().saturating_sub(1));
    let r = &runs[sel];
    let mut detail = vec![
        Line::styled(
            format!("Status: {}", r.status.label()),
            theme::status_style(r.status),
        ),
        Line::raw(format!("Trigger: {}", App::trigger_label(&r.trigger))),
        Line::raw(format!(
            "Runtime: {}   Model: {:?}",
            r.runtime.label(),
            r.model
        )),
        Line::raw(format!(
            "Created: {}   Started: {}   Finished: {}",
            fmt_ms(Some(r.created_at_ms)),
            fmt_ms(r.started_at_ms),
            fmt_ms(r.finished_at_ms)
        )),
        Line::raw(format!("Native session: {:?}", r.native_session_id)),
        Line::raw(format!("Forseti run id: {:?}", r.forseti_run_id)),
        Line::raw(format!("Prompt: {}", r.prompt)),
    ];
    if !r.worker_sessions.is_empty() {
        detail.push(Line::raw(format!(
            "Worker sessions: {} mapped",
            r.worker_sessions.len()
        )));
    }
    if !r.answer.is_empty() {
        detail.push(Line::styled("Answer:", theme::accent()));
        for l in r.answer.lines().take(6) {
            detail.push(Line::raw(format!("  {l}")));
        }
    }
    if let Some(err) = &r.error {
        detail.push(Line::styled(
            format!("Error: {err}"),
            theme::needs_you_style(),
        ));
    }
    if let Some(refusal) = &r.refusal_reason {
        detail.push(Line::styled(
            format!("Refusal: {refusal}"),
            theme::needs_you_style(),
        ));
    }

    if let Some(events) = app.run_events.get(&r.id) {
        let tool_events: Vec<String> = events
            .iter()
            .filter_map(|e| match &e.kind {
                crate::runtime::RuntimeEventKind::ToolStarted { name, args } => {
                    Some(format!("tool> {name} {}", short(args, 60)))
                }
                crate::runtime::RuntimeEventKind::ToolFinished { name, is_error, .. } => {
                    Some(format!(
                        "tool< {name} {}",
                        if *is_error { "(error)" } else { "(ok)" }
                    ))
                }
                _ => None,
            })
            .take(5)
            .collect();
        if !tool_events.is_empty() {
            detail.push(Line::styled("Tool activity:", theme::accent()));
            for t in tool_events {
                detail.push(Line::raw(format!("  {t}")));
            }
        }
    }
    if let Some(stderr) = app.run_stderr.get(&r.id)
        && !stderr.trim().is_empty()
    {
        detail.push(Line::styled("stderr tail:", theme::needs_you_style()));
        for l in stderr.lines().take(4) {
            detail.push(Line::raw(format!("  {l}")));
        }
    }

    frame.render_widget(
        Paragraph::new(detail)
            .block(Block::default().borders(Borders::ALL).title("Run detail"))
            .wrap(Wrap { trim: false }),
        cols[1],
    );

    let mut state = ScrollbarState::new(runs.len()).position(sel);
    frame.render_stateful_widget(
        Scrollbar::default().orientation(ScrollbarOrientation::VerticalRight),
        cols[0],
        &mut state,
    );

    frame.render_widget(
        Paragraph::new(format!(
            "Runs: {} total | Esc back to dashboard",
            runs.len()
        ))
        .style(theme::muted()),
        footer,
    );
    let _ = RunStatus::Completed;
    let _ = Span::raw("");
}

fn short(text: &str, n: usize) -> String {
    let mut s: String = text.chars().take(n).collect();
    if text.chars().count() > n {
        s.push('…');
    }
    s.replace('\n', " ")
}

fn fmt_ms(ms: Option<i64>) -> String {
    ms.and_then(chrono::DateTime::from_timestamp_millis)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}
