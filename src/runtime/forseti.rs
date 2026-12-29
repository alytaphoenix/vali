//! Embedded Forseti workflow runtime: durable pump, worker supervision, NeedsYou
//! snapshots, scaffolds, and lease-safe startup recovery.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forseti::broker::Broker;
use forseti::dispatch::{RunServices, ToolDispatcher};
use forseti::external::{ExternalRuntime, PumpResult, is_orchestrator};
use forseti::files;
use forseti::model::{
    AgentDefinition, AgentMode, EndDefinition, EndTarget, NodeKind, Point, PortId, StartDefinition,
    StartSource, StartValues, TaskId, Workflow,
};
use forseti::review::{ReviewId, ReviewStatus};
use forseti::run::Runner;
use forseti::store::{ApprovalStatus, RunLifecycle, Store};
use forseti::task::{TaskRecord, TaskStage};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::bot::{
    BotConfig, CustomCommand, DriverKind, EmbeddedProvider, ForsetiConfig, RuntimeKind,
};
use crate::config::Settings;
use crate::runtime::{
    AgentRuntime, ForsetiAttachment, RunOutcome, RunRequest, RuntimeContext, RuntimeEvent,
    RuntimeEventKind, RuntimeMap,
};
use crate::store::BotStore;

/// RunManager sentinel mapping a failed execution to `RunStatus::Cancelled`.
pub const FORSETI_CANCELLED_ERROR: &str = "vali-forseti-cancelled";

/// Which input shape a workflow is started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowInputMode {
    Chat,
    Webhook,
}

/// Driver abstraction over how worker processes are launched.
/// Production uses `ProcessWorkerLauncher` (calls `AgentRuntime::execute`
/// directly); tests inject `SdkWorkerLauncher`.
#[async_trait]
pub trait WorkerLauncher: Send + Sync {
    async fn run_worker(
        &self,
        driver: DriverKind,
        request: RunRequest,
        cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<RunOutcome>;
}

/// Production launcher: invokes the driver's `AgentRuntime::execute` directly
/// inside the parent run, bypassing RunManager's FIFO and top-level records.
pub struct ProcessWorkerLauncher {
    pub runtimes: RuntimeMap,
    pub context: RuntimeContext,
    pub bot_dir: Option<PathBuf>,
}

impl ProcessWorkerLauncher {
    pub fn new(runtimes: RuntimeMap, context: RuntimeContext) -> Self {
        Self {
            runtimes,
            context,
            bot_dir: None,
        }
    }

    fn runtime_for(&self, driver: DriverKind) -> Option<Arc<dyn AgentRuntime>> {
        if let Some(rt) = self.runtimes.get(&driver_runtime_kind(driver)?) {
            return Some(Arc::clone(rt));
        }
        match driver {
            DriverKind::Embedded => None,
            DriverKind::Pi => Some(Arc::new(crate::runtime::pi::PiRuntime::new(
                self.context.clone(),
            ))),
            DriverKind::OpenCode => Some(Arc::new(crate::runtime::opencode::OpenCodeRuntime::new(
                self.context.clone(),
            ))),
            DriverKind::Omp => Some(Arc::new(crate::runtime::omp::OmpRuntime::new(
                self.context.clone(),
            ))),
            DriverKind::Vibe => Some(Arc::new(crate::runtime::vibe::VibeRuntime::new(
                self.context.clone(),
            ))),
            DriverKind::Custom => Some(Arc::new(crate::runtime::custom::CustomRuntime::new(
                self.context.clone(),
            ))),
        }
    }
}

fn driver_runtime_kind(driver: DriverKind) -> Option<RuntimeKind> {
    driver.runtime_kind()
}

#[async_trait]
impl WorkerLauncher for ProcessWorkerLauncher {
    async fn run_worker(
        &self,
        driver: DriverKind,
        request: RunRequest,
        cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<RunOutcome> {
        let runtime = self
            .runtime_for(driver)
            .ok_or_else(|| anyhow::anyhow!("no runtime for driver {:?}", driver))?;
        let (events_tx, mut events_rx) = mpsc::channel::<RuntimeEvent>(64);
        let drain = tokio::spawn(async move { while events_rx.recv().await.is_some() {} });
        let outcome = runtime.execute(request, events_tx, cancel).await;
        let _ = drain.await;
        outcome
    }
}

/// `ForsetiRuntime` — validates and drives embedded workflows.
pub struct ForsetiRuntime {
    pub context: RuntimeContext,
    pub store_root: Arc<BotStore>,
    pub settings: Settings,
    pub launcher: Arc<dyn WorkerLauncher>,
}

impl ForsetiRuntime {
    pub fn new(
        context: RuntimeContext,
        store_root: Arc<BotStore>,
        settings: Settings,
        runtimes: RuntimeMap,
    ) -> Self {
        let launcher = Arc::new(ProcessWorkerLauncher::new(runtimes, context.clone()));
        Self {
            context,
            store_root,
            settings,
            launcher,
        }
    }

    pub fn with_launcher(mut self, launcher: Arc<dyn WorkerLauncher>) -> Self {
        self.launcher = launcher;
        self
    }

    /// Resolve the workflow path: absolute as-is; relative against the bot's
    /// store directory, then the workspace.
    pub fn resolve_workflow_path(&self, bot: &BotConfig, cfg: &ForsetiConfig) -> PathBuf {
        if cfg.workflow.is_absolute() {
            return cfg.workflow.clone();
        }
        let bot_dir_candidate = self.store_root.bot_dir(&bot.slug).join(&cfg.workflow);
        if bot_dir_candidate.is_file() {
            return bot_dir_candidate;
        }
        let ws_candidate = bot.workspace.join(&cfg.workflow);
        if ws_candidate.exists() {
            return ws_candidate;
        }
        bot_dir_candidate
    }

