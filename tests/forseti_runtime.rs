//! Forseti runtime integration against temporary redb, real `vali forseti-mcp`
//! subprocess via `SdkWorkerLauncher`, approvals, completion, validation, and
//! lease-safe startup recovery — no network or model calls.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::{ServiceExt, model::CallToolRequestParams, transport::TokioChildProcess};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use forseti::broker::Broker;
use forseti::dispatch::RunServices;
use forseti::external::ExternalRuntime;
use forseti::files;
use forseti::model::{
    AgentDefinition, AgentMode, CommandTool, DefaultEffect, EndDefinition, EndTarget, Point,
    PolicyRule, PortId, RuleEffect, StartDefinition, StartSource, StartValues,
};
use forseti::run::Runner;
use forseti::store::{ApprovalStatus, RunLifecycle, Store};
use forseti::task::{self, TaskStage};

use vali::bot::{
    BotConfig, DriverKind, EmbeddedProvider, ForsetiConfig, PermissionMode, RuntimeConfig,
    RuntimeKind,
};
use vali::config::Settings;
use vali::runtime::forseti::{
    ForsetiRuntime, WorkerLauncher, WorkflowInputMode, build_scaffold,
    recover_forseti_startup_with_db,
};
use vali::runtime::{
    AgentRuntime, RunRequest, RunStatus, RuntimeContext, RuntimeEvent, RuntimeMap,
};
use vali::store::{BotStore, default_bot_config};

fn vali_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_vali"))
}

fn runtime_context() -> RuntimeContext {
    RuntimeContext {
        mcp_program: vali_exe(),
    }
}

fn settings_with_db(db: &Path) -> Settings {
    Settings {
        forseti_database: db.to_path_buf(),
        webhook_host: "127.0.0.1".into(),
        webhook_port: 0,
    }
}

async fn setup_bot_store(
    workflow: &vali::bot::ForsetiConfig,
    kind_name: &str,
) -> (tempfile::TempDir, Arc<BotStore>, BotConfig, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let store = Arc::new(BotStore::open(root.path().join("store")).unwrap());
    let ws = root.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut bot = default_bot_config(kind_name, ws.clone(), RuntimeKind::Forseti);
    bot.runtime = RuntimeConfig {
        kind: RuntimeKind::Forseti,
        model: None,
        permission: PermissionMode::Edit,
        custom: None,
        forseti: Some(workflow.clone()),
        mcp_servers: Vec::new(),
    };
    store.create(bot.clone(), "soul").unwrap();
    (root, Arc::clone(&store), store.load(&bot.slug).unwrap(), ws)
}

