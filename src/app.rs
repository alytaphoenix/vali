//! Application state and action reducer.
//!
//! `App` owns `Screen`, `Focus`, `Action`, and `AppEvent`. `App::apply` mutates
//! state and dispatches async effects over a channel (when attached); all UI
//! rendering in `crate::ui` is pure over this state and does no I/O.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_textarea::{CursorMove, Input, TextArea};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::bot::{
    BotConfig, CustomCommand, DriverKind, EmbeddedProvider, ForsetiConfig, McpServer,
    OutboundWebhook, PermissionMode, RuntimeConfig, RuntimeKind, WebhookConfig,
};
use crate::prompt;
use crate::runtime::{RunRecord, RunStatus, RuntimeEvent, Trigger};
use crate::store::{BotEntry, default_bot_config, slugify};

/// Top-level screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Dashboard,
    NewWizard,
    Editor,
    Runs,
    Approvals,
}

/// Dashboard focus regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    BotList,
    HomeComposer,
    StatusRail,
}

impl Focus {
    pub fn next(self) -> Self {
        match self {
            Focus::BotList => Focus::HomeComposer,
            Focus::HomeComposer => Focus::StatusRail,
            Focus::StatusRail => Focus::BotList,
        }
    }
}

/// New-bot wizard step/field focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardField {
    Name,
    Workspace,
    Template,
    Runtime,
    Model,
    Permission,
    Purpose,
    // Conditional: Custom
    Program,
    CustomArgs,
    // Conditional: Forseti
    Workflow,
    Driver,
    Review,
}

/// New-bot wizard state. No writes happen until `Create` is confirmed from the
/// review view.
#[derive(Debug)]
pub struct WizardState {
    pub name: TextArea<'static>,
    pub workspace: TextArea<'static>,
    pub model: TextArea<'static>,
    pub purpose: TextArea<'static>,
    pub template_idx: usize,
    pub runtime: RuntimeKind,
    pub permission: PermissionMode,
    pub custom_program: TextArea<'static>,
    pub custom_args: TextArea<'static>,
    pub forseti_workflow: TextArea<'static>,
    pub driver: DriverKind,
    pub field_index: usize,
    pub in_review: bool,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

/// Field choices for runtime cycling in the wizard.
pub const RUNTIME_ORDER: [RuntimeKind; 7] = [
    RuntimeKind::Pi,
    RuntimeKind::OpenCode,
    RuntimeKind::Omp,
    RuntimeKind::Vibe,
    RuntimeKind::Custom,
    RuntimeKind::Forseti,
    RuntimeKind::Acp,
];

pub const DRIVER_ORDER: [DriverKind; 6] = [
    DriverKind::Embedded,
    DriverKind::Pi,
    DriverKind::OpenCode,
    DriverKind::Omp,
    DriverKind::Vibe,
    DriverKind::Custom,
];

pub const TEMPLATE_NAMES: [&str; 4] = [
    "general-assistant",
    "repo-maintainer",
    "research-digest",
    "forseti-orchestrator",
];

impl Default for WizardState {
    fn default() -> Self {
        Self::new()
    }
}

impl WizardState {
    pub fn new() -> Self {
        let mut workspace = TextArea::new(vec!["/tmp".to_string()]);
        workspace.set_placeholder_text("Existing workspace directory");
        Self {
            name: TextArea::new(vec![String::new()]),
            workspace,
            model: TextArea::new(vec![String::new()]),
            purpose: TextArea::new(vec![String::new()]),
            template_idx: 0,
            runtime: RuntimeKind::Custom,
            permission: PermissionMode::ReadOnly,
            custom_program: TextArea::new(vec![String::new()]),
            custom_args: TextArea::new(vec!["{prompt}".to_string()]),
            forseti_workflow: TextArea::new(vec!["new simple".to_string()]),
            driver: DriverKind::Embedded,
            field_index: 0,
            in_review: false,
            warnings: Vec::new(),
            error: None,
        }
    }

    /// Ordered fields given the selected runtime.
    pub fn fields(&self) -> Vec<WizardField> {
        let mut f = vec![
            WizardField::Name,
            WizardField::Workspace,
            WizardField::Template,
            WizardField::Runtime,
            WizardField::Model,
            WizardField::Permission,
            WizardField::Purpose,
        ];
        match self.runtime {
            RuntimeKind::Custom | RuntimeKind::Acp => {
                f.push(WizardField::Program);
                f.push(WizardField::CustomArgs);
            }
            RuntimeKind::Forseti => {
                f.push(WizardField::Workflow);
                f.push(WizardField::Driver);
            }
            _ => {}
        }
        f
    }

    pub fn current_field(&self) -> WizardField {
        let fields = self.fields();
        fields
            .get(self.field_index)
            .cloned()
            .unwrap_or(WizardField::Review)
    }

    pub fn active_textarea(&self, field: &WizardField) -> Option<&TextArea<'static>> {
        match field {
            WizardField::Name => Some(&self.name),
            WizardField::Workspace => Some(&self.workspace),
            WizardField::Model => Some(&self.model),
            WizardField::Purpose => Some(&self.purpose),
            WizardField::Program => Some(&self.custom_program),
            WizardField::CustomArgs => Some(&self.custom_args),
            WizardField::Workflow => Some(&self.forseti_workflow),
            _ => None,
        }
    }