    /// Database precedence: `ForsetiConfig.database.unwrap_or(settings.forseti_database)`.
    pub fn database_path(&self, cfg: &ForsetiConfig) -> PathBuf {
        cfg.database
            .clone()
            .unwrap_or_else(|| self.settings.forseti_database.clone())
    }

    /// Validate a specific workflow config and input mode (Chat vs Webhook).
    pub fn validate_for(
        &self,
        bot: &BotConfig,
        cfg: &ForsetiConfig,
        input_mode: WorkflowInputMode,
    ) -> anyhow::Result<PathBuf> {
        self.validate_inner(bot, cfg, input_mode)
    }

    fn validate_inner(
        &self,
        bot: &BotConfig,
        cfg: &ForsetiConfig,
        input_mode: WorkflowInputMode,
    ) -> anyhow::Result<PathBuf> {
        let path = self.resolve_workflow_path(bot, cfg);
        let workflow = files::load_workflow(&path)
            .map_err(|e| anyhow::anyhow!("failed to load workflow {}: {e}", path.display()))?;
        workflow
            .validate()
            .map_err(|e| anyhow::anyhow!("workflow invalid: {e}"))?;
        forseti::run::validate_for_run(&workflow, &bot.workspace)
            .map_err(|e| anyhow::anyhow!("validate_for_run failed: {e}"))?;

        let mut chat_starts = 0usize;
        let mut external_starts = 0usize;
        let mut webhook_triggers = 0usize;
        let mut ends = 0usize;
        let mut chat_ends = 0usize;
        let mut external_agents = 0usize;
        let mut embedded_agents = 0usize;

        for node in workflow.nodes.values() {
            match &node.kind {
                NodeKind::Start(def) => match def.source {
                    StartSource::Chat => chat_starts += 1,
                    StartSource::ExternalAgent => external_starts += 1,
                },
                NodeKind::WebhookTrigger(_) => webhook_triggers += 1,
                NodeKind::End(def) => {
                    ends += 1;
                    if def.target == EndTarget::Chat {
                        chat_ends += 1;
                    }
                }
                NodeKind::Agent(agent) => match agent.mode {
                    AgentMode::Embedded => embedded_agents += 1,
                    AgentMode::External | AgentMode::Orchestrator => external_agents += 1,
                },
                NodeKind::AgentGroup(_) => external_agents += 1,
                _ => {}
            }
        }

        if external_starts > 0 {
            anyhow::bail!(
                "callable-only workflow: ExternalAgent Start must be invoked through a Workflow Tool"
            );
        }

        match input_mode {
            WorkflowInputMode::Chat => {
                if chat_starts != 1 || chat_ends != 1 || webhook_triggers != 0 {
                    anyhow::bail!(
                        "chat workflow must have one Chat Start and one Chat End (found starts={chat_starts}, chat_ends={chat_ends}, webhook_triggers={webhook_triggers})"
                    );
                }
            }
            WorkflowInputMode::Webhook => {
                let ok_chat = chat_starts == 1 && chat_ends == 1 && webhook_triggers == 0;
                let ok_webhook = webhook_triggers == 1 && chat_starts == 0 && ends <= 1;
                if !ok_chat && !ok_webhook {
                    anyhow::bail!(
                        "inbound webhook workflow requires either one Chat Start + Chat End or one WebhookTrigger with no Start and at most one End"
                    );
                }
            }
        }

        match cfg.driver {
            DriverKind::Embedded => {
                if external_agents > 0 {
                    anyhow::bail!(
                        "driver 'embedded' cannot run workflows with External/Orchestrator agent nodes"
                    );
                }
            }
            _ => {
                if external_agents == 0 {
                    anyhow::bail!(
                        "CLI driver {:?} requires at least one External/Orchestrator agent node",
                        cfg.driver
                    );
                }
                if embedded_agents > 0 {
                    anyhow::bail!(
                        "CLI driver {:?} cannot run workflows containing Embedded Agent nodes",
                        cfg.driver
                    );
                }
            }
        }

        Ok(path)
    }

    /// Open the shared redb store for a run.
    pub fn open_store(path: &Path) -> anyhow::Result<Arc<Store>> {
        if let Some(parent) = path.parent() {
            crate::atomic::create_private_dir(parent)
                .map_err(|e| anyhow::anyhow!("cannot create db dir {}: {e}", parent.display()))?;
        }
        Store::open(path)
            .map_err(|e| anyhow::anyhow!("cannot open database {}: {e}", path.display()))
    }
}

#[async_trait]
impl AgentRuntime for ForsetiRuntime {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()> {
        if bot.runtime.kind != RuntimeKind::Forseti {
            anyhow::bail!(
                "ForsetiRuntime cannot run runtime kind {:?}",
                bot.runtime.kind
            );
        }
        let cfg = bot
            .runtime
            .forseti
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("bot.runtime.forseti is required"))?;
        // Accept either chat or inbound-webhook entry shapes here; execute checks the specific one.
        self.validate_inner(bot, cfg, WorkflowInputMode::Chat)
            .or_else(|_| self.validate_inner(bot, cfg, WorkflowInputMode::Webhook))?;
        Ok(())
    }

