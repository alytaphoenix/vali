//! Run engine contracts, run records, and the per-bot FIFO `RunManager`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast, mpsc, watch};
use uuid::Uuid;

use crate::bot::{BotConfig, RuntimeKind};
use crate::config::Settings;
use crate::store::{BotStore, StoreError};

pub mod acp;
pub mod custom;
pub mod forseti;
pub mod omp;
pub mod opencode;
pub mod pi;
pub mod process;
pub mod vibe;

/// Build the runtime adapter registry used by the TUI and headless servers.
pub fn build_runtimes(
    context: &RuntimeContext,
    store: &std::sync::Arc<crate::store::BotStore>,
    settings: &crate::config::Settings,
) -> RuntimeMap {
    let mut map: RuntimeMap = HashMap::new();
    map.insert(
        RuntimeKind::Pi,
        std::sync::Arc::new(crate::runtime::pi::PiRuntime::new(context.clone())),
    );
    map.insert(
        RuntimeKind::Omp,
        std::sync::Arc::new(crate::runtime::omp::OmpRuntime::new(context.clone())),
    );
    map.insert(
        RuntimeKind::OpenCode,
        std::sync::Arc::new(crate::runtime::opencode::OpenCodeRuntime::new(
            context.clone(),
        )),
    );
    map.insert(
        RuntimeKind::Vibe,
        std::sync::Arc::new(crate::runtime::vibe::VibeRuntime::new(context.clone())),
    );
    map.insert(
        RuntimeKind::Custom,
        std::sync::Arc::new(crate::runtime::custom::CustomRuntime::new(context.clone())),
    );
    map.insert(
        RuntimeKind::Acp,
        std::sync::Arc::new(crate::runtime::acp::AcpRuntime::new(context.clone())),
    );
    map.insert(
        RuntimeKind::Forseti,
        std::sync::Arc::new(crate::runtime::forseti::ForsetiRuntime::new(
            context.clone(),
            std::sync::Arc::clone(store),
            settings.clone(),
            RuntimeMap::new(),
        )),
    );
    map
}

/// Maximum queued runs per bot (`RunManager` FIFO capacity).
pub const MAX_QUEUE_PER_BOT: usize = 64;
/// Default per-run timeout in seconds.
pub const DEFAULT_RUN_TIMEOUT_SECS: u64 = 1800;

/// What triggered a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    HomeChat,
    Test,
    Schedule(Uuid),
    Webhook,
    Acp(String),
}

impl Trigger {
    /// Trigger label used in prompts: `home_chat`, `test`, `schedule:<uuid>`, `webhook`.
    pub fn label(&self) -> String {
        match self {
            Trigger::HomeChat => "home_chat".to_string(),
            Trigger::Test => "test".to_string(),
            Trigger::Schedule(id) => format!("schedule:{id}"),
            Trigger::Webhook => "webhook".to_string(),
            Trigger::Acp(key) => format!("acp:{key}"),
        }
    }

    /// Fresh native sessions for test/schedule/webhook; `home` key for home chat.
    pub fn session_key(&self, run_id: Uuid) -> String {
        match self {
            Trigger::HomeChat => "home".to_string(),
            Trigger::Test | Trigger::Schedule(_) | Trigger::Webhook => run_id.to_string(),
            Trigger::Acp(key) => format!("acp:{key}"),
        }
    }

    /// Whether a native session may be resumed for this trigger.
    pub fn is_fresh_session(&self) -> bool {
        !matches!(self, Trigger::HomeChat)
    }
}

/// Lifecycle status of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    NeedsYou,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    SkippedBusy,
}

impl RunStatus {
    /// Short human-readable label including text (never color-only).
    pub fn label(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::NeedsYou => "needs you",
            RunStatus::Completed => "completed",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Interrupted => "interrupted",
            RunStatus::SkippedBusy => "skipped (busy)",
        }
    }
}

/// Persisted run record (`runs/<uuid>/run.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default = "record_version")]
    pub version: u32,
    pub id: Uuid,
    pub bot_id: Uuid,
    pub trigger: Trigger,
    pub runtime: RuntimeKind,
    pub model: Option<String>,
    pub status: RunStatus,
    pub prompt: String,
    pub answer: String,
    pub error: Option<String>,
    pub refusal_reason: Option<String>,
    pub native_session_id: Option<String>,
    pub forseti_run_id: Option<Uuid>,
    #[serde(default)]
    pub worker_sessions: BTreeMap<String, String>,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
}

