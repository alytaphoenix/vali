//! Single theme module used by all screens. Status is always shown with text
//! labels in addition to color.

use ratatui::style::{Color, Modifier, Style};

use crate::runtime::RunStatus;

pub const FG: Color = Color::Rgb(0xe6, 0xed, 0xf3);
pub const MUTED: Color = Color::Rgb(0x9a, 0xa4, 0xb2);
pub const ACCENT: Color = Color::Rgb(0x6c, 0xb6, 0xff);
pub const SURFACE: Color = Color::Rgb(0x16, 0x21, 0x2b);
pub const GOOD: Color = Color::Rgb(0x6e, 0xd9, 0x8f);
pub const WARN: Color = Color::Rgb(0xe8, 0xb9, 0x5a);
pub const BAD: Color = Color::Rgb(0xf0, 0x76, 0x76);

pub fn base() -> Style {
    Style::default().fg(FG)
}

pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

pub fn accent() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

pub fn selected() -> Style {
    Style::default()
        .bg(SURFACE)
        .fg(ACCENT)
        .add_modifier(Modifier::BOLD)
}

pub fn status_style(status: RunStatus) -> Style {
    match status {
        RunStatus::Completed => Style::default().fg(GOOD),
        RunStatus::Running => Style::default().fg(ACCENT),
        RunStatus::NeedsYou | RunStatus::Queued => Style::default().fg(WARN),
        RunStatus::Failed | RunStatus::Interrupted | RunStatus::Cancelled => {
            Style::default().fg(BAD)
        }
        RunStatus::SkippedBusy => Style::default().fg(MUTED),
    }
}

pub fn needs_you_style() -> Style {
    Style::default().fg(WARN).add_modifier(Modifier::BOLD)
}