    async fn execute(
        &self,
        request: RunRequest,
        events: mpsc::Sender<RuntimeEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<RunOutcome> {
        let cfg = request
            .bot
            .runtime
            .forseti
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("forseti config missing"))?;

        // Inbound webhook: raw body alone when the workflow has a WebhookTrigger entry.
        let probe_path = self.resolve_workflow_path(&request.bot, cfg);
        let probe =
            files::load_workflow(&probe_path).map_err(|e| anyhow::anyhow!("load workflow: {e}"))?;
        let has_webhook_trigger = probe
            .nodes
            .values()
            .any(|n| matches!(n.kind, NodeKind::WebhookTrigger(_)));
        let input_mode = if has_webhook_trigger {
            WorkflowInputMode::Webhook
        } else {
            WorkflowInputMode::Chat
        };
        let workflow_path = self.validate_inner(&request.bot, cfg, input_mode)?;
        let workflow = files::load_workflow(&workflow_path)
            .map_err(|e| anyhow::anyhow!("load workflow: {e}"))?;

        let workspace = request.bot.workspace.clone();
        let start_values = StartValues {
            text: Some(request.prompt.clone()),
            ..Default::default()
        };
        let runner = Runner::new_with_inputs(workflow.clone(), workspace.clone(), start_values)
            .map_err(|e| anyhow::anyhow!("cannot create runner: {e}"))?;

        let database = self.database_path(cfg);
        let store = Self::open_store(&database)?;

        let source_path = Some(workflow_path.clone());
        let record = store
            .create_run(source_path, workspace.clone(), workflow, Some(runner))
            .map_err(|e| anyhow::anyhow!("store.create_run failed: {e}"))?;
        let forseti_run_id = record.id;

        // Persist `forseti_run_id` on the parent Vali run record BEFORE first pump.
        self.persist_parent_forseti_id(&request, forseti_run_id.0);
        self.emit_diag(
            &events,
            format!("forseti run started: {}", forseti_run_id.0),
        )
        .await;

        let services = RunServices {
            run_id: forseti_run_id,
            dispatcher: Arc::new(Broker::new(store.clone())) as Arc<dyn ToolDispatcher>,
        };
        let runtime = Arc::new(ExternalRuntime::new(store.clone(), services));

        // Track tasks currently being driven by workers and last task snapshot.
        let in_flight: Arc<Mutex<HashMap<TaskId, mpsc::UnboundedSender<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let needs_you_open = Arc::new(Mutex::new(false));
        let mut errors = 0u32;

        loop {
            if *cancel.borrow() {
                let _ = runtime.cancel(forseti_run_id).await;
                self.set_needs_you(&request, false, &needs_you_open);
                return Ok(RunOutcome {
                    answer: String::new(),
                    session_id: None,
                    worker_sessions: self.read_worker_sessions(&request),
                    refusal: None,
                });
            }

            let store_for_load = store.clone();
            let run_result =
                tokio::task::spawn_blocking(move || store_for_load.load_run(forseti_run_id))
                    .await
                    .map_err(|e| anyhow::anyhow!("join error: {e}"))?;
            let run_record = match run_result {
                Ok(rec) => rec,
                Err(e) => {
                    errors += 1;
                    if errors >= 8 {
                        let _ = runtime.cancel(forseti_run_id).await;
                        anyhow::bail!("forseti run load failed 8 times: {e}");
                    }
                    tokio::time::sleep(Duration::from_millis(250 * errors as u64)).await;
                    continue;
                }
            };

            // Snapshot current tasks and supervise active ones.
            let tasks = self.list_tasks_snapshot(&store, forseti_run_id).await;
            self.supervise_active_tasks(
                &tasks,
                &request,
                &cfg.driver,
                &database,
                forseti_run_id,
                &runtime,
                &store,
                &in_flight,
                &cancel,
                &events,
            )
            .await;

            let needs = snapshot_needs_you(&store, &run_record, &tasks);
            let has_needs_you =
                !needs.approvals.is_empty() || needs.human.is_some() || !needs.reviews.is_empty();
            self.set_needs_you(&request, has_needs_you, &needs_you_open);
            if has_needs_you {
                let summary = needs.summary();
                self.emit_diag(&events, format!("NeedsYou: {summary}"))
                    .await;
            }

            if run_record.lifecycle != RunLifecycle::Active {
                self.set_needs_you(&request, false, &needs_you_open);
                return self
                    .finish_from_run(&store, &run_record, &request, &runtime)
                    .await;
            }

            match runtime.pump(forseti_run_id).await {
                Ok(PumpResult::Finished(lc)) => {
                    errors = 0;
                    if lc != RunLifecycle::Active {
                        self.set_needs_you(&request, false, &needs_you_open);
                        let run_after = store
                            .load_run(forseti_run_id)
                            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                        return self
                            .finish_from_run(&store, &run_after, &request, &runtime)
                            .await;
                    }
                }
                Ok(PumpResult::InProgress | PumpResult::WaitingForTasks) => {
                    errors = 0;
                    let sleep_ms = 1000u64;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                        _ = cancel.changed() => {}
                    }
                }
                Ok(PumpResult::WaitingForAgents | PumpResult::WaitingForHuman) => {
                    errors = 0;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                        _ = cancel.changed() => {}
                    }
                }
                Err(err) => {
                    errors += 1;
                    self.emit_diag(&events, format!("forseti pump error ({errors}/8): {err}"))
                        .await;
                    if errors >= 8 {
                        let _ = runtime.cancel(forseti_run_id).await;
                        self.set_needs_you(&request, false, &needs_you_open);
                        anyhow::bail!("forseti pump failed 8 consecutive times: {err}");
                    }
                    tokio::time::sleep(Duration::from_millis(250 * errors as u64)).await;
                }
            }
        }
    }
}