fn record_version() -> u32 {
    1
}

impl RunRecord {
    /// Create a new queued run record.
    pub fn queued(
        id: Uuid,
        bot: &BotConfig,
        trigger: Trigger,
        prompt: String,
        now_ms: i64,
    ) -> Self {
        Self {
            version: 1,
            id,
            bot_id: bot.id,
            trigger,
            runtime: bot.runtime.kind,
            model: bot.runtime.model.clone(),
            status: RunStatus::Queued,
            prompt,
            answer: String::new(),
            error: None,
            refusal_reason: None,
            native_session_id: None,
            forseti_run_id: None,
            worker_sessions: BTreeMap::new(),
            created_at_ms: now_ms,
            started_at_ms: None,
            finished_at_ms: None,
        }
    }

    /// Persist a SkippedBusy row: no start time, finish time set, prompt, no error.
    pub fn skipped_busy(&self, now_ms: i64) -> Self {
        let mut row = self.clone();
        row.status = RunStatus::SkippedBusy;
        row.started_at_ms = None;
        row.finished_at_ms = Some(now_ms);
        row.error = None;
        row.refusal_reason = None;
        row.answer = String::new();
        row
    }
}

/// Structured runtime events streamed to the UI and persisted to `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeEvent {
    pub sequence: u64,
    pub timestamp_ms: i64,
    pub kind: RuntimeEventKind,
}

/// The payload variants of [`RuntimeEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEventKind {
    User {
        text: String,
    },
    AssistantDelta {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    ToolStarted {
        name: String,
        args: String,
    },
    ToolFinished {
        name: String,
        result: String,
        is_error: bool,
    },
    ApprovalRequired {
        reason: String,
    },
    Diagnostic {
        message: String,
    },
    Error {
        message: String,
    },
    Finished {
        answer: String,
    },
}

impl RuntimeEvent {
    /// Construct an event at the current wall-clock time.
    pub fn now(sequence: u64, kind: RuntimeEventKind) -> Self {
        Self {
            sequence,
            timestamp_ms: Utc::now().timestamp_millis(),
            kind,
        }
    }

    /// Persisted kinds exclude live-only assistant deltas.
    pub fn is_persisted(&self) -> bool {
        !matches!(self.kind, RuntimeEventKind::AssistantDelta { .. })
    }
}

/// Final result returned by an [`AgentRuntime`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunOutcome {
    pub answer: String,
    pub session_id: Option<String>,
    pub worker_sessions: BTreeMap<String, String>,
    pub refusal: Option<String>,
}

/// Everything a runtime needs for one run.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub run_id: Uuid,
    pub bot: BotConfig,
    pub prompt: String,
    pub session_key: String,
    pub resume_id: Option<String>,
    pub run_dir: PathBuf,
    pub forseti: Option<ForsetiAttachment>,
}

/// Attachment connecting a runtime execution to a running Forseti task.
#[derive(Debug, Clone)]
pub struct ForsetiAttachment {
    pub mcp_program: PathBuf,
    pub database: PathBuf,
    pub run_id: ::forseti::model::RunId,
    pub agent_id: String,
    pub server_name: String,
    pub task_id: ::forseti::model::TaskId,
    pub allowed_tools: Vec<String>,
}

impl ForsetiAttachment {
    /// Exact MCP server command and args: `mcp_program forseti-mcp --database <path> --run-id <run.uuid> --agent-id <id>`.
    pub fn mcp_command_and_args(&self) -> (PathBuf, Vec<String>) {
        (
            self.mcp_program.clone(),
            forseti_mcp_args(&self.database, self.run_id, &self.agent_id),
        )
    }
}

/// Forseti MCP args: exactly `forseti-mcp --database <path> --run-id <run.uuid> --agent-id <id>`.
pub fn forseti_mcp_args(
    database: &Path,
    run_id: ::forseti::model::RunId,
    agent_id: &str,
) -> Vec<String> {
    vec![
        "forseti-mcp".to_string(),
        "--database".to_string(),
        database.to_string_lossy().into_owned(),
        "--run-id".to_string(),
        run_id.0.to_string(),
        "--agent-id".to_string(),
        agent_id.to_string(),
    ]
}

