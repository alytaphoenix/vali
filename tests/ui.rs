//! Pure TUI rendering tests with `TestBackend` at 80x24 and 120x36.

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;
use uuid::Uuid;

use vali::app::{App, AppEvent, NeedsYouItem, Screen};
use vali::bot::{PermissionMode, RuntimeKind};
use vali::runtime::{RunRecord, RunStatus, Trigger};
use vali::store::{BotEntry, default_bot_config};

fn render_to_string(app: &App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| vali::ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            let cell = &buffer[(x, y)];
            line.push_str(cell.symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn fake_entry(name: &str, kind: RuntimeKind) -> BotEntry {
    let ws = tempfile::tempdir().unwrap().keep();
    let mut cfg = default_bot_config(name, ws, kind);
    cfg.runtime.permission = PermissionMode::Edit;
    BotEntry {
        slug: cfg.slug.clone(),
        dir: std::path::PathBuf::from("/nonexistent/bot/dir"),
        config: Some(cfg),
        error: None,
    }
}

#[test]
fn empty_state_points_to_n_and_supports_80x24() {
    let app = App::new();
    let text = render_to_string(&app, 80, 24);
    assert!(text.contains("No bots yet"), "empty state present: {text}");
    assert!(text.contains("Press n"), "points to n key");
    assert!(text.contains("q:quit"), "footer shows quit key");
}

#[test]
fn dashboard_shows_runtime_status_and_needs_you_at_both_sizes() {
    let mut app = App::new();
    let entry_a = fake_entry("alpha", RuntimeKind::Custom);
    let entry_b = fake_entry("beta", RuntimeKind::Forseti);
    let id_a = entry_a.config.as_ref().unwrap().id;

    let mut refusal = RunRecord::queued(
        Uuid::new_v4(),
        entry_a.config.as_ref().unwrap(),
        Trigger::Test,
        "refuse me".into(),
        chrono::Utc::now().timestamp_millis(),
    );
    refusal.status = RunStatus::NeedsYou;
    refusal.refusal_reason = Some("ask tool blocked".into());

    app.bots = vec![entry_a, entry_b];
    app.runs_by_bot.insert(id_a, vec![refusal]);
    app.active_run_ids = vec![Uuid::new_v4()];
    app.next_automations = vec!["2026-12-25 09:00 · morning (on)".into()];
    app.refresh_needs_you();
    assert_eq!(app.needs_you.len(), 1);

    for (w, h) in [(80u16, 24u16), (120u16, 36u16)] {
        let text = render_to_string(&app, w, h);
        assert!(text.contains("alpha"), "bot name visible at {w}x{h}");
        assert!(
            text.contains("NEEDS YOU"),
            "needs you badge visible at {w}x{h}"
        );
        assert!(text.contains("LISTENING"), "webhook status label visible");
        assert!(
            text.contains("morning"),
            "next automations visible at {w}x{h}"
        );
    }

    // Listener error is surfaced with text, not color-only.
    app.listener_error = Some("127.0.0.1:8788: Address already in use (os error 48)".into());
    app.listener_address.clear();
    let text = render_to_string(&app, 120, 36);
    assert!(
        text.contains("INBOUND DISABLED"),
        "listener error disables inbound label"
    );
    assert!(text.contains("8788"), "exact port shown");
}

#[test]
fn wizard_requires_explicit_review_and_writes_nothing_until_create() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new().with_effect_tx(tx);

    app.on_action(vali::app::Action::OpenWizard);
    assert_eq!(app.screen, Screen::NewWizard);
    assert!(!app.wizard.in_review);
    assert!(
        rx.try_recv().is_err(),
        "opening wizard dispatches no effects"
    );

    // Fill custom bot echo-like fields.
    app.wizard.name = ratatui_textarea::TextArea::new(vec!["echo".to_string()]);
    app.wizard.workspace = ratatui_textarea::TextArea::new(vec!["/tmp".to_string()]);
    app.wizard.runtime = RuntimeKind::Custom;
    app.wizard.custom_program = ratatui_textarea::TextArea::new(vec!["/bin/cat".to_string()]);
    app.wizard.custom_args = ratatui_textarea::TextArea::new(vec!["{prompt}".to_string()]);

    // No write effects dispatched while typing/choosing fields.
    app.on_action(vali::app::Action::WizardCycleNext); // Name -> not cycler; try runtime later

    // Advance to review.
    for _ in 0..12 {
        if app.wizard.in_review {
            break;
        }
        app.on_action(vali::app::Action::WizardFieldNext);
    }
    assert!(app.wizard.in_review, "must reach review screen");
    assert!(
        rx.try_recv().is_err(),
        "still no write effects before Create"
    );

    let rendered = render_to_string(&app, 120, 36);
    assert!(
        rendered.contains("Review before creating"),
        "review text visible: {rendered}"
    );

    app.on_action(vali::app::Action::WizardCreate);
    let sent = rx.try_recv().expect("Create dispatches CreateBot effect");
    match sent {
        vali::app::Effect::CreateBot { config, soul, .. } => {
            assert_eq!(config.name, "echo");
            assert_eq!(config.slug, "echo");
            assert_eq!(config.runtime.kind, RuntimeKind::Custom);
            let custom = config.runtime.custom.unwrap();
            assert_eq!(custom.program, std::path::PathBuf::from("/bin/cat"));
            assert_eq!(custom.args, vec!["{prompt}".to_string()]);
            assert!(soul.contains("Safety rules"));
        }
        other => panic!("expected CreateBot, got {other:?}"),
    }
}

#[test]
fn wizard_validation_errors_prevent_review_creation() {
    let mut app = App::new();
    app.on_action(vali::app::Action::OpenWizard);
    app.wizard.name = ratatui_textarea::TextArea::new(vec!["".to_string()]); // empty name
    app.wizard.workspace =
        ratatui_textarea::TextArea::new(vec!["/nonexistent/path/xyz".to_string()]);
    app.wizard.in_review = true;
    app.on_action(vali::app::Action::WizardCreate);
    assert!(
        !app.wizard.in_review,
        "validation failure returns to edit view"
    );
    assert!(app.wizard.error.is_some());
}

#[test]
fn needs_you_actions_expose_confirmation_dismiss_and_gates() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new().with_effect_tx(tx);
    let entry = fake_entry("refuser", RuntimeKind::Custom);
    let bot_id = entry.config.as_ref().unwrap().id;
    app.bots = vec![entry];
    let run_id = Uuid::new_v4();
    app.needs_you = vec![NeedsYouItem::CliRefusal {
        bot_id,
        bot_name: "refuser".into(),
        run_id,
        reason: "bash denied by policy".into(),
    }];
    app.screen = Screen::Approvals;

    let rendered = render_to_string(&app, 120, 36);
    assert!(
        rendered.contains("EXITED"),
        "explicitly says process has exited"
    );
    assert!(rendered.contains("Retry with FullAccess"));
    assert!(rendered.contains("Dismiss"));
    assert!(rendered.contains("cannot deliver") || rendered.contains("cannot receive"));

    // Retry with FullAccess requires explicit confirmation.
    app.on_action(vali::app::Action::RetryFullAccessSelected);
    assert!(app.confirm_retry_full_access, "confirmation modal shown");
    assert!(rx.try_recv().is_err(), "no effect before confirming");
    let modal = render_to_string(&app, 120, 36);
    assert!(modal.contains("Confirm Retry with FullAccess"));

    // Cancel confirmation.
    app.on_action(vali::app::Action::QuitCancel);
    assert!(!app.confirm_retry_full_access);
    assert!(rx.try_recv().is_err());

    // Confirm now dispatches RetryRunFullAccess.
    app.on_action(vali::app::Action::RetryFullAccessSelected);
    app.on_action(vali::app::Action::ConfirmRetryFullAccess);
    match rx.try_recv().unwrap() {
        vali::app::Effect::RetryRunFullAccess {
            bot_id: b,
            run_id: r,
        } => {
            assert_eq!(b, bot_id);
            assert_eq!(r, run_id);
        }
        other => panic!("expected RetryRunFullAccess, got {other:?}"),
    }

    // Dismiss dispatches DismissRefusal.
    app.on_action(vali::app::Action::DismissSelectedRefusal);
    match rx.try_recv().unwrap() {
        vali::app::Effect::DismissRefusal {
            bot_id: b,
            run_id: r,
        } => {
            assert_eq!(b, bot_id);
            assert_eq!(r, run_id);
        }
        other => panic!("expected DismissRefusal, got {other:?}"),
    }
}