impl ForsetiRuntime {
    fn persist_parent_forseti_id(&self, request: &RunRequest, forseti_uuid: Uuid) {
        if let Ok(Some(mut rec)) = self.store_root.load_run(&request.bot.slug, request.run_id) {
            rec.forseti_run_id = Some(forseti_uuid);
            let _ = self.store_root.save_run(&request.bot.slug, &rec);
        }
    }

    fn read_worker_sessions(&self, request: &RunRequest) -> BTreeMap<String, String> {
        self.store_root
            .load_run(&request.bot.slug, request.run_id)
            .ok()
            .flatten()
            .map(|r| r.worker_sessions)
            .unwrap_or_default()
    }

    fn set_needs_you(&self, request: &RunRequest, active: bool, was_active: &Mutex<bool>) {
        let mut prev = was_active.lock().unwrap();
        if *prev == active {
            return;
        }
        *prev = active;
        drop(prev);
        if let Ok(Some(mut rec)) = self.store_root.load_run(&request.bot.slug, request.run_id)
            && rec.status != crate::runtime::RunStatus::Cancelled
            && rec.status != crate::runtime::RunStatus::Failed
        {
            rec.status = if active {
                crate::runtime::RunStatus::NeedsYou
            } else {
                crate::runtime::RunStatus::Running
            };
            let _ = self.store_root.save_run(&request.bot.slug, &rec);
        }
    }

    async fn emit_diag(&self, events: &mpsc::Sender<RuntimeEvent>, message: String) {
        let _ = events
            .send(RuntimeEvent::now(
                0,
                RuntimeEventKind::Diagnostic { message },
            ))
            .await;
    }