/// Shared runtime context. `mcp_program` is Vali's own executable and is only
/// used for generated MCP configs (never as a libtest target).
#[derive(Debug, Clone)]
pub struct RuntimeContext {
    pub mcp_program: PathBuf,
}

impl Default for RuntimeContext {
    fn default() -> Self {
        Self {
            mcp_program: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("vali")),
        }
    }
}

#[async_trait]
pub trait AgentRuntime: Send + Sync {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()>;
    async fn execute(
        &self,
        request: RunRequest,
        events: mpsc::Sender<RuntimeEvent>,
        cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<RunOutcome>;
}

/// Runtime registry keyed by `RuntimeKind`.
pub type RuntimeMap = HashMap<RuntimeKind, Arc<dyn AgentRuntime>>;

struct ActiveEntry {
    run_id: Uuid,
    cancel: watch::Sender<bool>,
}

#[derive(Default)]
struct QueueState {
    active: HashMap<Uuid, ActiveEntry>,
    queues: HashMap<Uuid, VecDeque<RunRecord>>,
    /// (bot_id, automation_id) pairs that already have a queued occurrence.
    schedule_slots: std::collections::HashSet<(Uuid, Uuid)>,
}

/// Outcome of submitting work to the manager.
#[derive(Debug, Clone)]
pub enum SubmitOutcome {
    /// Started immediately (was not queued).
    Started(RunRecord),
    /// Placed on the bot's FIFO queue.
    Queued(RunRecord),
    /// A schedule occurrence was skipped because one is already queued.
    SkippedBusy(RunRecord),
}

/// Request to enqueue a bot run.
#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub bot: BotConfig,
    pub trigger: Trigger,
    pub prompt: String,
    pub automation_id: Option<Uuid>,
}

impl SubmitRequest {
    pub fn chat(bot: BotConfig, prompt: impl Into<String>) -> Self {
        Self {
            bot,
            trigger: Trigger::HomeChat,
            prompt: prompt.into(),
            automation_id: None,
        }
    }
}

/// Errors from `RunManager` operations.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("bot '{0}' queue is full (64 items)")]
    QueueFull(String),
    #[error("run {0} not found")]
    RunNotFound(Uuid),
    #[error("run is not awaiting a structured refusal")]
    NotARefusal,
    #[error("runtime kind {0:?} is not registered")]
    MissingRuntime(RuntimeKind),
    #[error("{0}")]
    Other(String),
}

/// Manages per-bot FIFO queues, concurrent execution across bots, and
/// cancellation. Forseti worker calls go directly to runtimes and bypass this.
pub struct RunManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    store: Arc<BotStore>,
    settings: Settings,
    runtimes: RuntimeMap,
    context: RuntimeContext,
    state: Mutex<QueueState>,
    notify: Notify,
    events_tx: broadcast::Sender<RuntimeEvent>,
}

impl RunManager {
    /// Create a manager, running startup recovery on persisted run records.
    pub async fn new(
        store: Arc<BotStore>,
        settings: Settings,
        runtimes: RuntimeMap,
        context: RuntimeContext,
    ) -> anyhow::Result<Arc<Self>> {
        let (events_tx, _) = broadcast::channel(512);
        let manager = Arc::new(Self {
            inner: Arc::new(ManagerInner {
                store,
                settings,
                runtimes,
                context,
                state: Mutex::new(QueueState::default()),
                notify: Notify::new(),
                events_tx,
            }),
        });
        manager.recover_startup().await?;
        Ok(manager)
    }

