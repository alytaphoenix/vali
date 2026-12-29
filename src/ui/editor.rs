//! Bot Editor rendering (8 tabs, ratatui-textarea for SOUL/Memory).

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Tabs, Wrap};

use crate::app::App;
use crate::theme;

pub fn render(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let Some(ed) = &app.editor else {
        let (body, _) = area_with_footer(area);
        frame.render_widget(
            Paragraph::new("Loading editor...").block(Block::default().borders(Borders::ALL)),
            body,
        );
        return;
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(2),
        ])
        .split(area);

    // Compact labels keep all 8 tabs visible without horizontal clipping at 80 columns.
    const SHORT_TITLES: [&str; 8] = [
        "Overview", "SOUL", "Memory", "Skills", "Hooks", "Sched", "Flow", "Config",
    ];
    let titles: Vec<Span<'_>> = SHORT_TITLES
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if i == ed.tab {
                Span::raw(format!("[{t}]"))
            } else {
                Span::raw(format!(" {t} "))
            }
        })
        .collect();
    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title(format!(
            "Editor — {} ({})",
            ed.bot.name,
            ed.bot.runtime.kind.label()
        )))
        .select(ed.tab)
        .style(theme::muted())
        .highlight_style(theme::accent());
    frame.render_widget(tabs, chunks[0]);

    let body = chunks[1];
    match ed.tab {
        0 => render_overview(frame, ed, body),
        1 => {
            let mut ta = ed.soul.clone();
            ta.set_block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("SOUL.md (F2 or s saves, Ctrl+N/Ctrl+P switches tabs)"),
            );
            frame.render_widget(&ta, body);
        }
        2 => {
            let mut ta = ed.memory.clone();
            ta.set_block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("MEMORY.md (F2/s saves, c = Compact with agent)"),
            );
            frame.render_widget(&ta, body);
        }
        3 => render_skills_mcp(frame, ed, body),
        4 => render_webhooks(frame, app, ed, body),
        5 => render_automations(frame, ed, body),
        6 => render_workflow(frame, ed, body),
        _ => render_settings(frame, ed, body),
    }

    let footer_text = if ed.confirm_compact {
        "Compact proposal ready — press Enter/y to write MEMORY.md, or any other key to discard."
            .to_string()
    } else {
        let mut s =
            String::from("Tabs: Tab/Ctrl+N next, Ctrl+P prev | F2/s: save | Esc: dashboard");
        if let Some(tok) = &app.last_one_time_token {
            s = format!("ONE-TIME TOKEN (copy now): {tok}  |  {s}");
        } else if !ed.status.is_empty() {
            s = format!("{}  |  {s}", ed.status);
        } else if !app.status_message.is_empty() && app.status_message != "Press n to create a bot"
        {
            // Keep editor status primary unless editor has none.
        }
        s
    };
    frame.render_widget(
        Paragraph::new(footer_text)
            .style(theme::muted())
            .wrap(Wrap { trim: false }),
        chunks[2],
    );
}

fn area_with_footer(area: Rect) -> (Rect, Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);
    (chunks[0], chunks[1])
}