    async fn list_tasks_snapshot(
        &self,
        store: &Arc<Store>,
        run_id: forseti::model::RunId,
    ) -> Vec<TaskRecord> {
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.list_tasks(run_id).unwrap_or_default())
            .await
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    async fn supervise_active_tasks(
        &self,
        tasks: &[TaskRecord],
        request: &RunRequest,
        driver: &DriverKind,
        database: &Path,
        forseti_run_id: forseti::model::RunId,
        runtime: &Arc<ExternalRuntime>,
        store: &Arc<Store>,
        in_flight: &Arc<Mutex<HashMap<TaskId, mpsc::UnboundedSender<()>>>>,
        parent_cancel: &watch::Receiver<bool>,
        _events: &mpsc::Sender<RuntimeEvent>,
    ) {
        // Drop handles for tasks that are no longer Active (or were completed).
        {
            let mut guard = in_flight.lock().unwrap();
            let active_ids: Vec<TaskId> = tasks
                .iter()
                .filter(|t| t.stage == TaskStage::Active)
                .map(|t| t.id)
                .collect();
            guard.retain(|tid, _| active_ids.contains(tid));
        }

        let tasks_to_start: Vec<TaskRecord> = {
            let guard = in_flight.lock().unwrap();
            tasks
                .iter()
                .filter(|t| t.stage == TaskStage::Active)
                .filter(|t| !guard.contains_key(&t.id))
                .cloned()
                .collect()
        };

        for task in tasks_to_start {
            let (stop_tx, _stop_rx) = mpsc::unbounded_channel::<()>();
            in_flight.lock().unwrap().insert(task.id, stop_tx);

            let launcher = Arc::clone(&self.launcher);
            let runtime = Arc::clone(runtime);
            let in_flight = Arc::clone(in_flight);
            let store = store.clone();
            let store_root = self.store_root.clone();
            let bot = request.bot.clone();
            let parent_run_id = request.run_id;
            let parent_run_dir = request.run_dir.clone();
            let mcp_program = self.context.mcp_program.clone();
            let database = database.to_path_buf();
            let driver = *driver;
            let mut cancel_rx = parent_cancel.clone();
            let task_id = task.id;
            let task_agent = task.agent_id.clone();

            let is_coord = {
                let run_snapshot = store.load_run(forseti_run_id).ok();
                run_snapshot
                    .as_ref()
                    .map(|r| is_orchestrator(r, &task.agent_id))
                    .unwrap_or(false)
            };

            let native_session_hint = self
                .read_worker_sessions(request)
                .get(&task.id.0.to_string())
                .cloned();

            let _handle = tokio::spawn(async move {
                let prompt = build_worker_prompt(&bot, &task, is_coord);
                let base_bot_dir = store_root.bot_dir(&bot.slug);
                let mut worker_bot = bot.clone();
                if let Some(kind) = driver.runtime_kind() {
                    worker_bot.runtime.kind = kind;
                }

                // Each attempt gets a new attempt UUID and its own directory.
                for attempt in 1..=2u32 {
                    if *cancel_rx.borrow() {
                        break;
                    }
                    let attempt_uuid = Uuid::new_v4();
                    let attempt_dir = parent_run_dir
                        .join("workers")
                        .join(task.id.0.to_string())
                        .join(format!("attempt-{attempt}"));
                    let _ = attempt_dir;

                    let server_name = match driver {
                        DriverKind::OpenCode => {
                            crate::runtime::opencode::forseti_server_key(attempt_uuid)
                        }
                        _ => "forseti".to_string(),
                    };

                    let attachment = ForsetiAttachment {
                        mcp_program: mcp_program.clone(),
                        database: database.clone(),
                        run_id: forseti_run_id,
                        agent_id: task_agent.clone(),
                        server_name,
                        task_id: task.id,
                        allowed_tools: task.tools.iter().map(|t| t.name().to_string()).collect(),
                    };

                    // Native session resume for retries/post-review resumes.
                    let resume = if attempt == 1 {
                        native_session_hint.clone()
                    } else {
                        None
                    };
                    let _ = base_bot_dir;
                    let mut run_req = RunRequest {
                        run_id: attempt_uuid,
                        bot: worker_bot.clone(),
                        prompt: prompt.clone(),
                        session_key: task.id.0.to_string(),
                        resume_id: resume.or_else(|| native_session_hint.clone()),
                        run_dir: attempt_dir,
                        forseti: Some(attachment),
                    };
                    if let Some(kind) = driver.runtime_kind() {
                        run_req.bot.runtime.kind = kind;
                    }
                    // Custom driver config may be a separate command on the bot.
                    if driver == DriverKind::Custom
                        && worker_bot.runtime.custom.is_none()
                        && let Ok(orig) = store_root.load(&bot.slug)
                    {
                        run_req.bot.runtime.custom = orig.runtime.custom;
                    }

                    // Linked cancellation: stop child if parent cancelled or run leaves Active.
                    let (child_tx, child_rx) = watch::channel(false);
                    let store_watch = store.clone();
                    let mut cancel_watch = cancel_rx.clone();
                    let (stop_tx, mut stop_rx) = watch::channel(false);
                    let watcher_handle = tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                changed = cancel_watch.changed() => {
                                    if changed.is_err() || *cancel_watch.borrow() {
                                        let _ = child_tx.send(true);
                                        break;
                                    }
                                }
                                _ = stop_rx.changed() => { break; }
                                _ = tokio::time::sleep(Duration::from_millis(300)) => {
                                    let run_ok = store_watch
                                        .load_run(forseti_run_id)
                                        .map(|r| r.lifecycle == RunLifecycle::Active)
                                        .unwrap_or(false);
                                    if !run_ok {
                                        let _ = child_tx.send(true);
                                        break;
                                    }
                                }
                            }
                        }
                    });

                    // Run worker directly with child_rx linked to parent/run lifecycle.
                    let outcome = {
                        let launcher = Arc::clone(&launcher);
                        let req = run_req.clone();
                        let mut handle = tokio::spawn(async move {
                            launcher.run_worker(driver, req, child_rx).await
                        });
                        tokio::select! {
                            res = &mut handle => res.ok().and_then(Result::ok),
                            _ = cancel_rx.changed() => {
                                handle.abort();
                                None
                            }
                        }
                    };
                    let _ = stop_tx.send(true);
                    watcher_handle.abort();

                    if let Some(oc) = &outcome
                        && let Some(sid) = &oc.session_id
                    {
                        let _ = store_root.update_worker_session(
                            &bot.slug,
                            parent_run_id,
                            task.id,
                            sid,
                        );
                    }

                    // Inspect task stage to decide retry/fail.
                    let current_stage = store.load_task(task_id).map(|t| t.stage).ok();
                    let run_active = store
                        .load_run(forseti_run_id)
                        .map(|r| r.lifecycle == RunLifecycle::Active)
                        .unwrap_or(false);
                    if !run_active || cancel_rx.borrow().to_owned() {
                        break;
                    }
                    match current_stage {
                        Some(TaskStage::Active) => {
                            if attempt == 1 {
                                // Retry once with the same native session (resume_id persisted).
                                continue;
                            }
                            let err_msg = outcome
                                .as_ref()
                                .and_then(|o| o.refusal.clone())
                                .unwrap_or_else(|| {
                                    "worker exited twice without completing the task".to_string()
                                });
                            let _ = runtime.fail_task(task_id, &err_msg).await;
                            break;
                        }
                        Some(TaskStage::WaitingPlanReview | TaskStage::WaitingDiffReview) => {
                            // Idle — not a failure. Exit this driver round; pump resumes.
                            break;
                        }
                        _ => {
                            break;
                        }
                    }
                }
                in_flight.lock().unwrap().remove(&task_id);
            });
        }
    }

    async fn finish_from_run(
        &self,
        store: &Arc<Store>,
        run_record: &forseti::store::RunRecord,
        request: &RunRequest,
        runtime: &Arc<ExternalRuntime>,
    ) -> anyhow::Result<RunOutcome> {
        let worker_sessions = self.read_worker_sessions(request);
        match run_record.lifecycle {
            RunLifecycle::Completed => {
                let replies: Vec<String> = run_record
                    .external_runner
                    .as_ref()
                    .map(|r| r.chat_replies().into_iter().map(|(_, t)| t).collect())
                    .unwrap_or_default();
                let answer = if replies.is_empty() {
                    run_record
                        .external_runner
                        .as_ref()
                        .and_then(|r| r.agent_output())
                        .unwrap_or_default()
                } else {
                    replies.join("\n")
                };
                Ok(RunOutcome {
                    answer,
                    session_id: None,
                    worker_sessions,
                    refusal: None,
                })
            }
            RunLifecycle::Cancelled => Err(anyhow::anyhow!(FORSETI_CANCELLED_ERROR)),
            RunLifecycle::Failed => {
                let store = store.clone();
                let run_id = run_record.id;
                let audit = tokio::task::spawn_blocking(move || store.load_audit(run_id, 500).ok())
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let last_err = audit
                    .into_iter()
                    .rev()
                    .find(|e| e.kind.contains("fail") || e.kind.contains("error"))
                    .map(|e| e.message)
                    .unwrap_or_else(|| "Forseti run failed".to_string());
                Err(anyhow::anyhow!(last_err))
            }
            RunLifecycle::Active => {
                let _ = runtime;
                Err(anyhow::anyhow!("forseti run still active"))
            }
        }
    }

    /// Cancel a running embedded workflow through `ExternalRuntime::cancel`.
    pub async fn cancel_forseti_run(&self, database: &Path, run_id: Uuid) -> anyhow::Result<()> {
        let store = Self::open_store(database)?;
        let rid = forseti::model::RunId(run_id);
        let services = RunServices {
            run_id: rid,
            dispatcher: Arc::new(Broker::new(store.clone())) as Arc<dyn ToolDispatcher>,
        };
        let runtime = ExternalRuntime::new(store, services);
        runtime
            .cancel(rid)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(())
    }
}