#[test]
fn editor_renders_all_eight_tabs_and_help_overlay_at_both_sizes() {
    let mut app = App::new();
    let entry = fake_entry("editme", RuntimeKind::Custom);
    let bot = entry.config.clone().unwrap();
    app.editor = Some(vali::app::EditorState::new(
        bot,
        "SOUL TEXT".to_string(),
        "MEMORY TEXT".to_string(),
    ));
    app.screen = Screen::Editor;

    for tab in 0..vali::app::EDITOR_TABS.len() {
        app.editor.as_mut().unwrap().tab = tab;
        for (w, h) in [(80u16, 24u16), (120u16, 36u16)] {
            let _ = render_to_string(&app, w, h);
        }
    }

    app.show_help = true;
    let text = render_to_string(&app, 80, 24);
    assert!(text.contains("Help"), "help overlay renders");
}

#[test]
fn quit_confirmation_appears_only_with_active_work() {
    let mut app = App::new();
    app.active_run_ids.clear();
    app.on_action(vali::app::Action::QuitRequest);
    assert!(app.should_quit, "idle app quits immediately");

    let mut app2 = App::new();
    app2.active_run_ids = vec![Uuid::new_v4()];
    app2.on_action(vali::app::Action::QuitRequest);
    assert!(
        !app2.should_quit,
        "app with active work does not quit immediately"
    );
    assert!(app2.confirm_quit);
    app2.on_event(AppEvent::Action(vali::app::Action::QuitCancel));
    assert!(!app2.confirm_quit);
}

