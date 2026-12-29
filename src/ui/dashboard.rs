//! Dashboard and New-Bot Wizard rendering.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use crate::app::{App, Focus, TEMPLATE_NAMES, WizardField};
use crate::bot::RuntimeKind;
use crate::theme;
use crate::ui::widgets::{three_columns, titled_block, with_footer};

pub fn render(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let (body, footer) = with_footer(area);
    let [left, middle, right] = three_columns(body);

    render_bot_list(frame, app, left);
    render_home(frame, app, middle);
    render_status_rail(frame, app, right);

    let footer_text = if app.filtering {
        format!("Filter: {} (Esc/Enter to finish)", app.filter)
    } else {
        app.status_message.clone()
    };
    frame.render_widget(
        Paragraph::new(format!(
            "n:new t:test r:run s:stop e:edit a:approvals R:runs ?:help q:quit{}",
            if footer_text.is_empty() {
                String::new()
            } else {
                format!("  |  {footer_text}")
            }
        ))
        .style(Style::default().fg(theme::MUTED)),
        footer,
    );
}

fn render_bot_list(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let filtered = app.filtered_bots();
    let block = titled_block("Bots (n = new)", app.focus == Focus::BotList);
    if app.bots.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from("No bots yet."),
            Line::from(""),
            Line::from(Span::styled(
                "Press n to create your first bot.",
                theme::accent(),
            )),
        ])
        .block(block)
        .wrap(Wrap { trim: false });
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = filtered
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let selected = idx == app.selected;
            let base_style = if selected {
                theme::selected()
            } else {
                Style::default().fg(theme::FG)
            };
            match &entry.config {
                Some(cfg) => {
                    let needs = app.needs_you_count_for(cfg.id);
                    let status_text = if needs > 0 {
                        format!("NEEDS YOU ({needs})")
                    } else {
                        "idle".to_string()
                    };
                    let status_style = if needs > 0 {
                        theme::needs_you_style()
                    } else {
                        Style::default().fg(theme::GOOD)
                    };
                    ListItem::new(vec![
                        Line::styled(
                            format!("{}  [{}]", cfg.name, cfg.runtime.kind.label()),
                            base_style,
                        ),
                        Line::from(vec![
                            Span::raw("   "),
                            Span::styled(status_text, status_style),
                        ]),
                    ])
                }
                None => ListItem::new(vec![
                    Line::styled(
                        format!("{} [ERROR]", entry.display_name()),
                        theme::needs_you_style(),
                    ),
                    Line::styled("corrupt bot.toml", theme::needs_you_style()),
                ]),
            }
        })
        .collect();

    frame.render_widget(List::new(items).block(block), area);
}

fn render_home(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(5)])
        .split(area);

    let mut lines: Vec<Line<'_>> = Vec::new();
    let title = match app.selected_bot() {
        Some(bot) => format!("Home — {} ({})", bot.name, bot.runtime.kind.label()),
        None => "Home".to_string(),
    };
    match app.selected_bot() {
        None => {
            if app.bots.iter().any(|b| b.is_corrupt()) {
                lines.push(Line::styled(
                    "One or more bot.toml files are corrupt (never overwritten).",
                    theme::needs_you_style(),
                ));
            } else {
                lines.push(Line::raw("Select a bot, or press n to create one."));
            }
        }
        Some(bot) => {
            if let Some(runs) = app.runs_by_bot.get(&bot.id) {
                for r in runs
                    .iter()
                    .filter(|r| {
                        matches!(
                            r.trigger,
                            crate::runtime::Trigger::HomeChat | crate::runtime::Trigger::Test
                        )
                    })
                    .take(8)
                {
                    lines.push(Line::styled(
                        format!("> {} [{}]", r.prompt, r.status.label()),
                        theme::muted(),
                    ));
                    if !r.answer.is_empty() {
                        lines.push(Line::raw(format!("  {}", r.answer)));
                    }
                    if let Some(err) = &r.error {
                        lines.push(Line::styled(
                            format!("  error: {err}"),
                            theme::needs_you_style(),
                        ));
                    }
                }
            }
            lines.push(Line::styled(
                format!(
                    "Runtime: {} | Permission: {}",
                    bot.runtime.kind.label(),
                    bot.runtime.permission.label()
                ),
                theme::muted(),
            ));
        }
    }

    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(&title, false))
            .wrap(Wrap { trim: false }),
        chunks[0],
    );

    let composer_style = if app.focus == Focus::HomeComposer {
        theme::accent()
    } else {
        Style::default().fg(theme::FG)
    };
    let mut composer = app.composer.clone();
    composer.set_block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(composer_style)
            .title("Composer (Enter = send/queue, Tab = focus)"),
    );
    frame.render_widget(&composer, chunks[1]);
}