    pub fn active_textarea_mut(&mut self, field: &WizardField) -> Option<&mut TextArea<'static>> {
        match field {
            WizardField::Name => Some(&mut self.name),
            WizardField::Workspace => Some(&mut self.workspace),
            WizardField::Model => Some(&mut self.model),
            WizardField::Purpose => Some(&mut self.purpose),
            WizardField::Program => Some(&mut self.custom_program),
            WizardField::CustomArgs => Some(&mut self.custom_args),
            WizardField::Workflow => Some(&mut self.forseti_workflow),
            _ => None,
        }
    }

    /// Place the cursor at the end of the active pre-filled textarea so typing appends.
    pub fn focus_cursor_end(&mut self) {
        let field = self.current_field();
        if let Some(ta) = self.active_textarea_mut(&field) {
            ta.move_cursor(CursorMove::Bottom);
            ta.move_cursor(CursorMove::End);
        }
    }

    /// Build a candidate config (in memory only — no writes).
    pub fn draft_config(&self) -> Result<(BotConfig, String), String> {
        let name = line_of(&self.name);
        if name.trim().is_empty() {
            return Err("Name must not be empty".into());
        }
        let workspace = PathBuf::from(line_of(&self.workspace));
        if !workspace.is_dir() {
            return Err(format!(
                "Workspace directory does not exist: {}",
                workspace.display()
            ));
        }
        let slug = slugify(&name);
        let model = non_empty(&line_of(&self.model));

        let runtime = RuntimeConfig {
            kind: self.runtime,
            model,
            permission: self.permission,
            custom: if matches!(self.runtime, RuntimeKind::Custom | RuntimeKind::Acp) {
                Some(CustomCommand {
                    program: PathBuf::from(line_of(&self.custom_program)),
                    args: self
                        .custom_args
                        .lines()
                        .iter()
                        .map(|l| l.trim_end().to_string())
                        .filter(|l| !l.is_empty())
                        .collect(),
                })
            } else {
                None
            },
            forseti: if self.runtime == RuntimeKind::Forseti {
                let wf_text = line_of(&self.forseti_workflow);
                let path = if wf_text.trim().is_empty() || wf_text.starts_with("new ") {
                    // Placeholder resolved at creation time when scaffolds are written.
                    PathBuf::from("workflows/main.forseti.json")
                } else {
                    PathBuf::from(wf_text)
                };
                Some(ForsetiConfig {
                    workflow: path,
                    driver: self.driver,
                    database: None,
                    embedded: Some(EmbeddedProvider::default()),
                })
            } else {
                None
            },
            mcp_servers: Vec::new(),
        };

        let mut config = BotConfig {
            version: 1,
            id: Uuid::new_v4(),
            name: name.clone(),
            slug,
            workspace,
            runtime,
            automations: Vec::new(),
            schedules_paused: false,
            webhooks: WebhookConfig::default(),
        };
        config.normalize();

        let tmpl_name = TEMPLATE_NAMES
            .get(self.template_idx)
            .copied()
            .unwrap_or("general-assistant");
        let mut soul = prompt::template(tmpl_name)
            .map(|t| t.soul)
            .unwrap_or_else(|| prompt::templates()[0].soul.clone())
            .to_string();
        let purpose = line_of(&self.purpose);
        if !purpose.is_empty() {
            soul.push_str(&format!("\n## Purpose\n\n{purpose}\n"));
        }

        // Workflow file must exist for Forseti config validation (unless scaffold-created).
        if let Some(fcfg) = &config.runtime.forseti {
            let wf_path = if fcfg.workflow.is_absolute() {
                fcfg.workflow.clone()
            } else {
                config.workspace.join(&fcfg.workflow)
            };
            if !wf_path.is_file() {
                // Placeholder for scaffold: validate via direct checks instead of file check.
                let mut probe = config.clone();
                probe.runtime.forseti.as_mut().unwrap().workflow =
                    PathBuf::from("placeholder.json");
                validate_custom_minus_workflow(&probe)?;
                return Ok((config, soul));
            }
        }
        config.validate().map_err(|e| e.to_string())?;
        Ok((config, soul))
    }
}

fn validate_custom_minus_workflow(config: &BotConfig) -> Result<(), String> {
    // Validate everything except a not-yet-created scaffold workflow file.
    let mut copy = config.clone();
    copy.runtime.kind = RuntimeKind::Pi;
    copy.runtime.forseti = None;
    copy.validate().map_err(|e| e.to_string())?;
    // Explicit workflow path must not contain `..`.
    if let Some(fcfg) = &config.runtime.forseti {
        crate::bot::validate_managed_path(&fcfg.workflow).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn line_of(area: &TextArea<'_>) -> String {
    area.lines().first().cloned().unwrap_or_default()
}

fn non_empty(s: &str) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s.trim().to_string())
    }
}

/// Editor tab set per plan §8.
pub const EDITOR_TABS: [&str; 8] = [
    "Overview",
    "SOUL",
    "Memory",
    "Skills & MCP",
    "Webhooks",
    "Automations",
    "Workflow",
    "Settings",
];

/// Editor state holding a working copy plus textareas.
#[derive(Debug)]
pub struct EditorState {
    pub bot: BotConfig,
    pub tab: usize,
    pub soul: TextArea<'static>,
    pub memory: TextArea<'static>,
    pub field_cursor: usize,
    pub status: String,
    pub form_name: TextArea<'static>,
    pub form_value: TextArea<'static>,
    pub compact_proposal: Option<String>,
    pub confirm_compact: bool,
}

impl EditorState {
    pub fn new(bot: BotConfig, soul: String, memory: String) -> Self {
        Self {
            bot,
            tab: 0,
            soul: TextArea::new(soul.lines().map(str::to_string).collect()),
            memory: TextArea::new(memory.lines().map(str::to_string).collect()),
            field_cursor: 0,
            status: String::new(),
            form_name: TextArea::new(vec![String::new()]),
            form_value: TextArea::new(vec![String::new()]),
            compact_proposal: None,
            confirm_compact: false,
        }
    }

    pub fn active_textarea_mut(&mut self) -> Option<&mut TextArea<'static>> {
        match self.tab {
            1 => Some(&mut self.soul),
            2 => Some(&mut self.memory),
            _ => None,
        }
    }
}

/// A NeedsYou row on the dashboard/approvals queue.
#[derive(Debug, Clone)]
pub enum NeedsYouItem {
    /// Exited CLI refusal stored on a RunRecord.
    CliRefusal {
        bot_id: Uuid,
        bot_name: String,
        run_id: Uuid,
        reason: String,
    },
    /// Live Forseti gate on a run with `forseti_run_id`.
    ForsetiGate {
        bot_id: Uuid,
        bot_name: String,
        run_id: Uuid,
        forseti_run_id: Uuid,
        kind: GateKind,
        summary: String,
    },
}

/// Kind of Forseti gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateKind {
    Approval(String),
    HumanGate(String),
    Review(String),
}