fn render_overview(frame: &mut Frame<'_>, ed: &crate::app::EditorState, area: Rect) {
    let b = &ed.bot;
    let lines = vec![
        Line::raw(format!("Name: {} ({})", b.name, b.slug)),
        Line::raw(format!("Workspace: {}", b.workspace.display())),
        Line::raw(format!(
            "Runtime: {}   Model: {:?}",
            b.runtime.kind.label(),
            b.runtime.model
        )),
        Line::raw(format!("Permission: {}", b.runtime.permission.label())),
        Line::raw(format!("Schedules paused: {}", b.schedules_paused)),
        Line::raw(format!("MCP servers: {}", b.runtime.mcp_servers.len())),
        Line::styled(
            "Overview is read-only here; edit SOUL/Memory on their tabs.",
            theme::muted(),
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title("Overview"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_skills_mcp(frame: &mut Frame<'_>, ed: &crate::app::EditorState, area: Rect) {
    let mut lines = vec![Line::styled(
        "MCP servers (validated forms)",
        theme::accent(),
    )];
    for s in &ed.bot.runtime.mcp_servers {
        match s {
            crate::bot::McpServer::stdio {
                name,
                command,
                args,
                ..
            } => {
                lines.push(Line::raw(format!(
                    "  stdio: {name} -> {command} {}",
                    args.join(" ")
                )));
            }
            crate::bot::McpServer::http { name, url, .. } => {
                lines.push(Line::raw(format!("  http: {name} -> {url}")));
            }
        }
    }
    lines.push(Line::styled(
        "Reserved names: forseti, vali. Name pattern: ^[A-Za-z0-9_-]{1,64}$",
        theme::muted(),
    ));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title("Skills & MCP"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_webhooks(frame: &mut Frame<'_>, app: &App, ed: &crate::app::EditorState, area: Rect) {
    let b = &ed.bot;
    let inbound_label = if b.webhooks.inbound_enabled {
        "ENABLED"
    } else {
        "DISABLED"
    };
    let mut lines = vec![
        Line::raw(format!(
            "Inbound webhooks: {inbound_label} (i = enable/rotate token, d = disable)"
        )),
        Line::raw(format!(
            "POST http://{}/hooks/{}",
            app.listener_address, b.id
        )),
        Line::styled(
            "You are responsible for TLS / reverse proxying if exposing beyond loopback.",
            theme::muted(),
        ),
    ];
    if let Some(tok) = &app.last_one_time_token {
        lines.push(Line::styled(
            format!("Token (shown ONCE, copy now): {tok}"),
            theme::needs_you_style(),
        ));
    }
    lines.push(Line::styled("Outbound destinations:", theme::accent()));
    for hook in &b.webhooks.outbound {
        let state = if hook.enabled { "enabled" } else { "disabled" };
        lines.push(Line::raw(format!(
            "  [{}] {} {} {}",
            state,
            hook.method.as_http(),
            hook.name,
            hook.url
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title("Webhooks"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_automations(frame: &mut Frame<'_>, ed: &crate::app::EditorState, area: Rect) {
    let mut lines = vec![Line::styled(
        "Automations (5/6/7-field cron, local time)",
        theme::accent(),
    )];
    for a in &ed.bot.automations {
        let state = if a.enabled { "enabled" } else { "disabled" };
        lines.push(Line::raw(format!(
            "  [{}] {} cron='{}' next={}",
            state,
            a.name,
            a.cron,
            a.next_run_at.format("%Y-%m-%d %H:%M")
        )));
    }
    if ed.bot.automations.is_empty() {
        lines.push(Line::styled("  (none)", theme::muted()));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title("Automations"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_workflow(frame: &mut Frame<'_>, ed: &crate::app::EditorState, area: Rect) {
    let wf = ed
        .bot
        .runtime
        .forseti
        .as_ref()
        .map(|f| format!("{} (driver {:?})", f.workflow.display(), f.driver))
        .unwrap_or_else(|| "(not a Forseti bot)".to_string());
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!("Workflow: {wf}")),
            Line::styled("Workflow import round-trips through forseti files::load_workflow/save_workflow; invalid sources are left untouched.", theme::muted()),
        ])
        .block(Block::default().borders(Borders::ALL).title("Workflow"))
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_settings(frame: &mut Frame<'_>, ed: &crate::app::EditorState, area: Rect) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!("Model: {:?}", ed.bot.runtime.model)),
            Line::raw(format!("Permission: {}", ed.bot.runtime.permission.label())),
            Line::styled(
                "Note: custom commands have advisory/unenforced permissions.",
                theme::needs_you_style(),
            ),
        ])
        .block(Block::default().borders(Borders::ALL).title("Settings"))
        .wrap(Wrap { trim: false }),
        area,
    );
}
