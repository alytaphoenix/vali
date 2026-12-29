//! Terminal setup, panic-hook restoration, and the crossterm `EventStream`.
//!
//! Only used by the interactive TUI path; subcommands (`forseti-mcp`,
//! `webhook-mcp`, `webhook-send`) are dispatched before terminal setup.

use std::io::{self, Stdout};
use std::panic;

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

/// Restores the terminal on drop and via an installed panic hook.
pub struct TerminalGuard {
    restored: bool,
}

pub type ValiTerminal = Terminal<CrosstermBackend<Stdout>>;

impl TerminalGuard {
    /// Enable raw mode, enter the alternate screen, install panic-hook restore,
    /// and return `(guard, terminal)`.
    pub fn enter() -> io::Result<(Self, ValiTerminal)> {
        let prev_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let _ = restore_terminal();
            prev_hook(info);
        }));

        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok((Self { restored: false }, terminal))
    }

    pub fn restore(&mut self) {
        if !self.restored {
            let _ = restore_terminal();
            self.restored = true;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Restore raw mode, leave alternate screen, and disable bracketed paste/mouse.
pub fn restore_terminal() -> io::Result<()> {
    let _ = disable_raw_mode();
    execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    )
}