/// Async effects dispatched by `App::apply` and executed by `main`'s effect worker.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Effect {
    CreateBot {
        config: BotConfig,
        soul: String,
        workflow_spec: Option<WorkflowSpec>,
    },
    RefreshBots,
    RefreshRuns {
        bot_id: Uuid,
    },
    SendMessage {
        bot_id: Uuid,
        prompt: String,
        trigger: Trigger,
    },
    StopBot {
        bot_id: Uuid,
    },
    CancelRun {
        run_id: Uuid,
    },
    RetryRun {
        bot_id: Uuid,
        run_id: Uuid,
    },
    RetryRunFullAccess {
        bot_id: Uuid,
        run_id: Uuid,
    },
    DismissRefusal {
        bot_id: Uuid,
        run_id: Uuid,
    },
    OpenEditor {
        bot_id: Uuid,
    },
    SaveEditor {
        bot: BotConfig,
        soul: String,
        memory: String,
        save_memory: bool,
    },
    DeleteBot {
        bot_id: Uuid,
        confirmed: bool,
    },
    EnableOrRotateInbound {
        bot_id: Uuid,
    },
    DisableInbound {
        bot_id: Uuid,
    },
    AddOutbound {
        bot_id: Uuid,
        hook: OutboundWebhook,
    },
    RemoveOutbound {
        bot_id: Uuid,
        name: String,
    },
    AddAutomation {
        bot_id: Uuid,
        name: String,
        prompt: String,
        cron: String,
    },
    RemoveAutomation {
        bot_id: Uuid,
        automation_id: Uuid,
    },
    ToggleAutomation {
        bot_id: Uuid,
        automation_id: Uuid,
    },
    AddSkill {
        bot_id: Uuid,
        name: String,
        content: String,
    },
    AddMcpServer {
        bot_id: Uuid,
        server: McpServer,
    },
    ImportWorkflow {
        bot_id: Uuid,
        source: PathBuf,
    },
    CompactMemory {
        bot_id: Uuid,
    },
    ResolveGate {
        item: NeedsYouItem,
        approved: bool,
        note: String,
    },
    RefreshApprovals,
}

/// Workflow creation spec for the wizard's `new simple` / `new orchestrator` / import options.
#[derive(Debug, Clone)]
pub enum WorkflowSpec {
    NewSimple { driver: DriverKind },
    NewOrchestrator,
    Import { source: PathBuf, driver: DriverKind },
}

/// Results posted back from background effects.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum EffectOutcome {
    OpenEditor {
        bot: BotConfig,
        soul: String,
        memory: String,
    },
    BotsLoaded {
        bots: Vec<BotEntry>,
        runs_by_bot: BTreeMap<Uuid, Vec<RunRecord>>,
        memory_and_soul: BTreeMap<Uuid, (String, String)>,
    },
    RunsLoaded {
        bot_id: Uuid,
        runs: Vec<RunRecord>,
        stderr_tail: BTreeMap<Uuid, String>,
        events: BTreeMap<Uuid, Vec<RuntimeEvent>>,
    },
    BotCreated {
        slug: String,
        message: String,
    },
    TokenRotated {
        bot_id: Uuid,
        token: String,
    },
    CompactProposal {
        bot_id: Uuid,
        proposal: String,
    },
    Message {
        text: String,
        is_error: bool,
    },
    Dismissed {
        bot_id: Uuid,
        run_id: Uuid,
    },
}

/// Events fed into `App::apply` from keyboard, background tasks, or effects.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum AppEvent {
    Key(KeyEvent),
    Action(Action),
    Effect(EffectOutcome),
    RuntimeEvent(RuntimeEvent),
    Tick,
}

/// Keyboard-derived actions.
#[derive(Debug)]
pub enum Action {
    QuitRequest,
    QuitConfirm,
    QuitCancel,
    FocusNext,
    MoveUp,
    MoveDown,
    Select,
    OpenWizard,
    WizardCancel,
    WizardFieldNext,
    WizardFieldPrev,
    WizardCyclePrev,
    WizardCycleNext,
    WizardBackToEdit,
    WizardCreate,
    TestSelected,
    RunOrQueue,
    StopSelected,
    OpenEditor,
    OpenApprovals,
    OpenRuns,
    Back,
    ToggleHelp,
    StartFilter,
    ClearFilter,
    NewChat,
    SaveEditor,
    NextEditorTab,
    PrevEditorTab,
    EditorConfirmCompact,
    EditorCancelCompact,
    DismissSelectedRefusal,
    RetryFullAccessSelected,
    ConfirmRetryFullAccess,
    CancelConfirm,
    EnableInboundSelected,
    DisableInboundSelected,
    RotateTokenSelected,
    QueuePrompt { bot_id: Uuid, text: String },
    SendComposer { text: String },
    RetryRunSelected,
    EditorRotateToken,
    ResolveSelectedGate { approved: bool },
    ImportWorkflow,
    OpenHelpRuns,
}