fn parent_request(bot: &BotConfig, prompt: &str, store_root: &BotStore) -> RunRequest {
    let run_id = Uuid::new_v4();
    let run_dir = store_root.run_dir(&bot.slug, run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    let record = vali::runtime::RunRecord::queued(
        run_id,
        bot,
        vali::runtime::Trigger::HomeChat,
        prompt.to_string(),
        chrono::Utc::now().timestamp_millis(),
    );
    store_root.save_run(&bot.slug, &record).unwrap();
    RunRequest {
        run_id,
        bot: bot.clone(),
        prompt: prompt.to_string(),
        session_key: "home".into(),
        resume_id: None,
        run_dir,
        forseti: None,
    }
}

fn write_workflow_to_bot(
    store_root: &BotStore,
    bot: &BotConfig,
    rel: &str,
    wf: &forseti::model::Workflow,
) {
    let bot_dir = store_root.bot_dir(&bot.slug);
    let p = bot_dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    files::save_workflow(&p, wf).expect("save workflow");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deterministic_chat_start_to_end_completes_and_reloads_in_second_store_handle() {
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("forseti.redb");

    // Build deterministic Chat Start -> Chat End workflow.
    let mut wf = forseti::model::Workflow::default();
    let start = wf.add_node(
        forseti::model::NodeKind::Start(StartDefinition {
            source: StartSource::Chat,
            ..Default::default()
        }),
        Point { x: 0.0, y: 0.0 },
        Some("Start"),
    );
    let end = wf.add_node(
        forseti::model::NodeKind::End(EndDefinition {
            target: EndTarget::Chat,
        }),
        Point { x: 200.0, y: 0.0 },
        Some("End"),
    );
    wf.connect(start, PortId::Out, end, PortId::In).unwrap();
    wf.validate().expect("start->end workflow valid");

    let fcfg = ForsetiConfig {
        workflow: PathBuf::from("workflows/chat-end.forseti.json"),
        driver: DriverKind::Embedded,
        database: Some(db_path.clone()),
        embedded: None,
    };
    let (root, store_root, bot, _ws) = setup_bot_store(&fcfg, "Embedded Chat").await;
    write_workflow_to_bot(&store_root, &bot, "workflows/chat-end.forseti.json", &wf);

    let rt = ForsetiRuntime::new(
        runtime_context(),
        Arc::clone(&store_root),
        settings_with_db(&db_path),
        RuntimeMap::new(),
    );
    rt.validate_for(&bot, &fcfg, WorkflowInputMode::Chat)
        .unwrap();

    let req = parent_request(&bot, "deterministic ping", &store_root);
    let run_id = req.run_id;
    let (tx, _rx) = tokio::sync::mpsc::channel::<RuntimeEvent>(128);
    let (_cx, crx) = watch::channel(false);
    let outcome = rt
        .execute(req, tx, crx)
        .await
        .expect("deterministic run executes cleanly");

    // Parent Vali run record has forseti_run_id persisted and answer filled.
    let parent_after = store_root.load_run(&bot.slug, run_id).unwrap().unwrap();
    let fid = parent_after
        .forseti_run_id
        .expect("forseti_run_id persisted before pump");

    // First Store handle sees Completed.
    let h1 = Store::open(&db_path).unwrap();
    let r1 = h1.load_run(forseti::model::RunId(fid)).unwrap();
    assert_eq!(r1.lifecycle, RunLifecycle::Completed);
    assert!(
        !r1.external_runner.unwrap().chat_replies().is_empty(),
        "chat replies recorded"
    );

    // Second independent Store handle reloads same committed state.
    let h2 = Store::open(&db_path).unwrap();
    let r2 = h2.load_run(forseti::model::RunId(fid)).unwrap();
    assert_eq!(r2.lifecycle, RunLifecycle::Completed);
    assert_eq!(r2.id, r1.id);
    assert!(!outcome.answer.is_empty(), "deterministic answer non-empty");
    let _ = root;
}

fn build_external_cat_workflow() -> forseti::model::Workflow {
    let mut wf = forseti::model::Workflow::default();
    let start = wf.add_node(
        forseti::model::NodeKind::Start(StartDefinition {
            source: StartSource::Chat,
            ..Default::default()
        }),
        Point { x: 0.0, y: 0.0 },
        Some("Start"),
    );
    let worker = wf.add_node(
        forseti::model::NodeKind::Agent(AgentDefinition {
            mode: AgentMode::External,
            agent_id: "worker".into(),
            ..Default::default()
        }),
        Point { x: 200.0, y: 0.0 },
        Some("Worker"),
    );
    let end = wf.add_node(
        forseti::model::NodeKind::End(EndDefinition {
            target: EndTarget::Chat,
        }),
        Point { x: 440.0, y: 0.0 },
        Some("End"),
    );
    wf.connect(start, PortId::Out, worker, PortId::In).unwrap();
    wf.connect(worker, PortId::Out, end, PortId::In).unwrap();

    let tool_node = wf.add_node(
        forseti::model::NodeKind::Tool(CommandTool {
            name: "cat".into(),
            description: "Echo the JSON arguments object from stdin".into(),
            parameters: json!({"type": "object", "properties": {"value": {"type": "string"}}}),
            program: "/bin/cat".into(),
            args: Vec::new(),
            working_dir: None,
            timeout_secs: 30,
        }),
        Point { x: 200.0, y: 220.0 },
        Some("cat"),
    );
    wf.connect(tool_node, PortId::Tools, worker, PortId::Tools)
        .unwrap();

    wf.policy.default_effect = DefaultEffect::Deny;
    wf.policy.rules = vec![PolicyRule {
        id: "worker-cat-require-approval".into(),
        agent_ids: vec!["worker".into()],
        tool_names: vec!["cat".into()],
        argument_schema: json!({"type": "object"}),
        effect: RuleEffect::RequireApproval,
    }];
    wf.validate().expect("external cat workflow validates");
    wf
}

struct SdkWorkerLauncher;

fn result_text(res: &rmcp::model::CallToolResult) -> String {
    res.content
        .iter()
        .filter_map(|c| serde_json::to_value(c).ok())
        .filter_map(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl WorkerLauncher for SdkWorkerLauncher {
    async fn run_worker(
        &self,
        _driver: DriverKind,
        request: RunRequest,
        cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<vali::runtime::RunOutcome> {
        let att = request
            .forseti
            .clone()
            .ok_or_else(|| anyhow::anyhow!("worker request missing Forseti attachment"))?;

        // Spawn the real `vali forseti-mcp` binary over stdio.
        let mut cmd = tokio::process::Command::new(&att.mcp_program);
        cmd.arg("forseti-mcp")
            .arg("--database")
            .arg(&att.database)
            .arg("--run-id")
            .arg(att.run_id.0.to_string())
            .arg("--agent-id")
            .arg(&att.agent_id);
        let transport = TokioChildProcess::new(cmd)?;
        let client = tokio::time::timeout(Duration::from_secs(10), ().serve(transport))
            .await
            .map_err(|_| anyhow::anyhow!("MCP handshake timed out"))??;

        // 1. Call forseti_current_tasks and confirm the task is listed.
        let tasks_res = tokio::time::timeout(
            Duration::from_secs(10),
            client
                .peer()
                .call_tool(CallToolRequestParams::new("forseti_current_tasks")),
        )
        .await
        .map_err(|_| anyhow::anyhow!("current_tasks timed out"))??;
        let tasks_text = result_text(&tasks_res);
        assert!(
            tasks_text.contains(&att.task_id.0.to_string()),
            "current_tasks lists task: {tasks_text}"
        );
        assert!(!*cancel.borrow(), "cancelled before tool call");

        // 2. Invoke connected `/bin/cat` with the required task/arguments envelope.
        let task_id_str = att.task_id.0.to_string();
        let peer_for_tool = client.peer().clone();
        let mut outer = serde_json::Map::new();
        outer.insert("task_id".into(), json!(task_id_str.clone()));
        outer.insert("arguments".into(), json!({"value": "hello via MCP"}));
        let tool_future = tokio::spawn(async move {
            peer_for_tool
                .call_tool(CallToolRequestParams::new("cat").with_arguments(outer))
                .await
        });

        // 3. Resolve the RequireApproval approval through Store.
        let store = Store::open(&att.database).unwrap();
        let run_id = att.run_id;
        let mut saw_pending = false;
        for _ in 0..200 {
            if tool_future.is_finished() {
                break;
            }
            let pending: Vec<_> = store
                .list_approvals(run_id)
                .unwrap()
                .into_iter()
                .filter(|a| a.status == ApprovalStatus::Pending)
                .collect();
            if let Some(a) = pending.first() {
                saw_pending = true;
                store.resolve_approval(run_id, a.id, true).unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_pending,
            "RequireApproval created a Pending approval record"
        );

        let tool_res = tokio::time::timeout(Duration::from_secs(15), tool_future)
            .await
            .map_err(|_| anyhow::anyhow!("cat tool call timed out"))???;
        let output_text = result_text(&tool_res);
        assert!(
            !tool_res.is_error.unwrap_or(false),
            "cat tool succeeded: {output_text}"
        );
        assert!(
            output_text.contains("hello via MCP") || output_text.contains("value"),
            "cat echoed stdin JSON: {output_text}"
        );

        // 4. Complete the task via forseti_complete with non-empty text.
        let mut comp_args = serde_json::Map::new();
        comp_args.insert("task_id".into(), json!(task_id_str));
        comp_args.insert("text".into(), json!(output_text));
        let comp_res = tokio::time::timeout(
            Duration::from_secs(10),
            client.peer().call_tool(
                CallToolRequestParams::new("forseti_complete").with_arguments(comp_args),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("complete timed out"))??;
        assert!(
            !comp_res.is_error.unwrap_or(false),
            "forseti_complete succeeded: {}",
            result_text(&comp_res)
        );

        let _ = client.cancel().await;

        Ok(vali::runtime::RunOutcome {
            answer: output_text,
            session_id: None,
            refusal: None,
            worker_sessions: Default::default(),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_worker_via_mcp_subprocess_approval_and_tool_completes_task_succeeded() {
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("forseti.redb");

    let wf = build_external_cat_workflow();
    let fcfg = ForsetiConfig {
        workflow: PathBuf::from("workflows/external-cat.forseti.json"),
        driver: DriverKind::Omp,
        database: Some(db_path.clone()),
        embedded: None,
    };
    let (_root, store_root, bot, _ws) = setup_bot_store(&fcfg, "External Cat Bot").await;
    write_workflow_to_bot(
        &store_root,
        &bot,
        "workflows/external-cat.forseti.json",
        &wf,
    );

    let rt = ForsetiRuntime::new(
        runtime_context(),
        Arc::clone(&store_root),
        settings_with_db(&db_path),
        RuntimeMap::new(),
    )
    .with_launcher(Arc::new(SdkWorkerLauncher));
    rt.validate_for(&bot, &fcfg, WorkflowInputMode::Chat)
        .unwrap();

    let req = parent_request(&bot, "run the cat task", &store_root);
    let parent_id = req.run_id;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<RuntimeEvent>(256);
    let (_cx, crx) = watch::channel(false);

    // Drain events so a bounded channel can never block the supervisor.
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let outcome = tokio::time::timeout(Duration::from_secs(30), rt.execute(req, tx, crx))
        .await
        .expect("external run did not time out")
        .expect("external run succeeds");
    drain.await.ok();

    assert!(
        outcome.answer.contains("hello via MCP") || outcome.answer.contains("value"),
        "outcome answer carries tool output: {}",
        outcome.answer
    );

    // Open second Store handle to confirm task Succeeded and run Completed.
    let h2 = Store::open(&db_path).unwrap();
    let parent_after = store_root.load_run(&bot.slug, parent_id).unwrap().unwrap();
    let fid = parent_after.forseti_run_id.unwrap();
    let run = h2.load_run(forseti::model::RunId(fid)).unwrap();
    assert_eq!(run.lifecycle, RunLifecycle::Completed);

    let tasks = h2.list_tasks(forseti::model::RunId(fid)).unwrap();
    assert_eq!(tasks.len(), 1, "exactly one external task");
    assert_eq!(
        tasks[0].stage,
        TaskStage::Succeeded,
        "external task reached Succeeded"
    );
    assert_eq!(tasks[0].agent_id, "worker");

    // Approval record approved in redb.
    let approvals = h2.list_approvals(forseti::model::RunId(fid)).unwrap();
    assert!(
        approvals
            .iter()
            .any(|a| a.status == ApprovalStatus::Approved)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_driver_modes_and_callable_start_are_rejected() {
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("forseti.redb");

    // 1. Embedded driver with External agent workflow -> rejected.
    let ext_wf = build_external_cat_workflow();
    let fcfg_ext_embedded = ForsetiConfig {
        workflow: PathBuf::from("workflows/ext.forseti.json"),
        driver: DriverKind::Embedded,
        database: Some(db_path.clone()),
        embedded: None,
    };
    let (_r, store_root, bot, _ws) = setup_bot_store(&fcfg_ext_embedded, "Bad Embedded").await;
    write_workflow_to_bot(&store_root, &bot, "workflows/ext.forseti.json", &ext_wf);
    let rt = ForsetiRuntime::new(
        runtime_context(),
        Arc::clone(&store_root),
        settings_with_db(&db_path),
        RuntimeMap::new(),
    );
    assert!(
        rt.validate_for(&bot, &fcfg_ext_embedded, WorkflowInputMode::Chat)
            .is_err()
    );

    // 2. CLI driver with embedded-only workflow -> rejected.
    let embedded_wf = build_scaffold(
        vali::runtime::forseti::ScaffoldKind::SimpleEmbedded,
        Some(&EmbeddedProvider::default()),
    )
    .unwrap();
    let fcfg_cli_embedded = ForsetiConfig {
        workflow: PathBuf::from("workflows/emb.forseti.json"),
        driver: DriverKind::Pi,
        database: Some(db_path.clone()),
        embedded: None,
    };
    write_workflow_to_bot(
        &store_root,
        &bot,
        "workflows/emb.forseti.json",
        &embedded_wf,
    );
    let mut bot2 = bot.clone();
    bot2.runtime.forseti = Some(fcfg_cli_embedded.clone());
    store_root.update(bot2).unwrap();
    assert!(
        rt.validate_for(&bot, &fcfg_cli_embedded, WorkflowInputMode::Chat)
            .is_err()
    );

    // 3. Callable Start (StartSource::ExternalAgent) -> rejected by Vali and by Runner.
    let mut callable_wf = forseti::model::Workflow::default();
    let cs = callable_wf.add_node(
        forseti::model::NodeKind::Start(StartDefinition {
            source: StartSource::ExternalAgent,
            ..Default::default()
        }),
        Point { x: 0.0, y: 0.0 },
        Some("Callable"),
    );
    let ce = callable_wf.add_node(
        forseti::model::NodeKind::End(EndDefinition {
            target: EndTarget::ExternalAgent,
        }),
        Point { x: 200.0, y: 0.0 },
        Some("End"),
    );
    callable_wf
        .connect(cs, PortId::Out, ce, PortId::In)
        .unwrap();

    let fcfg_callable = ForsetiConfig {
        workflow: PathBuf::from("workflows/callable.forseti.json"),
        driver: DriverKind::Embedded,
        database: Some(db_path.clone()),
        embedded: None,
    };
    write_workflow_to_bot(
        &store_root,
        &bot,
        "workflows/callable.forseti.json",
        &callable_wf,
    );
    let err = rt
        .validate_for(&bot, &fcfg_callable, WorkflowInputMode::Chat)
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("callable") || err.contains("ExternalAgent"),
        "callable error: {err}"
    );

    let ws = _ws.clone();
    assert!(
        Runner::new_with_inputs(
            callable_wf,
            ws,
            StartValues {
                text: Some("x".into()),
                ..Default::default()
            }
        )
        .is_err(),
        "Runner rejects callable Start workflows"
    );

    // 4. Chat mode without Chat Start -> rejected.
    assert!(
        rt.validate_for(&bot, &fcfg_callable, WorkflowInputMode::Chat)
            .is_err()
    );

    // Also verify ScaffoldKind scaffolds validate and policy defaults to Deny.
    let orch = build_scaffold(vali::runtime::forseti::ScaffoldKind::Orchestrator, None).unwrap();
    assert_eq!(orch.policy.default_effect, DefaultEffect::Deny);
}

async fn create_live_external_run(
    db_path: &Path,
    wf: forseti::model::Workflow,
    ws: &Path,
) -> (Arc<Store>, forseti::model::RunId) {
    let store = Store::open(db_path).unwrap();
    let runner = Runner::new_with_inputs(
        wf.clone(),
        ws.to_path_buf(),
        StartValues {
            text: Some("hello lease".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let rec = store
        .create_run(None, ws.to_path_buf(), wf, Some(runner))
        .unwrap();
    let run_id = rec.id;
    let broker = Arc::new(Broker::new(store.clone()));
    let runtime = ExternalRuntime::new(
        store.clone(),
        RunServices {
            run_id,
            dispatcher: broker,
        },
    );
    let _ = runtime.pump(run_id).await.unwrap();
    assert_eq!(
        store.load_run(run_id).unwrap().lifecycle,
        RunLifecycle::Active
    );
    (store, run_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lease_safe_startup_leaves_second_active_owner_and_cancels_expired_owner() {
    let wf = build_external_cat_workflow();

    // Case 1: second active lease owner -> Forseti run left Active & untouched, Vali record Interrupted.
    let dir1 = tempfile::tempdir().unwrap();
    let db1 = dir1.path().join("forseti.redb");
    let (fstore1, fid1) = create_live_external_run(&db1, wf.clone(), dir1.path()).await;

    let other_owner = Uuid::new_v4();
    let fstore1_c = fstore1.clone();
    fstore1_c
        .update_run(
            fid1,
            fstore1.load_run(fid1).unwrap().revision,
            move |r: &mut forseti::store::RunRecord| {
                r.lease_owner = Some(other_owner);
                r.lease_until_ms = task::now_ms() + 60_000;
                Ok(())
            },
        )
        .unwrap();
    drop(fstore1_c);

    let fcfg1 = ForsetiConfig {
        workflow: PathBuf::from("workflows/w.forseti.json"),
        driver: DriverKind::Omp,
        database: Some(db1.clone()),
        embedded: None,
    };
    let (root1, store1, bot1, _ws1) = setup_bot_store(&fcfg1, "Lease Owner A").await;
    let req1 = parent_request(&bot1, "owner a", &store1);
    let mut vrec1 = store1.load_run(&bot1.slug, req1.run_id).unwrap().unwrap();
    vrec1.status = RunStatus::Running;
    vrec1.forseti_run_id = Some(fid1.0);
    store1.save_run(&bot1.slug, &vrec1).unwrap();

    recover_forseti_startup_with_db(&store1, &vrec1, fid1.0, &db1)
        .await
        .unwrap();
    let v1_after = store1.load_run(&bot1.slug, req1.run_id).unwrap().unwrap();
    assert_eq!(
        v1_after.status,
        RunStatus::Interrupted,
        "Vali record marked Interrupted"
    );

    let h = Store::open(&db1).unwrap();
    let f1_after = h.load_run(fid1).unwrap();
    assert_eq!(
        f1_after.lifecycle,
        RunLifecycle::Active,
        "other owner's Forseti run stays Active"
    );
    assert_eq!(
        f1_after.lease_owner,
        Some(other_owner),
        "lease_owner left untouched"
    );
    let _ = (root1, fstore1);

    // Case 2: expired lease -> cancelled via ExternalRuntime cancel, never duplicated, Vali Interrupted.
    let dir2 = tempfile::tempdir().unwrap();
    let db2 = dir2.path().join("forseti.redb");
    let (fstore2, fid2) = create_live_external_run(&db2, wf, dir2.path()).await;
    fstore2
        .update_run(
            fid2,
            fstore2.load_run(fid2).unwrap().revision,
            |r: &mut forseti::store::RunRecord| {
                r.lease_owner = Some(Uuid::new_v4());
                r.lease_until_ms = task::now_ms().saturating_sub(10_000);
                Ok(())
            },
        )
        .unwrap();
    drop(fstore2);

    let fcfg2 = ForsetiConfig {
        workflow: PathBuf::from("workflows/w.forseti.json"),
        driver: DriverKind::Omp,
        database: Some(db2.clone()),
        embedded: None,
    };
    let (root2, store2, bot2, _ws2) = setup_bot_store(&fcfg2, "Lease Expired").await;
    let req2 = parent_request(&bot2, "expired", &store2);
    let mut vrec2 = store2.load_run(&bot2.slug, req2.run_id).unwrap().unwrap();
    vrec2.status = RunStatus::Running;
    vrec2.forseti_run_id = Some(fid2.0);
    store2.save_run(&bot2.slug, &vrec2).unwrap();

    let tasks_before = Store::open(&db2).unwrap().list_tasks(fid2).unwrap().len();

    recover_forseti_startup_with_db(&store2, &vrec2, fid2.0, &db2)
        .await
        .unwrap();

    let v2_after = store2.load_run(&bot2.slug, req2.run_id).unwrap().unwrap();
    assert_eq!(v2_after.status, RunStatus::Interrupted);

    let h2 = Store::open(&db2).unwrap();
    let f2_after = h2.load_run(fid2).unwrap();
    assert_eq!(
        f2_after.lifecycle,
        RunLifecycle::Cancelled,
        "expired lease cancelled via ExternalRuntime"
    );
    assert_eq!(
        h2.list_tasks(fid2).unwrap().len(),
        tasks_before,
        "expired lease recovery must never duplicate tasks"
    );
    let _ = root2;
}