fn render_status_rail(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let mut lines: Vec<Line<'_>> = Vec::new();

    lines.push(Line::styled("NEEDS YOU", theme::needs_you_style()));
    if app.needs_you.is_empty() {
        lines.push(Line::styled("  (none)", theme::muted()));
    } else {
        for item in app.needs_you.iter().take(5) {
            let text = match item {
                crate::app::NeedsYouItem::CliRefusal {
                    bot_name, reason, ..
                } => format!("  {}: {}", bot_name, reason),
                crate::app::NeedsYouItem::ForsetiGate {
                    bot_name, summary, ..
                } => format!("  {}: {}", bot_name, summary),
            };
            lines.push(Line::raw(text));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled("ACTIVE / QUEUED RUNS", theme::accent()));
    let active_count = app.active_run_ids.len();
    let queued_total: usize = app
        .runs_by_bot
        .values()
        .map(|v| {
            v.iter()
                .filter(|r| r.status == crate::runtime::RunStatus::Queued)
                .count()
        })
        .sum();
    lines.push(Line::raw(format!(
        "  active: {active_count}, queued: {queued_total}"
    )));

    lines.push(Line::raw(""));
    lines.push(Line::styled("NEXT AUTOMATIONS", theme::accent()));
    if app.next_automations.is_empty() {
        lines.push(Line::styled("  (no scheduled automations)", theme::muted()));
    } else {
        for a in app.next_automations.iter().take(4) {
            lines.push(Line::raw(format!("  {a}")));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled("WEBHOOK LISTENER", theme::accent()));
    if let Some(err) = &app.listener_error {
        lines.push(Line::styled(
            "  [INBOUND DISABLED]",
            theme::needs_you_style(),
        ));
        lines.push(Line::styled(format!("  {err}"), theme::needs_you_style()));
    } else {
        lines.push(Line::styled(
            format!("  [LISTENING] {}", app.listener_address),
            Style::default().fg(theme::GOOD),
        ));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block("Status", app.focus == Focus::StatusRail))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// Render the New-Bot Wizard (form or explicit final review).
pub fn render_wizard(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let w = &app.wizard;
    let (body, footer) = with_footer(area);

    if w.in_review {
        let title = "New Bot — Review (Enter = Create, Esc = back to edit)";
        let mut lines = vec![
            Line::styled(
                "Review before creating (no files written yet):",
                theme::accent(),
            ),
            Line::raw(""),
        ];
        let (label_value, err) = review_lines(w);
        lines.extend(label_value);
        if let Some(e) = err {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                format!("ERROR: {e}"),
                theme::needs_you_style(),
            ));
        }
        if !w.warnings.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                "Preflight warnings:",
                theme::needs_you_style(),
            ));
            for warn in &w.warnings {
                lines.push(Line::raw(format!("  ! {warn}")));
            }
        }
        frame.render_widget(
            Paragraph::new(lines)
                .block(titled_block(title, true))
                .wrap(Wrap { trim: false }),
            body,
        );
        frame.render_widget(
            Paragraph::new("Press Enter to create, or Esc to edit fields.").style(theme::muted()),
            footer,
        );
        return;
    }

    let mut lines: Vec<Line<'_>> = Vec::new();
    for field in w.fields() {
        let focused = w.current_field() == field;
        let marker = if focused { "▶ " } else { "  " };
        let style = if focused {
            Style::default().fg(theme::ACCENT)
        } else {
            Style::default().fg(theme::FG)
        };
        match field {
            WizardField::Name => lines.push(Line::styled(
                format!("{marker}Name: {}", first_line(w.name.lines())),
                style,
            )),
            WizardField::Workspace => lines.push(Line::styled(
                format!("{marker}Workspace: {}", first_line(w.workspace.lines())),
                style,
            )),
            WizardField::Template => lines.push(Line::styled(
                format!(
                    "{marker}Template: {} (Left/Right)",
                    TEMPLATE_NAMES[w.template_idx]
                ),
                style,
            )),
            WizardField::Runtime => lines.push(Line::styled(
                format!("{marker}Runtime: {} (Left/Right)", w.runtime.label()),
                style,
            )),
            WizardField::Model => lines.push(Line::styled(
                format!("{marker}Model (optional): {}", first_line(w.model.lines())),
                style,
            )),
            WizardField::Permission => lines.push(Line::styled(
                format!("{marker}Permission: {} (Left/Right)", w.permission.label()),
                style,
            )),
            WizardField::Purpose => lines.push(Line::styled(
                format!("{marker}Purpose: {}", first_line(w.purpose.lines())),
                style,
            )),
            WizardField::Program => lines.push(Line::styled(
                format!("{marker}Program: {}", first_line(w.custom_program.lines())),
                style,
            )),
            WizardField::CustomArgs => {
                lines.push(Line::styled(
                    format!(
                        "{marker}Arguments (one per line, Enter = next arg line, Tab = next field):"
                    ),
                    style,
                ));
                for l in w.custom_args.lines() {
                    lines.push(Line::styled(format!("    | {l}"), style));
                }
                if w.runtime == RuntimeKind::Acp {
                    lines.push(Line::styled(
                        "ACP mode: prompt is sent via session/prompt over stdio ({prompt} tokens ignored).",
                        theme::muted(),
                    ));
                    lines.push(Line::styled(
                        "e.g. `acp --bot my-bot` for Vali, `--experimental-acp` for Gemini.",
                        theme::muted(),
                    ));
                } else {
                    lines.push(Line::styled(
                        "Tokens: {prompt} (prompt file path), {workspace}, {run_dir}, {bot_dir},",
                        theme::muted(),
                    ));
                    lines.push(Line::styled(
                        "{system_prompt_file}, {session_id}, {permission}, {vali_executable}. No {prompt}: prompt via stdin.",
                        theme::muted(),
                    ));
                }
            }
            WizardField::Workflow => lines.push(Line::styled(
                format!(
                    "{marker}Workflow ('new simple' / 'new orchestrator' / path): {}",
                    first_line(w.forseti_workflow.lines())
                ),
                style,
            )),
            WizardField::Driver => lines.push(Line::styled(
                format!("{marker}Driver: {:?} (Left/Right)", w.driver),
                style,
            )),
            WizardField::Review => {}
        }
    }

    if let Some(err) = &w.error {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            format!("ERROR: {err}"),
            theme::needs_you_style(),
        ));
    }

    let title = format!(
        "New Bot Wizard — Runtime: {} (Tab next field, Left/Right options, Esc cancel)",
        w.runtime.label()
    );
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(&title, true))
            .wrap(Wrap { trim: false }),
        body,
    );
    frame.render_widget(
        Paragraph::new(
            "Create is explicit on the review screen. Runtime options are never hidden.",
        )
        .style(theme::muted()),
        footer,
    );
}