/// Prompt text for a worker task, following plan §5 protocol.
pub fn build_worker_prompt(bot: &BotConfig, task: &TaskRecord, is_coord: bool) -> String {
    let soul_memory = soul_memory_summary(bot);
    let inputs: Vec<String> = task
        .inputs
        .iter()
        .map(|input| format!("- {}: {}", input.source_title, input.value.text_preview()))
        .collect();
    let tools: Vec<String> = task.tools.iter().map(|t| t.name().to_string()).collect();
    let tool_list = if tools.is_empty() {
        "(none)".to_string()
    } else {
        tools.join(", ")
    };

    let mut prompt = String::new();
    prompt.push_str(&format!(
        "You are executing a single task inside a Forseti workflow (bot '{}').\n",
        bot.name
    ));
    if !soul_memory.is_empty() {
        prompt.push_str("\n## SOUL / MEMORY\n");
        prompt.push_str(&soul_memory);
        prompt.push('\n');
    }
    prompt.push_str(&format!(
        "\n## Task\n- Task UUID: {}\n- Agent id: {}\n- Title: {}\n- Instructions: {}\n- Inputs:\n{}\n",
        task.id.0,
        task.agent_id,
        task.title,
        task.instructions,
        if inputs.is_empty() {
            "- (none)".to_string()
        } else {
            inputs.join("\n")
        }
    ));

    if is_coord {
        prompt.push_str(&format!(
            "\n## Coordinator protocol\n\
             - You are the coordinator. Your Active coordinator task id is `{own}`; always use it as `parent_task_id`.\n\
             - Discover workers with `forseti_orchestrator_workers`.\n\
             - Delegate with `forseti_delegate` (`parent_task_id`, `title`, `instructions`, `agent_ids`, `flow`, immediate start). Never delegate to yourself.\n\
             - Start manual groups with `forseti_start_tasks` (`parent_task_id`, `group_id`).\n\
             - Collect results with `forseti_collect_tasks` (`parent_task_id`, `group_id`, `wait: true`).\n\
             - Complete your own task with `forseti_complete` (`task_id`: `{own}`, `text`: non-empty result).\n",
            own = task.id.0
        ));
    } else {
        prompt.push_str(&format!(
            "\n## Protocol\n\
             1. Call `forseti_current_tasks` to confirm your current tasks.\n\
             2. Work ONLY on task `{}`.\n\
             3. Brokered tools receive `{{\"task_id\":\"{}\",\"arguments\":{{...}}}}`.\n\
             4. Use only these task tools: {}.\n\
             5. If plan or diff review is required, submit with `forseti_submit_plan` / `forseti_submit_diff`.\n\
             6. Finish with `forseti_complete` (`{{\"task_id\":\"{}\",\"text\":\"<non-empty result>\"}}`) or `forseti_fail` (`{{\"task_id\":\"{}\",\"error\":\"<error>\"}}`).\n",
            task.id.0, task.id.0, tool_list, task.id.0, task.id.0
        ));
    }
    prompt
}

fn soul_memory_summary(bot: &BotConfig) -> String {
    let _ = bot;
    // PromptBuilder reads from the bot's directory; callers pass SOUL/MEMORY via system.md.
    // Include a short pointer line without duplicating file reads here.
    String::new()
}

/// Live NeedsYou snapshot from Forseti state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NeedsYouSnapshot {
    pub approvals: Vec<String>,
    pub human: Option<String>,
    pub reviews: Vec<String>,
}

impl NeedsYouSnapshot {
    pub fn is_empty(&self) -> bool {
        self.approvals.is_empty() && self.human.is_none() && self.reviews.is_empty()
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.approvals.is_empty() {
            parts.push(format!("{} approval(s)", self.approvals.len()));
        }
        if self.human.is_some() {
            parts.push("human gate".to_string());
        }
        if !self.reviews.is_empty() {
            parts.push(format!("{} review(s)", self.reviews.len()));
        }
        parts.join(", ")
    }
}

/// Compute the live NeedsYou snapshot: pending approvals, pending human gate,
/// and review-waiting tasks with `load_review`.
pub fn snapshot_needs_you(
    store: &Store,
    run: &forseti::store::RunRecord,
    tasks: &[TaskRecord],
) -> NeedsYouSnapshot {
    let mut snap = NeedsYouSnapshot::default();
    if let Ok(approvals) = store.list_approvals(run.id) {
        for approval in approvals {
            if approval.status == ApprovalStatus::Pending {
                snap.approvals.push(approval.id.to_string());
            }
        }
    }
    if let Some(runner) = &run.external_runner
        && let Some(pending) = runner.pending_human()
    {
        snap.human = Some(pending.node_id.0.to_string());
    }
    for task in tasks {
        if matches!(
            task.stage,
            TaskStage::WaitingPlanReview | TaskStage::WaitingDiffReview
        ) {
            for review_id in [task.current_plan, task.current_diff].into_iter().flatten() {
                if let Ok(review) = store.load_review(review_id)
                    && review.status == ReviewStatus::Pending
                {
                    snap.reviews.push(format!("{}:{}", task.id.0, review.id.0));
                }
            }
        }
    }
    snap
}