/// Main application state (pure, unit-testable without I/O).
pub struct App {
    pub screen: Screen,
    pub focus: Focus,
    pub bots: Vec<BotEntry>,
    pub selected: usize,
    pub filter: String,
    pub filtering: bool,
    pub composer: TextArea<'static>,
    pub home_transcript: BTreeMap<Uuid, Vec<String>>,
    pub runs_by_bot: BTreeMap<Uuid, Vec<RunRecord>>,
    pub soul_memory: BTreeMap<Uuid, (String, String)>,
    pub runs_selected: usize,
    pub run_events: BTreeMap<Uuid, Vec<RuntimeEvent>>,
    pub run_stderr: BTreeMap<Uuid, String>,
    pub needs_you: Vec<NeedsYouItem>,
    pub approvals_selected: usize,
    pub editor: Option<EditorState>,
    pub wizard: WizardState,
    pub listener_error: Option<String>,
    pub listener_address: String,
    pub next_automations: Vec<String>,
    pub active_run_ids: Vec<Uuid>,
    pub confirm_quit: bool,
    pub confirm_delete: bool,
    pub confirm_retry_full_access: bool,
    pub show_help: bool,
    pub should_quit: bool,
    pub status_message: String,
    pub last_one_time_token: Option<String>,
    pub effect_tx: Option<mpsc::UnboundedSender<Effect>>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            screen: Screen::Dashboard,
            focus: Focus::BotList,
            bots: Vec::new(),
            selected: 0,
            filter: String::new(),
            filtering: false,
            composer: TextArea::new(vec![String::new()]),
            home_transcript: BTreeMap::new(),
            runs_by_bot: BTreeMap::new(),
            soul_memory: BTreeMap::new(),
            runs_selected: 0,
            run_events: BTreeMap::new(),
            run_stderr: BTreeMap::new(),
            needs_you: Vec::new(),
            approvals_selected: 0,
            editor: None,
            wizard: WizardState::new(),
            listener_error: None,
            listener_address: "127.0.0.1:8788".to_string(),
            next_automations: Vec::new(),
            active_run_ids: Vec::new(),
            confirm_quit: false,
            confirm_delete: false,
            confirm_retry_full_access: false,
            show_help: false,
            should_quit: false,
            status_message: String::new(),
            last_one_time_token: None,
            effect_tx: None,
        }
    }

    pub fn with_effect_tx(mut self, tx: mpsc::UnboundedSender<Effect>) -> Self {
        self.effect_tx = Some(tx);
        self
    }

    pub fn selected_bot(&self) -> Option<&BotConfig> {
        self.filtered_bots()
            .get(self.selected)
            .and_then(|b| b.config.as_ref())
    }

    pub fn filtered_bots(&self) -> Vec<&BotEntry> {
        let needle = self.filter.to_ascii_lowercase();
        self.bots
            .iter()
            .filter(|e| {
                needle.is_empty()
                    || e.display_name().to_ascii_lowercase().contains(&needle)
                    || e.slug.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    }

    pub fn dispatch_effect(&self, effect: Effect) {
        if let Some(tx) = &self.effect_tx {
            let _ = tx.send(effect);
        }
    }

    /// Whether any bot has unread NeedsYou items.
    pub fn needs_you_count_for(&self, bot_id: Uuid) -> usize {
        self.needs_you
            .iter()
            .filter(|i| match i {
                NeedsYouItem::CliRefusal { bot_id: id, .. }
                | NeedsYouItem::ForsetiGate { bot_id: id, .. } => *id == bot_id,
            })
            .count()
    }

    /// Recompute the NeedsYou queue from loaded runs (CLI refusals).
    pub fn refresh_needs_you(&mut self) {
        let mut items = Vec::new();
        for bot_entry in &self.bots {
            let Some(cfg) = &bot_entry.config else {
                continue;
            };
            if let Some(runs) = self.runs_by_bot.get(&cfg.id) {
                for run in runs {
                    if run.status == RunStatus::NeedsYou {
                        if let Some(reason) = &run.refusal_reason {
                            items.push(NeedsYouItem::CliRefusal {
                                bot_id: cfg.id,
                                bot_name: cfg.name.clone(),
                                run_id: run.id,
                                reason: reason.clone(),
                            });
                        } else {
                            items.push(NeedsYouItem::ForsetiGate {
                                bot_id: cfg.id,
                                bot_name: cfg.name.clone(),
                                run_id: run.id,
                                forseti_run_id: run.forseti_run_id.unwrap_or(run.id),
                                kind: GateKind::Approval("live".into()),
                                summary: format!("Live run {} awaiting you", run.id),
                            });
                        }
                    }
                }
            }
        }
        self.needs_you = items;
    }

    /// Convert an event to an action (pure key mapping), then apply it.
    pub fn on_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Key(key) => {
                if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
                    return;
                }
                if self.show_help {
                    if matches!(
                        key.code,
                        KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
                    ) {
                        self.show_help = false;
                    }
                    return;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    self.on_action(Action::QuitRequest);
                    return;
                }
                if self.filtering {
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter => self.filtering = false,
                        KeyCode::Backspace => {
                            self.filter.pop();
                        }
                        KeyCode::Char(c) => self.filter.push(c),
                        _ => {}
                    }
                    return;
                }
                if let Some(action) = self.key_to_action(key) {
                    self.on_action(action);
                } else {
                    self.forward_text_key(key);
                }
            }
            AppEvent::Action(action) => self.on_action(action),
            AppEvent::Effect(outcome) => self.on_effect_outcome(outcome),
            AppEvent::RuntimeEvent(ev) => {
                let _ = ev;
            }
            AppEvent::Tick => {}
        }
    }

    /// Handle an async effect result.
    pub fn on_effect_outcome(&mut self, outcome: EffectOutcome) {
        match outcome {
            EffectOutcome::OpenEditor { bot, soul, memory } => {
                self.last_one_time_token = None;
                self.editor = Some(EditorState::new(bot, soul, memory));
                self.screen = Screen::Editor;
            }
            EffectOutcome::BotsLoaded {
                bots,
                runs_by_bot,
                memory_and_soul,
            } => {
                self.bots = bots;
                self.runs_by_bot = runs_by_bot;
                self.soul_memory = memory_and_soul;
                if self.selected >= self.bots.len().max(1) {
                    self.selected = 0;
                }
                self.recompute_automation_rail();
                self.refresh_needs_you();
            }
            EffectOutcome::RunsLoaded {
                bot_id,
                runs,
                stderr_tail,
                events,
            } => {
                self.runs_by_bot.insert(bot_id, runs);
                self.run_stderr = stderr_tail;
                for (id, ev) in events {
                    self.run_events.insert(id, ev);
                }
                self.refresh_needs_you();
            }
            EffectOutcome::BotCreated { slug, message } => {
                self.status_message = message;
                self.screen = Screen::Dashboard;
                self.focus = Focus::HomeComposer;
                // Select the newly created bot in the list.
                if let Some(pos) = self.bots.iter().position(|b| b.slug == slug) {
                    self.selected = pos;
                }
                self.dispatch_effect(Effect::RefreshBots);
            }
            EffectOutcome::TokenRotated { token, .. } => {
                self.status_message =
                    "New bearer token (copy now — only its digest is stored)".to_string();
                self.last_one_time_token = Some(token);
            }
            EffectOutcome::CompactProposal {
                bot_id: _,
                proposal,
            } => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.compact_proposal = Some(proposal);
                    ed.confirm_compact = true;
                }
            }
            EffectOutcome::Message { text, is_error } => {
                self.status_message = text.clone();
                if let Some(ed) = self.editor.as_mut() {
                    ed.status = text.clone();
                }
                if !is_error {
                    if self.screen == Screen::Editor
                        && let Some(ed) = &self.editor
                    {
                        let id = ed.bot.id;
                        self.dispatch_effect(Effect::OpenEditor { bot_id: id });
                    }
                    self.dispatch_effect(Effect::RefreshBots);
                    if let Some(bot) = self.selected_bot() {
                        self.dispatch_effect(Effect::RefreshRuns { bot_id: bot.id });
                    }
                }
            }
            EffectOutcome::Dismissed { bot_id, run_id } => {
                self.needs_you.retain(|i| {
                    !matches!(i, NeedsYouItem::CliRefusal { bot_id: b, run_id: r, .. } if *b == bot_id && *r == run_id)
                });
                self.status_message = format!("Dismissed refusal {run_id}");
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::RefreshRuns { bot_id: bot.id });
                }
            }
        }
    }

    fn key_to_action(&mut self, key: KeyEvent) -> Option<Action> {
        // Confirmation dialogs capture keys first.
        if self.confirm_quit {
            return Some(match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Action::QuitConfirm,
                _ => Action::QuitCancel,
            });
        }
        if self.confirm_retry_full_access {
            return Some(match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Action::ConfirmRetryFullAccess,
                _ => Action::CancelConfirm,
            });
        }

        // Text-editing contexts capture printable keys and Enter/Tab when editing textareas.
        match self.screen {
            Screen::NewWizard => {
                if self.wizard.in_review {
                    return match key.code {
                        KeyCode::Enter => Some(Action::WizardCreate),
                        KeyCode::Esc | KeyCode::Left => Some(Action::WizardBackToEdit),
                        KeyCode::Char('q') => Some(Action::QuitRequest),
                        _ => None,
                    };
                }
                let field = self.wizard.current_field();
                let is_text = self.wizard.active_textarea(&field).is_some();
                if key.code == KeyCode::Tab || (key.code == KeyCode::Down && is_text) {
                    return Some(Action::WizardFieldNext);
                }
                if key.code == KeyCode::BackTab || (key.code == KeyCode::Up && is_text) {
                    return Some(Action::WizardFieldPrev);
                }
                if is_text {
                    if key.code == KeyCode::Esc {
                        return Some(Action::WizardCancel);
                    }
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('s')
                    {
                        return Some(Action::WizardFieldNext);
                    }
                    return None; // forwarded to textarea
                }
                match key.code {
                    KeyCode::Left | KeyCode::Char('h') => Some(Action::WizardCyclePrev),
                    KeyCode::Right | KeyCode::Char('l') => Some(Action::WizardCycleNext),
                    KeyCode::Enter => Some(Action::WizardFieldNext),
                    KeyCode::Esc => Some(Action::WizardCancel),
                    KeyCode::Char('q') => Some(Action::QuitRequest),
                    _ => None,
                }
            }
            Screen::Editor => {
                if let Some(ed) = &self.editor
                    && ed.confirm_compact
                {
                    return Some(match key.code {
                        KeyCode::Enter | KeyCode::Char('y') => Action::EditorConfirmCompact,
                        _ => Action::EditorCancelCompact,
                    });
                }
                // Textareas on tabs 1 (SOUL) and 2 (Memory) capture keys.
                if matches!(self.editor.as_ref().map(|e| e.tab), Some(1 | 2)) {
                    match key.code {
                        KeyCode::Esc => return Some(Action::Back),
                        KeyCode::F(2) => return Some(Action::SaveEditor),
                        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            return Some(Action::PrevEditorTab);
                        }
                        _ => {
                            if key.modifiers.contains(KeyModifiers::CONTROL)
                                && key.code == KeyCode::Char('n')
                            {
                                return Some(Action::NextEditorTab);
                            }
                            if key.modifiers.contains(KeyModifiers::CONTROL)
                                && key.code == KeyCode::Char('p')
                            {
                                return Some(Action::PrevEditorTab);
                            }
                            return None;
                        }
                    }
                }
                match key.code {
                    KeyCode::Tab => Some(Action::NextEditorTab),
                    KeyCode::BackTab => Some(Action::PrevEditorTab),
                    KeyCode::Left => Some(Action::PrevEditorTab),
                    KeyCode::Right => Some(Action::NextEditorTab),
                    KeyCode::Esc | KeyCode::Char('q') => Some(Action::Back),
                    KeyCode::Char('s') => Some(Action::SaveEditor),
                    KeyCode::Char('c') if self.editor.as_ref().map(|e| e.tab) == Some(2) => {
                        self.dispatch_effect_from_key_compact();
                        None
                    }
                    KeyCode::Char('t') => Some(Action::EditorRotateToken),
                    KeyCode::Char('i') => self.editor_inbound_action(true),
                    KeyCode::Char('d') => self.editor_inbound_action(false),
                    KeyCode::Char('m') => Some(Action::ImportWorkflow),
                    _ => None,
                }
            }
            Screen::Runs => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => Some(Action::Back),
                KeyCode::Up => Some(Action::MoveUp),
                KeyCode::Down => Some(Action::MoveDown),
                KeyCode::Char('s') | KeyCode::Char('x') => Some(Action::StopSelected),
                KeyCode::Char('R') => Some(Action::RetryRunSelected),
                _ => None,
            },
            Screen::Approvals => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => Some(Action::Back),
                KeyCode::Up => Some(Action::MoveUp),
                KeyCode::Down => Some(Action::MoveDown),
                KeyCode::Char('f') => Some(Action::RetryFullAccessSelected),
                KeyCode::Char('d') => Some(Action::DismissSelectedRefusal),
                KeyCode::Char('e') => Some(Action::OpenEditor),
                KeyCode::Char('y') => Some(Action::ResolveSelectedGate { approved: true }),
                KeyCode::Char('n') => Some(Action::ResolveSelectedGate { approved: false }),
                _ => None,
            },
            Screen::Dashboard => {
                // Composer focus captures typing when the composer has focus.
                if self.focus == Focus::HomeComposer {
                    match key.code {
                        KeyCode::Enter => {
                            let text = self
                                .composer
                                .lines()
                                .iter()
                                .map(String::as_str)
                                .collect::<Vec<_>>()
                                .join("\n");
                            let text = text.trim().to_string();
                            if text.is_empty() {
                                return None;
                            }
                            return Some(Action::SendComposer { text });
                        }
                        KeyCode::Esc | KeyCode::Tab => return Some(Action::FocusNext),
                        KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            return Some(Action::QuitRequest);
                        }
                        _ => return None,
                    }
                }
                match key.code {
                    KeyCode::Char('n') => Some(Action::OpenWizard),
                    KeyCode::Char('t') => Some(Action::TestSelected),
                    KeyCode::Char('r') => Some(Action::RunOrQueue),
                    KeyCode::Char('s') => Some(Action::StopSelected),
                    KeyCode::Char('e') => Some(Action::OpenEditor),
                    KeyCode::Char('R') => Some(Action::OpenRuns),
                    KeyCode::Char('a') => Some(Action::OpenApprovals),
                    KeyCode::Char('?') => Some(Action::ToggleHelp),
                    KeyCode::Char('q') => Some(Action::QuitRequest),
                    KeyCode::Char('/') => Some(Action::StartFilter),
                    KeyCode::Tab => Some(Action::FocusNext),
                    KeyCode::Up | KeyCode::Char('k') => Some(Action::MoveUp),
                    KeyCode::Down | KeyCode::Char('j') => Some(Action::MoveDown),
                    KeyCode::Enter => Some(Action::Select),
                    KeyCode::Esc => Some(Action::ClearFilter),
                    _ => None,
                }
            }
        }
    }

    fn editor_inbound_action(&self, enable: bool) -> Option<Action> {
        let id = self.editor.as_ref()?.bot.id;
        self.dispatch_effect(if enable {
            Effect::EnableOrRotateInbound { bot_id: id }
        } else {
            Effect::DisableInbound { bot_id: id }
        });
        None
    }

    fn dispatch_effect_from_key_compact(&mut self) {
        if let Some(ed) = &self.editor {
            self.dispatch_effect(Effect::CompactMemory { bot_id: ed.bot.id });
        }
    }

    fn forward_text_key(&mut self, key: KeyEvent) {
        let input = Input::from(key);
        match self.screen {
            Screen::Dashboard if self.focus == Focus::HomeComposer => {
                self.composer.input(input);
            }
            Screen::NewWizard if !self.wizard.in_review => {
                let field = self.wizard.current_field();
                if let Some(area) = self.wizard.active_textarea_mut(&field) {
                    area.input(input);
                }
            }
            Screen::Editor => {
                if let Some(ed) = self.editor.as_mut()
                    && let Some(area) = ed.active_textarea_mut()
                {
                    area.input(input);
                }
            }
            _ => {}
        }
    }

    /// Apply an action, mutating state and dispatching async effects.
    pub fn on_action(&mut self, action: Action) {
        match action {
            Action::QuitRequest => {
                if self.active_run_ids.is_empty() {
                    self.should_quit = true;
                } else {
                    self.confirm_quit = true;
                }
            }
            Action::QuitConfirm => {
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::StopBot { bot_id: bot.id });
                }
                for bot in self.filtered_bots() {
                    if let Some(cfg) = &bot.config {
                        self.dispatch_effect(Effect::StopBot { bot_id: cfg.id });
                    }
                }
                self.confirm_quit = false;
                self.should_quit = true;
            }
            Action::QuitCancel | Action::CancelConfirm => {
                self.confirm_quit = false;
                self.confirm_retry_full_access = false;
            }
            Action::FocusNext => self.focus = self.focus.next(),
            Action::MoveUp => match self.screen {
                Screen::Dashboard => {
                    self.selected = self.selected.saturating_sub(1);
                }
                Screen::Runs => {
                    self.runs_selected = self.runs_selected.saturating_sub(1);
                }
                Screen::Approvals => {
                    self.approvals_selected = self.approvals_selected.saturating_sub(1);
                }
                _ => {}
            },
            Action::MoveDown => match self.screen {
                Screen::Dashboard => {
                    let max = self.filtered_bots().len().saturating_sub(1);
                    self.selected = (self.selected + 1).min(max);
                }
                Screen::Runs => {
                    let max = self
                        .selected_bot()
                        .and_then(|b| self.runs_by_bot.get(&b.id))
                        .map_or(0, |r| r.len().saturating_sub(1));
                    self.runs_selected = (self.runs_selected + 1).min(max);
                }
                Screen::Approvals => {
                    let max = self.needs_you.len().saturating_sub(1);
                    self.approvals_selected = (self.approvals_selected + 1).min(max);
                }
                _ => {}
            },
            Action::Select => {
                if self.focus == Focus::BotList {
                    self.focus = Focus::HomeComposer;
                }
            }
            Action::OpenWizard => {
                self.wizard = WizardState::new();
                self.screen = Screen::NewWizard;
            }
            Action::WizardCancel | Action::Back => {
                self.last_one_time_token = None;
                self.screen = Screen::Dashboard;
                self.confirm_delete = false;
            }
            Action::WizardFieldNext => {
                if self.wizard.in_review {
                    return;
                }
                let len = self.wizard.fields().len();
                if self.wizard.field_index + 1 >= len {
                    self.wizard.in_review = true;
                } else {
                    self.wizard.field_index += 1;
                    self.wizard.focus_cursor_end();
                }
            }
            Action::WizardFieldPrev => {
                if self.wizard.in_review {
                    self.wizard.in_review = false;
                } else {
                    self.wizard.field_index = self.wizard.field_index.saturating_sub(1);
                }
                self.wizard.focus_cursor_end();
            }
            Action::WizardBackToEdit => {
                self.wizard.in_review = false;
                self.wizard.focus_cursor_end();
            }
            Action::WizardCyclePrev | Action::WizardCycleNext => {
                let delta: isize = if matches!(action, Action::WizardCyclePrev) {
                    -1
                } else {
                    1
                };
                match self.wizard.current_field() {
                    WizardField::Template => {
                        let len = TEMPLATE_NAMES.len() as isize;
                        let next = (self.wizard.template_idx as isize + delta).rem_euclid(len);
                        self.wizard.template_idx = next as usize;
                    }
                    WizardField::Runtime => {
                        let cur = RUNTIME_ORDER
                            .iter()
                            .position(|k| *k == self.wizard.runtime)
                            .unwrap_or(0) as isize;
                        let len = RUNTIME_ORDER.len() as isize;
                        let next = (cur + delta).rem_euclid(len);
                        self.wizard.runtime = RUNTIME_ORDER[next as usize];
                        self.wizard.field_index = 0;
                    }
                    WizardField::Permission => {
                        let opts = [
                            PermissionMode::ReadOnly,
                            PermissionMode::Edit,
                            PermissionMode::FullAccess,
                        ];
                        let cur = opts
                            .iter()
                            .position(|p| *p == self.wizard.permission)
                            .unwrap_or(0) as isize;
                        let next = (cur + delta).rem_euclid(opts.len() as isize);
                        self.wizard.permission = opts[next as usize];
                    }
                    WizardField::Driver => {
                        let cur = DRIVER_ORDER
                            .iter()
                            .position(|d| *d == self.wizard.driver)
                            .unwrap_or(0) as isize;
                        let next = (cur + delta).rem_euclid(DRIVER_ORDER.len() as isize);
                        self.wizard.driver = DRIVER_ORDER[next as usize];
                    }
                    WizardField::Workflow => {
                        let cur_text = line_of(&self.wizard.forseti_workflow);
                        let next_text = if cur_text == "new simple" {
                            "new orchestrator"
                        } else {
                            "new simple"
                        };
                        self.wizard.forseti_workflow = TextArea::new(vec![next_text.to_string()]);
                    }
                    _ => {}
                }
            }
            Action::WizardCreate => {
                let draft = self.wizard.draft_config();
                match draft {
                    Ok((mut config, soul)) => {
                        let spec = match self.wizard.runtime {
                            RuntimeKind::Forseti => {
                                let wf_text = line_of(&self.wizard.forseti_workflow);
                                if wf_text.starts_with("new orchestrator") {
                                    config.runtime.forseti.as_mut().unwrap().workflow =
                                        PathBuf::from("workflows/main.forseti.json");
                                    Some(WorkflowSpec::NewOrchestrator)
                                } else if wf_text.starts_with("new simple")
                                    || wf_text.trim().is_empty()
                                {
                                    let driver = self.wizard.driver;
                                    if driver == DriverKind::Embedded {
                                        config.runtime.forseti.as_mut().unwrap().workflow =
                                            PathBuf::from("workflows/main.forseti.json");
                                    }
                                    Some(WorkflowSpec::NewSimple { driver })
                                } else {
                                    let path = PathBuf::from(&wf_text);
                                    config.runtime.forseti.as_mut().unwrap().workflow =
                                        path.clone();
                                    Some(WorkflowSpec::Import {
                                        source: path,
                                        driver: self.wizard.driver,
                                    })
                                }
                            }
                            _ => None,
                        };
                        self.dispatch_effect(Effect::CreateBot {
                            config,
                            soul,
                            workflow_spec: spec,
                        });
                    }
                    Err(err) => {
                        self.wizard.in_review = false;
                        self.wizard.error = Some(err.clone());
                        self.status_message = err;
                    }
                }
            }
            Action::TestSelected => {
                if let Some(bot) = self.selected_bot() {
                    let id = bot.id;
                    self.focus = Focus::HomeComposer;
                    self.status_message =
                        "Test run (fresh session): press Enter on composer or type prompt".into();
                    self.dispatch_effect(Effect::SendMessage {
                        bot_id: id,
                        prompt: "Reply with a short readiness test acknowledgement.".to_string(),
                        trigger: Trigger::Test,
                    });
                }
            }
            Action::RunOrQueue => {
                if let Some(bot) = self.selected_bot() {
                    let prompt_text = self.composer.lines().join("\n").trim().to_string();
                    if prompt_text.is_empty() {
                        self.focus = Focus::HomeComposer;
                        self.status_message =
                            "Type a prompt in Home composer and press Enter to queue/run".into();
                    } else {
                        self.dispatch_effect(Effect::SendMessage {
                            bot_id: bot.id,
                            prompt: prompt_text,
                            trigger: Trigger::HomeChat,
                        });
                        self.composer = TextArea::new(vec![String::new()]);
                    }
                }
            }
            Action::StopSelected => {
                if self.screen == Screen::Runs {
                    if let Some(bot) = self.selected_bot()
                        && let Some(runs) = self.runs_by_bot.get(&bot.id)
                        && let Some(r) = runs.get(self.runs_selected)
                    {
                        self.dispatch_effect(Effect::CancelRun { run_id: r.id });
                    }
                } else if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::StopBot { bot_id: bot.id });
                }
            }
            Action::OpenEditor => {
                if self.screen == Screen::Approvals {
                    if let Some(item) = self.needs_you.get(self.approvals_selected) {
                        let bot_id = match item {
                            NeedsYouItem::CliRefusal { bot_id, .. }
                            | NeedsYouItem::ForsetiGate { bot_id, .. } => *bot_id,
                        };
                        self.dispatch_effect(Effect::OpenEditor { bot_id });
                    }
                    return;
                }
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::OpenEditor { bot_id: bot.id });
                }
            }
            Action::OpenApprovals => {
                self.screen = Screen::Approvals;
            }
            Action::OpenRuns | Action::OpenHelpRuns => {
                self.screen = Screen::Runs;
                self.runs_selected = 0;
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::RefreshRuns { bot_id: bot.id });
                }
            }
            Action::ToggleHelp => self.show_help = !self.show_help,
            Action::StartFilter => {
                self.filtering = true;
                self.focus = Focus::BotList;
            }
            Action::ClearFilter => {
                self.filter.clear();
                self.filtering = false;
            }
            Action::NewChat => {
                if let Some(bot_id) = self.selected_bot().map(|b| b.id) {
                    self.home_transcript.insert(bot_id, Vec::new());
                    let name = self
                        .selected_bot()
                        .map(|b| b.name.clone())
                        .unwrap_or_default();
                    self.status_message =
                        format!("New chat for {} (next home run uses a fresh session)", name);
                }
            }
            Action::SaveEditor => {
                if let Some(ed) = self.editor.take() {
                    let soul = ed.soul.lines().join("\n");
                    let memory = ed.memory.lines().join("\n");
                    let bot = ed.bot.clone();
                    let keep = ed;
                    self.editor = Some(keep);
                    self.dispatch_effect(Effect::SaveEditor {
                        bot,
                        soul,
                        memory,
                        save_memory: true,
                    });
                }
            }
            Action::NextEditorTab => {
                self.last_one_time_token = None;
                if let Some(ed) = self.editor.as_mut() {
                    ed.tab = (ed.tab + 1) % EDITOR_TABS.len();
                }
            }
            Action::PrevEditorTab => {
                self.last_one_time_token = None;
                if let Some(ed) = self.editor.as_mut() {
                    ed.tab = (ed.tab + EDITOR_TABS.len() - 1) % EDITOR_TABS.len();
                }
            }
            Action::EditorConfirmCompact => {
                if let Some(ed) = self.editor.take() {
                    if let Some(proposal) = &ed.compact_proposal {
                        let bot = ed.bot.clone();
                        let soul = ed.soul.lines().join("\n");
                        let memory = proposal.clone();
                        self.dispatch_effect(Effect::SaveEditor {
                            bot,
                            soul,
                            memory,
                            save_memory: true,
                        });
                    }
                    self.editor = Some(ed);
                    if let Some(ed) = self.editor.as_mut() {
                        if let Some(p) = ed.compact_proposal.take() {
                            ed.memory = TextArea::new(p.lines().map(str::to_string).collect());
                        }
                        ed.confirm_compact = false;
                    }
                }
            }
            Action::EditorCancelCompact => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.confirm_compact = false;
                    ed.compact_proposal = None;
                }
            }
            Action::DismissSelectedRefusal => {
                if let Some(item) = self.needs_you.get(self.approvals_selected)
                    && let NeedsYouItem::CliRefusal { bot_id, run_id, .. } = item
                {
                    self.dispatch_effect(Effect::DismissRefusal {
                        bot_id: *bot_id,
                        run_id: *run_id,
                    });
                }
            }
            Action::RetryFullAccessSelected => {
                if matches!(
                    self.needs_you.get(self.approvals_selected),
                    Some(NeedsYouItem::CliRefusal { .. })
                ) {
                    self.confirm_retry_full_access = true;
                }
            }
            Action::ConfirmRetryFullAccess => {
                self.confirm_retry_full_access = false;
                if let Some(item) = self.needs_you.get(self.approvals_selected).cloned()
                    && let NeedsYouItem::CliRefusal { bot_id, run_id, .. } = item
                {
                    self.dispatch_effect(Effect::RetryRunFullAccess { bot_id, run_id });
                }
            }
            Action::EnableInboundSelected => {
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::EnableOrRotateInbound { bot_id: bot.id });
                }
            }
            Action::DisableInboundSelected => {
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::DisableInbound { bot_id: bot.id });
                }
            }
            Action::RotateTokenSelected => {
                if let Some(bot) = self.selected_bot() {
                    self.dispatch_effect(Effect::EnableOrRotateInbound { bot_id: bot.id });
                }
            }
            Action::SendComposer { text } => {
                if let Some(bot_id) = self.selected_bot().map(|b| b.id) {
                    self.composer = TextArea::new(vec![String::new()]);
                    self.home_transcript
                        .entry(bot_id)
                        .or_default()
                        .push(format!("You: {text}"));
                    self.dispatch_effect(Effect::SendMessage {
                        bot_id,
                        prompt: text,
                        trigger: Trigger::HomeChat,
                    });
                }
            }
            Action::RetryRunSelected => {
                if let Some(bot) = self.selected_bot()
                    && let Some(runs) = self.runs_by_bot.get(&bot.id)
                    && let Some(r) = runs.get(self.runs_selected)
                {
                    let run_id = r.id;
                    let bot_id = bot.id;
                    self.dispatch_effect(Effect::RetryRun { bot_id, run_id });
                }
            }
            Action::EditorRotateToken => {
                if let Some(ed) = &self.editor {
                    self.dispatch_effect(Effect::EnableOrRotateInbound { bot_id: ed.bot.id });
                }
            }
            Action::QueuePrompt { bot_id, text } => {
                self.dispatch_effect(Effect::SendMessage {
                    bot_id,
                    prompt: text,
                    trigger: Trigger::HomeChat,
                });
            }
            Action::ResolveSelectedGate { approved } => {
                if let Some(item) = self.needs_you.get(self.approvals_selected).cloned() {
                    self.dispatch_effect(Effect::ResolveGate {
                        item,
                        approved,
                        note: String::new(),
                    });
                }
            }
            Action::ImportWorkflow => {
                if let Some(ed) = &self.editor {
                    self.status_message = format!(
                        "Type path and press Enter on form to import workflow for {}",
                        ed.bot.slug
                    );
                }
            }
        }
    }

    fn recompute_automation_rail(&mut self) {
        let mut items: Vec<(DateTime<Local>, String)> = Vec::new();
        for entry in &self.bots {
            if let Some(bot) = &entry.config {
                for automation in &bot.automations {
                    let state = if bot.schedules_paused || !automation.enabled {
                        "paused"
                    } else {
                        "on"
                    };
                    items.push((
                        automation.next_run_at,
                        format!(
                            "{} · {} ({})",
                            automation.next_run_at.format("%Y-%m-%d %H:%M"),
                            automation.name,
                            state
                        ),
                    ));
                }
            }
        }
        items.sort_by_key(|(t, _)| *t);
        self.next_automations = items.into_iter().map(|(_, s)| s).take(5).collect();
    }

    /// Default fresh session label for a run's trigger.
    pub fn trigger_label(trigger: &Trigger) -> String {
        match trigger {
            Trigger::HomeChat => "home chat".to_string(),
            Trigger::Test => "test (fresh session)".to_string(),
            Trigger::Schedule(id) => format!("schedule:{id}"),
            Trigger::Webhook => "webhook (fresh session)".to_string(),
            Trigger::Acp(key) => format!("acp:{key}"),
        }
    }

    /// Static default config helper for seeding tests/demos (no I/O).
    pub fn sample_bot(name: &str, workspace: PathBuf) -> BotConfig {
        default_bot_config(name, workspace, RuntimeKind::Custom)
    }
}

/// Additional actions used internally by key mappings.
impl App {
    /// Alias kept simple: `SendComposer` maps to `SendHome`.
    pub fn send_composer_text(&mut self, text: String) {
        if let Some(bot) = self.selected_bot() {
            self.dispatch_effect(Effect::SendMessage {
                bot_id: bot.id,
                prompt: text,
                trigger: Trigger::HomeChat,
            });
        }
    }
}