#[test]
fn home_screen_renders_completed_answer_text_at_80x24_and_120x36() {
    let mut app = App::new();
    let entry = fake_entry("echo", RuntimeKind::Custom);
    let cfg = entry.config.clone().unwrap();
    app.bots = vec![entry];
    app.focus = vali::app::Focus::BotList;
    let mut run = RunRecord::queued(
        Uuid::new_v4(),
        &cfg,
        Trigger::HomeChat,
        "hello vali".into(),
        chrono::Utc::now().timestamp_millis(),
    );
    run.status = RunStatus::Completed;
    run.started_at_ms = Some(chrono::Utc::now().timestamp_millis());
    run.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
    run.answer = "hello vali assistant reply".to_string();
    app.runs_by_bot.insert(cfg.id, vec![run]);
    for (w, h) in [(80u16, 24u16), (120u16, 36u16)] {
        let text = render_to_string(&app, w, h);
        assert!(
            text.contains("hello vali assistant reply"),
            "answer visible in Home at {w}x{h}: {text}"
        );
    }
}

#[test]
fn dashboard_footer_never_clips_quit_and_help_at_80_cols() {
    let mut app = App::new();
    app.status_message = "x".repeat(200);
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| vali::ui::render(f, &app)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    for y in 0..24 {
        for x in 0..80 {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    assert!(text.contains("q:quit"), "{text}");
    assert!(text.contains("?:help"), "{text}");
}

#[test]
fn wizard_prefilled_textareas_append_at_cursor_end_on_navigation() {
    let mut app = App::new();
    app.on_action(vali::app::Action::OpenWizard);
    // Type name and advance to Workspace (pre-filled with "/tmp").
    for ch in "mybot".chars() {
        app.on_event(AppEvent::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(ch),
            crossterm::event::KeyModifiers::NONE,
        )));
    }
    app.on_action(vali::app::Action::WizardFieldNext);
    assert_eq!(
        app.wizard.current_field(),
        vali::app::WizardField::Workspace
    );
    // Typing immediately without Ctrl+E must append after /tmp, not prepend.
    for ch in "/sub".chars() {
        app.on_event(AppEvent::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(ch),
            crossterm::event::KeyModifiers::NONE,
        )));
    }
    assert_eq!(app.wizard.workspace.lines()[0], "/tmp/sub");
}

#[test]
fn editor_tab_switch_and_open_editor_clear_one_time_token() {
    let mut app = App::new();
    let entry = fake_entry("tokenbot", RuntimeKind::Custom);
    let bot = entry.config.clone().unwrap();
    app.last_one_time_token = Some("vali_secret_token".into());
    app.editor = Some(vali::app::EditorState::new(
        bot.clone(),
        String::new(),
        String::new(),
    ));
    app.screen = Screen::Editor;
    app.on_action(vali::app::Action::NextEditorTab);
    assert!(app.last_one_time_token.is_none(), "tab switch clears token");

    app.last_one_time_token = Some("vali_secret_token".into());
    app.on_effect_outcome(vali::app::EffectOutcome::OpenEditor {
        bot,
        soul: String::new(),
        memory: String::new(),
    });
    assert!(
        app.last_one_time_token.is_none(),
        "open editor clears prior token"
    );
}
