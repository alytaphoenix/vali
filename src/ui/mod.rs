//! Pure Ratatui renderers. Nothing in `src/ui/` touches filesystem, process,
//! network, or redb — everything renders from `&App`.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::app::App;
use crate::theme;

pub mod approvals;
pub mod dashboard;
pub mod editor;
pub mod runs;
pub mod widgets;

pub fn render(frame: &mut Frame<'_>, app: &App) {
    let area = frame.area();
    match app.screen {
        crate::app::Screen::Dashboard => dashboard::render(frame, app, area),
        crate::app::Screen::NewWizard => dashboard::render_wizard(frame, app, area),
        crate::app::Screen::Editor => editor::render(frame, app, area),
        crate::app::Screen::Runs => runs::render(frame, app, area),
        crate::app::Screen::Approvals => approvals::render(frame, app, area),
    }

    if app.show_help {
        render_help(frame, area);
    }
    if app.confirm_quit {
        render_modal(
            frame,
            area,
            "Quit with active work?",
            "Active/queued runs will be cancelled.\n\nPress y to cancel work and quit, any other key to stay.",
        );
    }
    if app.confirm_retry_full_access {
        render_modal(
            frame,
            area,
            "Confirm Retry with FullAccess",
            "The exited process cannot receive approvals.\n\nRetrying starts a NEW run with FullAccess permissions.\n\nPress y to confirm, any other key to cancel.",
        );
    }
}

fn render_help(frame: &mut Frame<'_>, area: Rect) {
    let text = "\
Vali — Bot Command Center

Dashboard keys:
  n   New bot (wizard)        t   Test selected bot (fresh session)
  r   Run / queue prompt      s   Stop active work for bot
  e   Edit selected bot       a   Approvals / NeedsYou queue
  R   Runs / run history      /   Filter bot list
  Tab Cycle focus             Enter  Select / focus composer
  Up/Down Navigate            ?   Toggle this help
  q   Quit (confirms cancel   Ctrl+C  Quit
      if work is active)

Wizard: Tab/Shift+Tab moves fields. Left/Right cycle options.
Tab past the last field opens Review. Enter in Review creates the bot.

Approvals: f = Retry with FullAccess (asks confirmation),
d = Dismiss refusal, e = Edit settings, y/n = resolve Forseti gate.

Press Esc or ? to close this help.";
    render_modal(frame, area, "Help (?) — Esc to close", text);
}

fn render_modal(frame: &mut Frame<'_>, area: Rect, title: &str, body: &str) {
    let width = (area.width.saturating_sub(6)).clamp(20, 76).min(area.width);
    let height = (body.lines().count() as u16 + 4).min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let rect = Rect {
        x,
        y,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(title.to_string());
    frame.render_widget(
        Paragraph::new(body.to_string())
            .style(Style::default().fg(theme::FG))
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
}