    /// Startup recovery: local Running and local NeedsYou without a structured
    /// refusal become Interrupted. Structured CLI refusals stay NeedsYou.
    pub async fn recover_startup(&self) -> anyhow::Result<()> {
        let records = self.inner.store.list_all_runs()?;
        for record in records {
            if record.forseti_run_id.is_some() {
                let _ = crate::runtime::forseti::recover_forseti_startup(
                    &self.inner.store,
                    &record,
                    &self.inner.settings,
                )
                .await?;
                continue;
            }
            let local_needs_refusal =
                record.status == RunStatus::NeedsYou && record.refusal_reason.is_some();
            match record.status {
                RunStatus::Running => {
                    self.mark_interrupted(&record).await?;
                }
                RunStatus::NeedsYou if !local_needs_refusal && record.forseti_run_id.is_none() => {
                    self.mark_interrupted(&record).await?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn mark_interrupted(&self, record: &RunRecord) -> anyhow::Result<()> {
        let mut updated = record.clone();
        updated.status = RunStatus::Interrupted;
        updated.finished_at_ms = Some(Utc::now().timestamp_millis());
        let bot_slug = self.inner.store.slug_for_bot_id(record.bot_id)?;
        if let Some(slug) = bot_slug {
            self.inner.store.save_run(&slug, &updated)?;
        }
        Ok(())
    }

    /// Subscribe to live runtime events for all runs.
    pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.inner.events_tx.subscribe()
    }

    /// Whether any run is active or queued (used for quit confirmation).
    pub fn has_active_work(&self) -> bool {
        let state = self.inner.state.lock().unwrap();
        !state.active.is_empty() || state.queues.values().any(|q| !q.is_empty())
    }

    /// Number of queued runs for a bot.
    pub fn queued_len(&self, bot_id: Uuid) -> usize {
        self.inner
            .state
            .lock()
            .unwrap()
            .queues
            .get(&bot_id)
            .map_or(0, VecDeque::len)
    }

    /// Whether a bot has an active run.
    pub fn is_busy(&self, bot_id: Uuid) -> bool {
        self.inner
            .state
            .lock()
            .unwrap()
            .active
            .contains_key(&bot_id)
    }

    /// Active run id for a bot, if any.
    pub fn active_run_id(&self, bot_id: Uuid) -> Option<Uuid> {
        self.inner
            .state
            .lock()
            .unwrap()
            .active
            .get(&bot_id)
            .map(|e| e.run_id)
    }

    /// Submit work. Chat queues while busy (rejected with `QueueFull` when full);
    /// schedules persist `SkippedBusy` when an occurrence is already queued.
    pub fn submit(self: &Arc<Self>, req: SubmitRequest) -> Result<SubmitOutcome, RunError> {
        let now = Utc::now().timestamp_millis();
        let run_id = Uuid::new_v4();
        let record = RunRecord::queued(
            run_id,
            &req.bot,
            req.trigger.clone(),
            req.prompt.clone(),
            now,
        );
        self.submit_prepared(&req.bot, record)
    }

    /// Submit an already-persisted run record (used by webhooks that also write
    /// `webhook.json` before any process can spawn). Capacity check and slot
    /// reservation happen atomically under one lock so a record is never
    /// persisted to disk unless a slot is guaranteed.
    pub fn submit_prepared(
        self: &Arc<Self>,
        bot: &BotConfig,
        record: RunRecord,
    ) -> Result<SubmitOutcome, RunError> {
        let now = Utc::now().timestamp_millis();
        let run_id = record.id;
        let is_schedule = matches!(record.trigger, Trigger::Schedule(_));
        let schedule_automation = match record.trigger {
            Trigger::Schedule(id) => Some(id),
            _ => None,
        };

        #[allow(clippy::large_enum_variant)]
        enum Slot {
            Start,
            Queued,
            SkippedBusy(RunRecord),
        }

        // Atomically check capacity and reserve a slot. No disk writes here.
        let slot = {
            let mut state = self.inner.state.lock().unwrap();

            // Duplicate schedule occurrence already queued/active for this automation.
            if state.active.contains_key(&bot.id)
                && is_schedule
                && schedule_automation
                    .is_some_and(|aid| state.schedule_slots.contains(&(bot.id, aid)))
            {
                Slot::SkippedBusy(record.skipped_busy(now))
            } else if let std::collections::hash_map::Entry::Vacant(e) =
                state.active.entry(bot.id)
            {
                // Not busy — reserve the active slot.
                e.insert(ActiveEntry {
                    run_id,
                    cancel: watch::channel(false).0,
                });
                Slot::Start
            } else {
                // Busy — check queue capacity and enqueue if there is room.
                let queue = state.queues.entry(bot.id).or_default();
                if queue.len() >= MAX_QUEUE_PER_BOT {
                    if is_schedule {
                        Slot::SkippedBusy(record.skipped_busy(now))
                    } else {
                        return Err(RunError::QueueFull(bot.name.clone()));
                    }
                } else {
                    queue.push_back(record.clone());
                    if let Some(automation_id) = schedule_automation {
                        state.schedule_slots.insert((bot.id, automation_id));
                    }
                    Slot::Queued
                }
            }
        };

        match slot {
            Slot::SkippedBusy(skipped) => {
                self.inner.store.save_run(&bot.slug, &skipped)?;
                Ok(SubmitOutcome::SkippedBusy(skipped))
            }
            Slot::Queued => {
                if let Err(e) = self.inner.store.save_run(&bot.slug, &record) {
                    // Roll back the in-memory queue entry on persistence failure.
                    let mut state = self.inner.state.lock().unwrap();
                    if let Some(queue) = state.queues.get_mut(&bot.id)
                        && let Some(pos) = queue.iter().position(|r| r.id == run_id)
                    {
                        queue.remove(pos);
                    }
                    if let Some(aid) = schedule_automation {
                        state.schedule_slots.remove(&(bot.id, aid));
                    }
                    return Err(e.into());
                }
                Ok(SubmitOutcome::Queued(record))
            }
            Slot::Start => {
                if let Err(e) = self.inner.store.save_run(&bot.slug, &record) {
                    // Roll back the reserved active slot on persistence failure.
                    let mut state = self.inner.state.lock().unwrap();
                    state.active.remove(&bot.id);
                    return Err(e.into());
                }
                let (tx, rx) = watch::channel(false);
                {
                    let mut state = self.inner.state.lock().unwrap();
                    if let Some(entry) = state.active.get_mut(&bot.id) {
                        entry.cancel = tx;
                    }
                }
                let manager = Arc::clone(self);
                let bot = bot.clone();
                let record_for_task = record.clone();
                tokio::spawn(async move {
                    manager.run_one(bot, record_for_task, rx).await;
                });
                Ok(SubmitOutcome::Started(record))
            }
        }
    }

    /// Whether a bot is busy and its queue is at capacity (used for webhook 429).
    pub fn queue_is_full(&self, bot_id: Uuid) -> bool {
        let state = self.inner.state.lock().unwrap();
        state.active.contains_key(&bot_id)
            && state.queues.get(&bot_id).map_or(0, VecDeque::len) >= MAX_QUEUE_PER_BOT
    }

    /// Cancel a queued run (remove from queue) or signal an active run.
    pub fn cancel_run(&self, run_id: Uuid) -> bool {
        let mut removed = None;
        {
            let mut state = self.inner.state.lock().unwrap();
            for (bot_id, queue) in state.queues.iter_mut() {
                if let Some(pos) = queue.iter().position(|r| r.id == run_id) {
                    let Some(rec) = queue.remove(pos) else {
                        break;
                    };
                    removed = Some((bot_id.to_owned(), rec));
                    break;
                }
            }
            if removed.is_none() {
                for entry in state.active.values() {
                    if entry.run_id == run_id {
                        let _ = entry.cancel.send(true);
                        return true;
                    }
                }
            }
        }
        if let Some((_, rec)) = removed {
            if let Ok(Some(slug)) = self.inner.store.slug_for_bot_id(rec.bot_id) {
                let mut cancelled = rec.clone();
                cancelled.status = RunStatus::Cancelled;
                cancelled.finished_at_ms = Some(Utc::now().timestamp_millis());
                let _ = self.inner.store.save_run(&slug, &cancelled);
            }
            self.cleanup_schedule_slot(&rec);
            self.inner.notify.notify_waiters();
            return true;
        }
        false
    }

    /// Cancel all active and queued work (used for confirmed quit).
    pub fn cancel_all(&self) {
        let to_cancel: Vec<Uuid> = {
            let state = self.inner.state.lock().unwrap();
            state
                .queues
                .iter()
                .flat_map(|(b, q)| q.iter().map(move |r| (*b, r.id)))
                .map(|(_, id)| id)
                .collect()
        };
        for id in to_cancel {
            self.cancel_run(id);
        }
        let senders: Vec<watch::Sender<bool>> = self
            .inner
            .state
            .lock()
            .unwrap()
            .active
            .values()
            .map(|e| e.cancel.clone())
            .collect();
        for tx in senders {
            let _ = tx.send(true);
        }
    }

    fn cleanup_schedule_slot(&self, record: &RunRecord) {
        if let Trigger::Schedule(automation_id) = record.trigger {
            self.inner
                .state
                .lock()
                .unwrap()
                .schedule_slots
                .remove(&(record.bot_id, automation_id));
        }
    }

    /// Dismiss a structured refusal: clears `refusal_reason`, marks Failed.
    pub fn dismiss_refusal(&self, bot: &BotConfig, run_id: Uuid) -> Result<RunRecord, RunError> {
        let mut record = self
            .inner
            .store
            .load_run(&bot.slug, run_id)?
            .ok_or(RunError::RunNotFound(run_id))?;
        let reason = record.refusal_reason.take().ok_or(RunError::NotARefusal)?;
        if record.status != RunStatus::NeedsYou {
            return Err(RunError::NotARefusal);
        }
        record.status = RunStatus::Failed;
        record.error = Some(reason);
        record.finished_at_ms = Some(Utc::now().timestamp_millis());
        self.inner.store.save_run(&bot.slug, &record)?;
        Ok(record)
    }

    /// Retry a run: creates a NEW run record with identical trigger and prompt.
    pub fn retry(
        self: &Arc<Self>,
        bot: &BotConfig,
        run_id: Uuid,
    ) -> Result<SubmitOutcome, RunError> {
        let old = self
            .inner
            .store
            .load_run(&bot.slug, run_id)?
            .ok_or(RunError::RunNotFound(run_id))?;
        self.submit(SubmitRequest {
            bot: bot.clone(),
            trigger: old.trigger,
            prompt: old.prompt,
            automation_id: None,
        })
    }

    async fn run_one(
        self: Arc<Self>,
        bot: BotConfig,
        first: RunRecord,
        first_cancel: watch::Receiver<bool>,
    ) {
        let mut next_item = Some((first, first_cancel));
        while let Some((mut record, cancel)) = next_item.take() {
            let (events_tx, mut events_rx) = mpsc::channel::<RuntimeEvent>(256);
            let run_id = record.id;
            let slug = bot.slug.clone();
            let broadcast_tx = self.inner.events_tx.clone();
            let store = Arc::clone(&self.inner.store);
            let persist_task = tokio::spawn(async move {
                let mut seq = 1u64;
                while let Some(mut event) = events_rx.recv().await {
                    event.sequence = seq;
                    seq += 1;
                    if event.is_persisted() {
                        let _ = store.append_event(&slug, run_id, &event);
                    }
                    let _ = broadcast_tx.send(event);
                }
            });

            let now = Utc::now().timestamp_millis();
            record.status = RunStatus::Running;
            record.started_at_ms = Some(now);
            let _ = self.inner.store.save_run(&bot.slug, &record);

            let session_key = record.trigger.session_key(record.id);
            let resume_id = if record.trigger.is_fresh_session() {
                None
            } else {
                self.inner
                    .store
                    .load_sessions(&bot.slug)
                    .ok()
                    .and_then(|m| m.get(&session_key).cloned())
            };

            let run_dir = self.inner.store.run_dir(&bot.slug, record.id);
            let system_prompt =
                crate::prompt::PromptBuilder::new(self.inner.store.bot_dir(&bot.slug))
                    .build(&bot, &record.trigger);

            let result: anyhow::Result<RunOutcome> = match system_prompt {
                Ok(system_text) => match write_system_prompt(&run_dir, &system_text) {
                    Ok(()) => {
                        let runtime = self.inner.runtimes.get(&bot.runtime.kind).cloned();
                        match runtime {
                            Some(rt) => {
                                let request = RunRequest {
                                    run_id: record.id,
                                    bot: bot.clone(),
                                    prompt: record.prompt.clone(),
                                    session_key: session_key.clone(),
                                    resume_id,
                                    run_dir: run_dir.clone(),
                                    forseti: None,
                                };
                                rt.execute(request, events_tx, cancel.clone()).await
                            }
                            None => {
                                Err(anyhow::anyhow!(RunError::MissingRuntime(bot.runtime.kind)))
                            }
                        }
                    }
                    Err(e) => Err(anyhow::anyhow!(e)),
                },
                Err(e) => Err(anyhow::anyhow!(e)),
            };

            let _ = persist_task.await;

            let finished = Utc::now().timestamp_millis();
            let cancelled = *cancel.borrow();
            if let Ok(Some(disk)) = self.inner.store.load_run(&bot.slug, record.id) {
                if record.forseti_run_id.is_none() {
                    record.forseti_run_id = disk.forseti_run_id;
                }
                if record.worker_sessions.is_empty() {
                    record.worker_sessions = disk.worker_sessions;
                }
            }
            match result {
                Ok(outcome) => {
                    record.answer = outcome.answer.clone();
                    record.native_session_id = outcome.session_id.clone();
                    record.worker_sessions = outcome.worker_sessions.clone();
                    if let Some(reason) = outcome.refusal {
                        // CLI structured refusal -> NeedsYou even if process exited nonzero.
                        record.status = RunStatus::NeedsYou;
                        record.refusal_reason = Some(reason);
                        record.error = None;
                    } else if cancelled {
                        record.status = RunStatus::Cancelled;
                        record.finished_at_ms = Some(finished);
                    } else {
                        record.status = RunStatus::Completed;
                        record.finished_at_ms = Some(finished);
                    }
                    if let Some(native) = outcome.session_id {
                        let mut sessions = self
                            .inner
                            .store
                            .load_sessions(&bot.slug)
                            .unwrap_or_default();
                        sessions.insert(session_key, native);
                        let _ = self.inner.store.save_sessions(&bot.slug, &sessions);
                    }
                }
                Err(err) => {
                    if cancelled
                        || err.to_string() == crate::runtime::forseti::FORSETI_CANCELLED_ERROR
                    {
                        record.status = RunStatus::Cancelled;
                        record.finished_at_ms = Some(finished);
                    } else {
                        record.status = RunStatus::Failed;
                        record.error = Some(err.to_string());
                    }
                    record.finished_at_ms = Some(finished);
                }
            }
            let _ = self.inner.store.save_run(&bot.slug, &record);

            // Release FIFO and start the next queued run for this bot.
            let next: Option<(RunRecord, watch::Receiver<bool>)> = {
                let mut state = self.inner.state.lock().unwrap();
                state.active.remove(&bot.id);
                if let Trigger::Schedule(automation_id) = record.trigger {
                    state.schedule_slots.remove(&(record.bot_id, automation_id));
                }
                let next_rec = state.queues.get_mut(&bot.id).and_then(VecDeque::pop_front);
                match next_rec {
                    Some(next_rec) => {
                        let (tx, rx) = watch::channel(false);
                        state.active.insert(
                            bot.id,
                            ActiveEntry {
                                run_id: next_rec.id,
                                cancel: tx,
                            },
                        );
                        Some((next_rec, rx))
                    }
                    None => {
                        state.queues.remove(&bot.id);
                        None
                    }
                }
            };
            self.inner.notify.notify_waiters();
            next_item = next;
        }
    }

    /// Wait until a specific run reaches a terminal/parked state on disk.
    pub async fn wait_for_run(
        &self,
        bot: &BotConfig,
        run_id: Uuid,
        timeout: Duration,
    ) -> Option<RunRecord> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Ok(Some(rec)) = self.inner.store.load_run(&bot.slug, run_id)
                && matches!(
                    rec.status,
                    RunStatus::Completed
                        | RunStatus::Failed
                        | RunStatus::Cancelled
                        | RunStatus::NeedsYou
                        | RunStatus::SkippedBusy
                        | RunStatus::Interrupted
                )
            {
                return Some(rec);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return None;
            }
            tokio::select! {
                _ = self.inner.notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return self.inner.store.load_run(&bot.slug, run_id).ok().flatten();
                }
            }
        }
    }

    /// Runtime context (contains Vali mcp_program path).
    pub fn context(&self) -> &RuntimeContext {
        &self.inner.context
    }

    /// Settings shared with runtimes (e.g. Forseti database path).
    pub fn settings(&self) -> &Settings {
        &self.inner.settings
    }

    /// Registry lookup for direct driver invocations (tests, Forseti).
    pub fn runtime(&self, kind: RuntimeKind) -> Option<Arc<dyn AgentRuntime>> {
        self.inner.runtimes.get(&kind).cloned()
    }
}

fn write_system_prompt(run_dir: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(run_dir)?;
    crate::atomic::write_atomic(&run_dir.join("system.md"), text.as_bytes())
}