fn first_line(lines: &[String]) -> String {
    lines.first().cloned().unwrap_or_default()
}

fn review_lines(w: &crate::app::WizardState) -> (Vec<Line<'static>>, Option<String>) {
    let mut lines = Vec::new();
    let mut err = None;
    match w.draft_config() {
        Ok((cfg, _soul)) => {
            lines.push(Line::raw(format!("Name: {}", cfg.name)));
            lines.push(Line::raw(format!("Slug: {}", cfg.slug)));
            lines.push(Line::raw(format!("Workspace: {}", cfg.workspace.display())));
            lines.push(Line::raw(format!(
                "Template: {}",
                TEMPLATE_NAMES[w.template_idx]
            )));
            lines.push(Line::raw(format!("Runtime: {}", cfg.runtime.kind.label())));
            lines.push(Line::raw(format!(
                "Model: {}",
                cfg.runtime
                    .model
                    .clone()
                    .unwrap_or_else(|| "(default)".into())
            )));
            lines.push(Line::raw(format!(
                "Permission: {}",
                cfg.runtime.permission.label()
            )));
            if let Some(custom) = &cfg.runtime.custom {
                lines.push(Line::raw(format!("Program: {}", custom.program.display())));
                lines.push(Line::raw(format!("Arguments: {}", custom.args.join(" | "))));
            }
            if let Some(forseti) = &cfg.runtime.forseti {
                lines.push(Line::raw(format!(
                    "Workflow: {} (driver {:?})",
                    forseti.workflow.display(),
                    forseti.driver
                )));
            }
        }
        Err(e) => {
            err = Some(e.clone());
            lines.push(Line::styled(
                format!("Cannot create: {e}"),
                theme::needs_you_style(),
            ));
        }
    }
    let _ = RuntimeKind::Custom;
    (lines, err)
}