/// Rich NeedsYou item used by the Approvals UI.
#[derive(Debug, Clone)]
pub enum GateItem {
    Approval {
        id: Uuid,
        summary: String,
    },
    Human {
        node_id: u64,
        title: String,
        instructions: String,
    },
    Review {
        task_id: Uuid,
        review_id: Uuid,
        kind: String,
    },
}

impl GateItem {
    pub fn describe(&self) -> String {
        match self {
            GateItem::Approval { id, summary } => format!("Approval {id}: {summary}"),
            GateItem::Human {
                title,
                instructions,
                ..
            } => format!("Human gate: {title} — {instructions}"),
            GateItem::Review { kind, .. } => format!("Review ({kind})"),
        }
    }
}

/// Resolve a pending tool approval. Surfaces Conflicts/errors without claiming success.
pub fn resolve_approval(
    store: &Store,
    run_id: forseti::model::RunId,
    approval_id: Uuid,
    approved: bool,
) -> anyhow::Result<()> {
    store
        .resolve_approval(run_id, approval_id, approved)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

/// Resolve a pending human gate.
pub async fn resolve_human(
    store: &Arc<Store>,
    run_id: forseti::model::RunId,
    node_id: u64,
    approved: bool,
    answers: BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let broker = Arc::new(Broker::new(store.clone()));
    let runtime = ExternalRuntime::new(
        store.clone(),
        RunServices {
            run_id,
            dispatcher: broker,
        },
    );
    runtime
        .resolve_human(run_id, forseti::model::NodeId(node_id), approved, answers)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

/// Resolve a pending plan/diff review.
pub async fn resolve_review(
    store: &Arc<Store>,
    run_id: forseti::model::RunId,
    task_id: forseti::model::TaskId,
    review_id: ReviewId,
    approved: bool,
    note: &str,
) -> anyhow::Result<()> {
    let broker = Arc::new(Broker::new(store.clone()));
    let runtime = ExternalRuntime::new(
        store.clone(),
        RunServices {
            run_id,
            dispatcher: broker,
        },
    );
    runtime
        .resolve_review(run_id, task_id, review_id, approved, note)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

/// Map a non-Active Forseti lifecycle to a Vali `RunStatus`.
pub fn lifecycle_to_status(lc: RunLifecycle) -> crate::runtime::RunStatus {
    match lc {
        RunLifecycle::Active => crate::runtime::RunStatus::Running,
        RunLifecycle::Completed => crate::runtime::RunStatus::Completed,
        RunLifecycle::Cancelled => crate::runtime::RunStatus::Cancelled,
        RunLifecycle::Failed => crate::runtime::RunStatus::Failed,
    }
}

/// Startup recovery for a Vali run record that carries a `forseti_run_id`.
/// Returns `None` when no `forseti_run_id` is present (caller handles local rules).
pub async fn recover_forseti_startup(
    store_root: &BotStore,
    record: &crate::runtime::RunRecord,
    settings: &Settings,
) -> anyhow::Result<Option<crate::runtime::RunRecord>> {
    let Some(fid) = record.forseti_run_id else {
        return Ok(None);
    };
    // Locate the database via bot config or default settings.
    let bot = store_root
        .load(&slug_of(store_root, record.bot_id).unwrap_or_default())
        .ok();
    let db = bot
        .as_ref()
        .and_then(|b| b.runtime.forseti.as_ref())
        .and_then(|f| f.database.clone())
        .unwrap_or_else(|| settings.forseti_database.clone());
    recover_forseti_startup_with_db(store_root, record, fid, &db).await
}

fn slug_of(store_root: &BotStore, bot_id: Uuid) -> Option<String> {
    store_root.slug_for_bot_id(bot_id).ok().flatten()
}

/// Explicit-database variant of `recover_forseti_startup` (used by tests and callers).
pub async fn recover_forseti_startup_with_db(
    store_root: &BotStore,
    record: &crate::runtime::RunRecord,
    fid: Uuid,
    db: &Path,
) -> anyhow::Result<Option<crate::runtime::RunRecord>> {
    let store = Store::open(db).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let run_id = forseti::model::RunId(fid);
    let run = store
        .load_run(run_id)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let mut updated = record.clone();

    if run.lifecycle != RunLifecycle::Active {
        updated.status = lifecycle_to_status(run.lifecycle);
        updated.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
        if run.lifecycle == RunLifecycle::Completed
            && let Some(runner) = &run.external_runner
        {
            let texts: Vec<String> = runner.chat_replies().into_iter().map(|(_, t)| t).collect();
            updated.answer = texts.join("\n");
        }
        store_root.save_run(&bot_slug_of(store_root, record.bot_id), &updated)?;
        return Ok(Some(updated));
    }

    let now_ms: u64 = forseti::task::now_ms();
    let leased_by_other = run
        .lease_owner
        .is_some_and(|owner| owner != my_owner_hint() && run.lease_until_ms > now_ms);
    if leased_by_other {
        // Another live process owns it — mark Vali Interrupted and leave owner untouched.
        updated.status = crate::runtime::RunStatus::Interrupted;
        updated.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
        store_root.save_run(&bot_slug_of(store_root, record.bot_id), &updated)?;
        return Ok(Some(updated));
    }

    // Expired or unheld lease: recover then cancel via ExternalRuntime, mark Interrupted.
    let broker = Arc::new(Broker::new(store.clone()));
    let runtime = ExternalRuntime::new(
        store.clone(),
        RunServices {
            run_id,
            dispatcher: broker,
        },
    );
    // Cancel directly via cancel_tree (never call recover() here, which would pump
    // and recreate tasks for an expired lease — expired ownership is cancelled, not duplicated).
    let _ = runtime.cancel(run_id).await;
    updated.status = crate::runtime::RunStatus::Interrupted;
    updated.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
    store_root.save_run(&bot_slug_of(store_root, record.bot_id), &updated)?;
    Ok(Some(updated))
}

fn my_owner_hint() -> Uuid {
    // Never matches a live ExternalRuntime owner; used only for expiry comparison clarity.
    Uuid::nil()
}

fn bot_slug_of(store_root: &BotStore, bot_id: Uuid) -> String {
    slug_of(store_root, bot_id).unwrap_or_default()
}

/// Scaffold kind for the wizard's Workflow option (`new simple` / `new orchestrator`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaffoldKind {
    SimpleEmbedded,
    SimpleCli,
    Orchestrator,
}

/// Construct a starter workflow per plan §5 and validate it.
pub fn build_scaffold(
    kind: ScaffoldKind,
    embedded: Option<&EmbeddedProvider>,
) -> anyhow::Result<Workflow> {
    let mut workflow = Workflow::default();
    let start = workflow.add_node(
        NodeKind::Start(StartDefinition {
            source: StartSource::Chat,
            ..Default::default()
        }),
        Point { x: 0.0, y: 0.0 },
        Some("Start"),
    );
    let end = workflow.add_node(
        NodeKind::End(EndDefinition {
            target: EndTarget::Chat,
        }),
        Point { x: 480.0, y: 0.0 },
        Some("End"),
    );

    match kind {
        ScaffoldKind::SimpleEmbedded => {
            let base = embedded
                .map(|p| AgentDefinition {
                    base_url: p.base_url.clone(),
                    api_key_env: p.api_key_env.clone(),
                    efficient_model: p.efficient_model.clone(),
                    capable_model: p.capable_model.clone(),
                    ..Default::default()
                })
                .unwrap_or_default();
            let agent = AgentDefinition {
                mode: AgentMode::Embedded,
                agent_id: "assistant".to_string(),
                ..base
            };
            let agent_node = workflow.add_node(
                NodeKind::Agent(agent),
                Point { x: 240.0, y: 0.0 },
                Some("Assistant"),
            );
            workflow.connect(start, PortId::Out, agent_node, PortId::In)?;
            workflow.connect(agent_node, PortId::Out, end, PortId::In)?;
        }
        ScaffoldKind::SimpleCli => {
            let agent = AgentDefinition {
                mode: AgentMode::External,
                agent_id: "worker".to_string(),
                ..Default::default()
            };
            let agent_node = workflow.add_node(
                NodeKind::Agent(agent),
                Point { x: 240.0, y: 0.0 },
                Some("Worker"),
            );
            workflow.connect(start, PortId::Out, agent_node, PortId::In)?;
            workflow.connect(agent_node, PortId::Out, end, PortId::In)?;
        }
        ScaffoldKind::Orchestrator => {
            let coord = AgentDefinition {
                mode: AgentMode::Orchestrator,
                agent_id: "orchestrator".to_string(),
                system_prompt: "You are the orchestrator. Use forseti_orchestrator_workers to discover workers, forseti_delegate to delegate tasks, forseti_start_tasks for manual groups, forseti_collect_tasks to collect results, and forseti_complete to finish.".to_string(),
                ..Default::default()
            };
            let coord_node = workflow.add_node(
                NodeKind::Agent(coord),
                Point { x: 240.0, y: 0.0 },
                Some("Orchestrator"),
            );
            workflow.connect(start, PortId::Out, coord_node, PortId::In)?;
            workflow.connect(coord_node, PortId::Out, end, PortId::In)?;

            // Disconnected external worker (never worker In/Out data edges).
            let worker = AgentDefinition {
                mode: AgentMode::External,
                agent_id: "worker-1".to_string(),
                ..Default::default()
            };
            let _worker_node = workflow.add_node(
                NodeKind::Agent(worker),
                Point { x: 240.0, y: 200.0 },
                Some("Worker 1"),
            );
        }
    }

    // Policy deny by default (Workflow::default already defaults to Deny).
    workflow
        .validate()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(workflow)
}

/// Write a scaffold workflow to `<bot_dir>/workflows/<name>.forseti.json`.
pub fn write_scaffold(
    bot_dir: &Path,
    name: &str,
    kind: ScaffoldKind,
    embedded: Option<&EmbeddedProvider>,
) -> anyhow::Result<PathBuf> {
    let dir = bot_dir.join("workflows");
    crate::atomic::create_private_dir(&dir)?;
    let path = dir.join(format!("{name}.forseti.json"));
    let workflow = build_scaffold(kind, embedded)?;
    files::save_workflow(&path, &workflow).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(path)
}

/// Build a worker bot's `BotConfig` adjusted to the driver's runtime kind.
pub fn worker_bot_config(
    base: &BotConfig,
    driver: DriverKind,
    custom: Option<CustomCommand>,
) -> BotConfig {
    let mut bot = base.clone();
    if let Some(kind) = driver.runtime_kind() {
        bot.runtime.kind = kind;
    }
    if driver == DriverKind::Custom {
        bot.runtime.custom = custom.or_else(|| bot.runtime.custom.clone());
    }
    bot
}
